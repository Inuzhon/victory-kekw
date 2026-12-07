use super::*;

/// The memo's slot of `[from, to)` among `slots` (a power of two, or 0).
pub(crate) fn memo_slot(from: usize, to: usize, slots: usize) -> usize {
    if slots == 0 {
        return 0;
    }
    let h = (from as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (to as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    ((h ^ (h >> 29)) as usize) & (slots - 1)
}

/// The title asked for `[at, at + len)` with `protect` (the console's flags,
/// GPU bits included): a newer protection replaces older ones in the range.
pub fn title_memory_protection(at: usize, len: usize, protect: u32) {
    if len == 0 {
        return;
    }
    let (a, b) = (at as u64, at as u64 + len as u64);
    let mut all = PROTECTIONS.write().unwrap_or_else(|e| e.into_inner());
    cut_protections(&mut all, a, b);
    all.insert(a, (b, protect));
}

/// Takes `[a, b)` out of the records, keeping the parts of ranges outside it.
pub(crate) fn cut_protections(all: &mut std::collections::BTreeMap<u64, (u64, u32)>, a: u64, b: u64) {
    let hit: Vec<(u64, u64, u32)> =
        all.range(..b).rev().take_while(|(_, (e, _))| *e > a).map(|(&s, &(e, p))| (s, e, p)).collect();
    // (A range starting before `a` that ends before it stops the walk; one
    // further back cannot reach `a`, as the records do not overlap.)
    for (s, e, p) in hit {
        all.remove(&s);
        if s < a {
            all.insert(s, (a, p));
        }
        if e > b {
            all.insert(b, (e, p));
        }
    }
}

/// The title let go of `[at, at + len)` (`len` 0: of the record at `at`).
pub(crate) fn protection_freed(at: usize, len: usize) {
    let mut all = PROTECTIONS.write().unwrap_or_else(|e| e.into_inner());
    if len == 0 {
        all.remove(&(at as u64));
    } else {
        cut_protections(&mut all, at as u64, at as u64 + len as u64);
    }
}

/// `[address, address + len)` cut where its memory class changes.
pub(crate) fn class_pieces(address: u64, len: u64) -> Vec<(u64, u64, usize)> {
    let end = address.saturating_add(len);
    let all = PROTECTIONS.read().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<(u64, u64, usize)> = Vec::new();
    let mut push = |a: u64, b: u64, c: usize| {
        if a >= b {
            return;
        }
        match out.last_mut() {
            Some(last) if last.2 == c && last.1 == a => last.1 = b,
            _ => out.push((a, b, c)),
        }
    };
    let mut at = address;
    let first = all.range(..=address).next_back().filter(|(_, (e, _))| *e > address).map(|(&s, _)| s);
    for (&s, &(e, p)) in all.range(first.unwrap_or(address)..end) {
        if s > at {
            push(at, s.min(end), mem_class::UNKNOWN);
        }
        push(s.max(at), e.min(end), mem_class::of_protection(p));
        at = e.max(at);
        if at >= end {
            break;
        }
    }
    if at < end {
        push(at, end, mem_class::UNKNOWN);
    }
    out
}

/// Whether the per-class counters run (`VICTORY_UNIFIED_STATS=1`): each
/// looks the class up under a lock shared by every refreshing thread.
pub(crate) fn unified_stats() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UNIFIED_STATS").is_some_and(|v| v == "1"))
}

/// Which memory classes still get shader writes copied back to title memory
/// (`VICTORY_UNIFIED_BACK`, a comma list of class names, `all`, or unset:
/// every class, as before). Classes left out keep what shaders wrote on
/// the host side: the title's CPU does not see it.
pub(crate) fn unified_back() -> Option<[bool; mem_class::COUNT]> {
    static KEEP: std::sync::OnceLock<Option<[bool; mem_class::COUNT]>> = std::sync::OnceLock::new();
    *KEEP.get_or_init(|| {
        // Hardware ray tracing: every shader write is copied back. With
        // writes left on the card, DXR lighting swapped between two states
        // every frame (dxr-1..3, 28-62 blinks per 1000 frames; 14 without).
        if crate::hwrt::requested() {
            if std::env::var_os("VICTORY_UNIFIED_BACK").is_some() {
                tracing::info!("VICTORY_UNIFIED_BACK: not used with hardware ray tracing (VICTORY_HW_RT=1)");
            }
            return None;
        }
        let v = std::env::var("VICTORY_UNIFIED_BACK").ok()?;
        if v.trim().is_empty() || v.trim() == "all" {
            return None;
        }
        let mut keep = [false; mem_class::COUNT];
        for name in v.split(',').map(str::trim) {
            match mem_class::NAMES.iter().position(|n| *n == name) {
                Some(i) => keep[i] = true,
                None => tracing::warn!(name, "VICTORY_UNIFIED_BACK: no such memory class"),
            }
        }
        tracing::info!(
            kept = mem_class::NAMES.iter().zip(keep).filter(|(_, k)| *k).map(|(n, _)| *n).collect::<Vec<_>>().join(","),
            "VICTORY_UNIFIED_BACK: shader writes copied back only in these memory classes"
        );
        Some(keep)
    })
}

/// Shader writes into `[address, address + len)`: counted per class; with
/// [`unified_back`], the pieces still to be copied back (all of it without).
/// `left`: the caller leaves all of it on the host side (counted only).
/// `wc_left`: the copy is one the write-combined rule leaves on the card
/// (`VICTORY_WC_NO_BACK`): its write-combined pieces stay there even when
/// the class is kept (small write-combined copies hold results the title
/// reads back, such as exposure: leaving all of them overexposed the opening).
///
/// `owner`: the copy the shaders write. A piece another host copy also holds
/// is copied back whatever its class (`VICTORY_UNIFIED_ALIAS`, on unless 0):
/// that copy is brought up to date from title memory, so a write left on
/// the card is lost to it. Faces came out with vertices pulled to one point
/// without this: data a pass writes into small write-combined buffers is
/// read by a later pass through another copy.
pub(crate) fn unified_pieces(address: u64, len: u64, left: bool, wc_left: bool, owner: Option<&Shadow>) -> Vec<(u64, u64)> {
    let keep = unified_back();
    if keep.is_none() && !unified_stats() {
        return if left { Vec::new() } else { vec![(address, address + len)] };
    }
    let pieces = class_pieces(address, len);
    let mut out = Vec::with_capacity(pieces.len());
    for (a, b, c) in pieces {
        CLASS_BYTES[0][c].fetch_add(b - a, Ordering::Relaxed);
        let left_here = left || !keep.is_none_or(|k| k[c]) || wc_left && c == mem_class::WRITE_COMBINED;
        let aliased = left_here
            && !left
            && unified_alias()
            && owner.is_some_and(|o| o.len < unified_alias_max() && shared_with_others(o, a, b));
        if aliased {
            ALIASED_BACK.fetch_add(b - a, Ordering::Relaxed);
        }
        if !left_here || aliased {
            CLASS_BYTES[1][c].fetch_add(b - a, Ordering::Relaxed);
            out.push((a, b));
        } else {
            CLASS_BYTES[2][c].fetch_add(b - a, Ordering::Relaxed);
        }
    }
    out
}

/// Whether [`unified_pieces`] copies back what another copy holds
/// (`VICTORY_UNIFIED_ALIAS`, on unless `0`).
pub(crate) fn unified_alias() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UNIFIED_ALIAS").is_none_or(|v| v != "0"))
}

/// The copies [`unified_pieces`] looks for other holders of
/// (`VICTORY_UNIFIED_ALIAS_MAX`, bytes, 1 MiB unless given): smaller ones.
/// What lies over a skipped piece is always a window of 1 MiB or more; the
/// write-combined rule has left copies of 1 MiB and more under windows on
/// the card without a fault in the picture, the small ones under them carry
/// what faces are skinned with.
pub(crate) fn unified_alias_max() -> u64 {
    static MAX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("VICTORY_UNIFIED_ALIAS_MAX").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1 << 20)
    })
}

/// Whether a host copy other than `owner` holds any of `[a, b)`.
pub(crate) fn shared_with_others(owner: &Shadow, a: u64, b: u64) -> bool {
    peek_overlapping(a, b - a).iter().any(|s| !std::ptr::eq(Arc::as_ptr(s), owner))
}

/// For the frame-rate line (`VICTORY_UNIFIED_STATS=1`): shader writes per
/// memory class, MB a frame: declared, given to the copy-back, left on the
/// host side; and those copied back because another copy holds them.
pub(crate) fn class_line(frames: f64) {
    if !unified_stats() {
        return;
    }
    let take = |k: usize| -> Vec<f64> {
        CLASS_BYTES[k].iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames / 1e6).collect()
    };
    let (declared, back, left) = (take(0), take(1), take(2));
    let aliased = ALIASED_BACK.swap(0, Ordering::Relaxed) as f64 / frames / 1e6;
    if declared.iter().all(|&v| v == 0.0) {
        return;
    }
    let row = |v: &[f64]| {
        mem_class::NAMES.iter().zip(v).map(|(n, v)| format!("{n} {v:.1}")).collect::<Vec<_>>().join(", ")
    };
    tracing::info!(
        "unified memory: shader writes per frame by memory class, MB: declared [{}]; to copy back [{}]; left on the host side [{}]; copied back as another copy holds them {aliased:.1}",
        row(&declared),
        row(&back),
        row(&left)
    );
}

/// The title asked for `[at, at + len)` write-combined: its CPU writes the
/// memory and does not read it (reads of such memory are uncached on the
/// console, the GDK's read-back memory is cacheable).
pub fn title_memory_write_combined(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let mut all = WRITE_COMBINED.write().unwrap_or_else(|e| e.into_inner());
    all.push((at as u64, (at + len) as u64));
}

/// The title let go of `[at, at + len)` (`len` 0: of the allocation at `at`):
/// write-combined regions in it are forgotten.
pub(crate) fn write_combined_freed(at: usize, len: usize) {
    let (at, end) = (at as u64, at.saturating_add(len) as u64);
    let mut all = WRITE_COMBINED.write().unwrap_or_else(|e| e.into_inner());
    all.retain(|&(from, to)| {
        if len == 0 {
            from != at
        } else {
            to <= at || from >= end
        }
    });
}

/// Whether all of `[start, start + len)` lies in write-combined title memory
/// (in one region the title asked for so: regions are hundreds of MB to GB).
pub(crate) fn is_write_combined(start: u64, len: u64) -> bool {
    let all = WRITE_COMBINED.read().unwrap_or_else(|e| e.into_inner());
    all.iter()
        .any(|&(from, to)| from <= start && start + len <= to)
}

pub(crate) fn update_gpu_ro_bounds(all: &[(u64, u64)]) {
    let (lo, hi) = match (all.first(), all.last()) {
        (Some(&(first, _)), Some(&(_, last))) => (first, last),
        _ => (0, 0),
    };
    GPU_READONLY_BOUNDS[0].store(lo, Ordering::Relaxed);
    GPU_READONLY_BOUNDS[1].store(hi, Ordering::Relaxed);
}

/// Whether shader UAV write declarations exclude GPU-read-only sub-ranges
/// (`VICTORY_GPU_RO_SKIP=0` disables it; `VICTORY_GPU_RO_CHECK=1` also leaves
/// full ranges declared so the compare pass can verify zero GPU writes hit
/// them). On by default.
pub(crate) fn gpu_ro_skip() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !gpu_ro_check() && std::env::var_os("VICTORY_GPU_RO_SKIP").is_none_or(|v| v != "0")
    })
}

/// Verification mode (`VICTORY_GPU_RO_CHECK=1`, off by default): keeps full
/// UAV ranges declared and warns if any GPU compare pass ever sees a changed
/// 64 KiB piece inside a GPU-read-only region.
pub(crate) fn gpu_ro_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_GPU_RO_CHECK").is_some_and(|v| v == "1"))
}

/// Records `[at, at + len)` as GPU-read-only title memory.
pub fn title_memory_gpu_readonly(at: usize, len: usize) {
    let Some(end) = (at as u64).checked_add(len as u64) else {
        return;
    };
    let start = at as u64;
    if len == 0 {
        return;
    }
    let mut all = GPU_READONLY.write().unwrap_or_else(|e| e.into_inner());
    let mut merged = Vec::with_capacity(all.len() + 1);
    let mut inserted = false;
    let (mut cur_s, mut cur_e) = (start, end);
    for &(a, b) in all.iter() {
        if b < cur_s {
            merged.push((a, b));
        } else if a > cur_e {
            if !inserted {
                merged.push((cur_s, cur_e));
                inserted = true;
            }
            merged.push((a, b));
        } else {
            cur_s = cur_s.min(a);
            cur_e = cur_e.max(b);
        }
    }
    if !inserted {
        merged.push((cur_s, cur_e));
    }
    *all = merged;
    update_gpu_ro_bounds(&all);
    drop(all);
    tracing::info!(
        start = format_args!("{start:#x}"),
        len = format_args!("{len:#x}"),
        "GPU-read-only title memory noted (VICTORY_GPU_RO_SKIP={})",
        u8::from(gpu_ro_skip())
    );
}

/// Removes `[at, at + len)` from GPU-read-only tracking (splitting any larger
/// interval that contains it).
pub fn title_memory_gpu_writable(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let start = at as u64;
    let end = start.saturating_add(len as u64);
    let hi = GPU_READONLY_BOUNDS[1].load(Ordering::Relaxed);
    if hi <= start || GPU_READONLY_BOUNDS[0].load(Ordering::Relaxed) >= end {
        return;
    }
    let mut all = GPU_READONLY.write().unwrap_or_else(|e| e.into_inner());
    let mut next = Vec::with_capacity(all.len() + 1);
    for &(a, b) in all.iter() {
        if b <= start || a >= end {
            next.push((a, b));
        } else {
            if a < start {
                next.push((a, start));
            }
            if b > end {
                next.push((end, b));
            }
        }
    }
    *all = next;
    update_gpu_ro_bounds(&all);
}

/// Lock-free check whether any GPU-read-only interval extends past `at`.
pub(crate) fn has_gpu_readonly_from(at: usize) -> bool {
    GPU_READONLY_BOUNDS[1].load(Ordering::Relaxed) > at as u64
}

/// The title let go of `[at, at + len)` (`len` 0: fallback when the caller
/// could not resolve an allocation extent): GPU-read-only intervals in it are
/// forgotten.
pub(crate) fn gpu_readonly_freed(at: usize, len: usize) {
    let start = at as u64;
    if GPU_READONLY_BOUNDS[1].load(Ordering::Relaxed) <= start {
        return;
    }
    if len != 0 {
        title_memory_gpu_writable(at, len);
        return;
    }
    let mut all = GPU_READONLY.write().unwrap_or_else(|e| e.into_inner());
    let before = all.len();
    all.retain(|&(a, _)| a != start);
    if all.len() != before {
        update_gpu_ro_bounds(&all);
    }
}

/// Whether `[start, start + len)` overlaps any GPU-read-only region.
pub(crate) fn overlaps_gpu_readonly(start: u64, len: u64) -> bool {
    let end = start.saturating_add(len);
    if len == 0
        || GPU_READONLY_BOUNDS[1].load(Ordering::Relaxed) <= start
        || GPU_READONLY_BOUNDS[0].load(Ordering::Relaxed) >= end
    {
        return false;
    }
    let all = GPU_READONLY.read().unwrap_or_else(|e| e.into_inner());
    let i = all.partition_point(|&(_, b)| b <= start);
    all.get(i).is_some_and(|&(a, _)| a < end)
}

pub(crate) fn wholly_gpu_readonly(from: usize, to: usize) -> bool {
    let (from, to) = (from as u64, to as u64);
    if to > GPU_READONLY_BOUNDS[1].load(Ordering::Relaxed) || from < GPU_READONLY_BOUNDS[0].load(Ordering::Relaxed) {
        return false;
    }
    let all = GPU_READONLY.read().unwrap_or_else(|e| e.into_inner());
    let i = all.partition_point(|&(_, end)| end <= from);
    all.get(i).is_some_and(|&(start, end)| start <= from && to <= end)
}

/// Subtracts GPU-read-only regions from `[start, start + len)`.
/// Returns `None` when nothing overlaps (fast path, zero allocation), or
/// `Some(remaining)` with the GPU-writable sub-ranges inside `[start, end)`.
pub(crate) fn writable_subranges(start: u64, len: u64) -> Option<Vec<(u64, u64)>> {
    let end = start.saturating_add(len);
    if len == 0
        || GPU_READONLY_BOUNDS[1].load(Ordering::Relaxed) <= start
        || GPU_READONLY_BOUNDS[0].load(Ordering::Relaxed) >= end
    {
        return None;
    }
    let all = GPU_READONLY.read().unwrap_or_else(|e| e.into_inner());
    let mut i = all.partition_point(|&(_, b)| b <= start);
    if all.get(i).is_none_or(|&(a, _)| a >= end) {
        return None;
    }
    let mut out = Vec::new();
    let mut cursor = start;
    while let Some(&(a, b)) = all.get(i) {
        if a >= end {
            break;
        }
        if a > cursor {
            out.push((cursor, a));
        }
        cursor = cursor.max(b.min(end));
        if cursor >= end {
            break;
        }
        i += 1;
    }
    if cursor < end {
        out.push((cursor, end));
    }
    Some(out)
}

/// Whether what shaders write into copies in the card's memory of
/// write-combined title memory stays on the card and is not compared,
/// fetched and merged into title memory (`VICTORY_WC_NO_BACK=1`; off by
/// default: an experiment).
///
/// The write-back of shader writes (`Shadow::gpu_writes`: hashes after
/// sends, compare passes after the lists, fetches of the pieces that differ
/// and their merge into title memory) keeps title memory the newest for the
/// title's CPU. Of what the gameplay frame compared (log
/// coolfox-20261126-184458), seven of the eight largest ranges, about 360 of
/// 730 MB a frame, lie in the title's write-combined memory (protection
/// 0x2404: 2.2 and 3.2 GB), and 36 MB a frame of it came back.
///
/// What it risks, and why it may hold:
/// - The title's CPU reading what shaders wrote there reads older bytes.
///   Write-combined memory is what the CPU writes and the GPU reads; read
///   back it is uncached on the console too, and results the CPU reads go
///   to cacheable memory.
/// - A page the CPU writes goes up whole from title memory (as before) and
///   so takes back what shaders wrote in the same 4 KiB page since: mixed
///   pages lose the shaders' bytes (with the write-back they were in title
///   memory). Not the dwords alone (`send_changed`): the title writing a
///   value it wrote before (a counter set to 0 again) would not go up.
/// - Another host copy of the same bytes (a texture placed there) does not
///   see what shaders wrote through title memory.
pub(crate) fn wc_no_back() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !crate::hwrt::requested() && std::env::var_os("VICTORY_WC_NO_BACK").is_some_and(|v| v == "1"))
}

/// With `VICTORY_UNIFIED_BACK`: whether the write-combined size rule takes
/// the write-combined pieces of any copy it applies to, not only copies all
/// of whose memory is write-combined (`VICTORY_WC_PIECES=1`). The title's
/// main graphics pool is one buffer over shader code, write-combined and
/// non-coherent regions: its copies were never left on the card.
pub(crate) fn wc_pieces() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WC_PIECES").is_some_and(|v| v == "1" || v == "2"))
}

/// `VICTORY_WC_PIECES=2`: the size rule takes write-combined pieces of any
/// copy at least that big, in the card's memory or not.
pub(crate) fn wc_pieces_any() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WC_PIECES").is_some_and(|v| v == "2"))
}

/// Whether [`wc_no_back`]'s size rule also takes copies in the PC's memory
/// (`VICTORY_WC_NO_BACK_PC=1`; off: only copies in the card's memory, as
/// before). What shaders write there stays in the copy as it does on the
/// card; the title's CPU does not see it.
pub(crate) fn wc_no_back_pc() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WC_NO_BACK_PC").is_some_and(|v| v == "1"))
}

/// The smallest copy whose shader writes [`wc_no_back`] leaves on the card,
/// in bytes (`VICTORY_WC_NO_BACK_MIN_KB`, or `VICTORY_WC_NO_BACK_MIN_BYTES`; 0 unset: all). With every copy
/// left, the 4070 SUPER's cutscenes went near black (run xd-wcnoback,
/// 2026-11-26: small results the title reads back, such as exposure, came
/// back stale) while most of the saving is in a few ranges of hundreds of MB.
pub(crate) fn wc_no_back_min() -> u64 {
    static MIN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MIN.get_or_init(|| {
        // `VICTORY_WC_NO_BACK_MIN_BYTES` takes precedence: what the title
        // reads back from write-combined memory (exposure) lies in copies of
        // 64-256 bytes, so a floor of 256 bytes or more keeps it coming back
        // while the many small copies above it stay on the card.
        if let Some(bytes) = std::env::var("VICTORY_WC_NO_BACK_MIN_BYTES").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
            return bytes;
        }
        std::env::var("VICTORY_WC_NO_BACK_MIN_KB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0) * 1024
    })
}

/// The active cutoff for leaving a WC copy's shader writes on the card.
pub(crate) fn wc_no_back_cutoff() -> Option<u64> {
    wc_no_back().then(wc_no_back_min)
}

/// Whether a title buffer in write-combined memory gets one copy, in card
/// memory the CPU maps (`D3D12_HEAP_TYPE_GPU_UPLOAD`: a resizable BAR, this
/// PC's 4070 SUPER has a 16 GiB one) instead of two sides
/// (`VICTORY_WC_BAR=1`; off by default). Honor the write-back size policy:
/// small shader results can feed title CPU reads or refreshes of other copies.
/// `VICTORY_WC_BAR=2` selects the original policy for comparison.
///
/// Refreshes write title memory into the mapping through the bus (as they
/// write a CPU's side now); shaders read and write the card's memory; there
/// is no CPU's side, no send of what changed (a copy on the card before each
/// submission), no hashes and no compare, and what shaders write stays
/// there as with [`wc_no_back`], whose risks it takes: the CPU reading the
/// mapping would cross the bus a few bytes at a time, so nothing of ours
/// reads it for shader writes. A refresh writes whole pages, so a page the
/// title writes takes back what shaders wrote in it.
///
/// What it costs: the same card memory as the card's side of a copy with
/// two sides, counted with them ([`card_limits`]) and made only while a
/// fifth of the budget is free; the PC's memory of the CPU's side is saved.
/// Copies already made, or turned down for room, keep their two sides or
/// stay in the PC's memory.
pub(crate) fn wc_bar(len: u64) -> bool {
    static MODE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let mode = MODE.get_or_init(|| std::env::var("VICTORY_WC_BAR").ok());
    wc_bar_allowed(mode.as_deref(), wc_no_back_cutoff(), len)
}

pub(crate) fn wc_bar_allowed(mode: Option<&str>, cutoff: Option<u64>, len: u64) -> bool {
    match mode {
        Some("1") => cutoff.is_some_and(|min| len >= min),
        Some("2") => true,
        _ => false,
    }
}

/// A buffer of `size` bytes in card memory the CPU maps, for [`wc_bar`],
/// counted with the card sides of copies ([`card_limits`]).
pub(crate) fn wc_mapped_for(size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    let (_, most) = card_limits();
    if size >= 1 << 30 {
        return None;
    }
    let host = host()?;
    if let Some([budget, used, ..]) = host.video_memory()
        && used + size > budget / 10 * 8
    {
        return None;
    }
    if CARD_BYTES[0].fetch_add(size, Ordering::Relaxed) + size > most {
        CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    let made = host.mapped_card_buffer(size, true);
    if made.is_none() {
        CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
    }
    made
}

/// Whether a refresh of a copy in the card's memory takes, and sends up,
/// the dwords that title memory changed and no others
/// (`VICTORY_SEND_CHANGED=1`; off: the 64 KiB pages written since it last
/// took them, whole). Off since run tile1-0: the room lost its indirect light
/// and geometry exploded; run bis1-0, the same but for this, was right.
///
/// A page that counts as written is mostly not the title's doing, or not all
/// of it: a word the title wrote, and around it what shaders wrote and the
/// title never touched; or only what the relay put into title memory, which
/// the card and the CPU's side hold already ([`Shadow::card_merge_relay`]).
/// Sent up whole, such a page goes over whatever the card holds there that
/// did not come back yet, or never will (a write through a view nobody
/// declared): what stood on the card, newer, was gone.
///
/// What it rests on: the CPU's side is what the card's side was last known
/// to hold, for every range no shader may be writing (no refresh touches
/// the others). So a dword goes up only if title memory holds another value
/// of it than the CPU's side, which then holds it too; title memory is read
/// once, what is compared is what is stored and sent. Dwords, not bytes:
/// no shader writes less, and the title's bytes beside a changed one in its
/// dword are those the CPU's side holds.
///
/// A page never taken goes up whole as long as no shader's write was ever
/// declared for the copy. After that it is compared as any other: the CPU's
/// side and the card's began as zeros, both.
///
/// What it cannot know: that the title wrote a value over the same value.
/// Where a shader wrote in between, through a view nobody declared, the
/// shader's stays.
pub(crate) fn send_changed() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        #[cfg(feature = "diagnostics")]
        if crate::copystat::mode() != 0 {
            return false;
        }
        std::env::var_os("VICTORY_SEND_CHANGED").is_some_and(|v| v != "0")
    })
}
