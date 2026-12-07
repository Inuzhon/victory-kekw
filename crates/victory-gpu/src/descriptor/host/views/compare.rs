use super::*;

/// Whether the memories of two placed texture views of one description begin
/// and end with the same bytes (4 KiB each end; title memory read as the
/// texture pass reads it). False where either cannot be read.
pub(crate) fn moved_whole(old: &View, new: &View) -> bool {
    let (View::Placed(false, resource, from), View::Placed(false, _, to)) = (old, new) else {
        return false;
    };
    let at = |d: &[u32]| u64::from(d[10]) | u64::from(d[11]) << 32;
    let Some(bytes) = crate::resource::placed_bytes(resource) else {
        return false;
    };
    same_ends(at(from), at(to), bytes, |at, out| crate::host::read_into(at as *const u8, out))
}

pub(crate) fn reserve_mip_read(bytes: usize) -> bool {
    const BYTES_PER_PRESENT: usize = 8 << 20;
    static USED: Mutex<(u64, usize)> = Mutex::new((0, 0));
    let Ok(mut used) = USED.try_lock() else { return false };
    let present = crate::queue::presented();
    if used.0 != present {
        *used = (present, 0);
    }
    if used.1 + bytes > BYTES_PER_PRESENT {
        return false;
    }
    used.1 += bytes;
    true
}

#[cfg(feature = "diagnostics")]
pub(crate) fn compare_moved_mips(
    old_key: u64, new_key: u64, kept: &ID3D12Resource, present: u64,
) -> Option<slot_history::MipComparison> {
    use windows::core::Interface;

    let old = view_at(old_key as u32, (old_key >> 32) as u32)?;
    let new = view_at(new_key as u32, (new_key >> 32) as u32)?;
    let moved = MovedMips::new(&old, &new)?;
    let MovedMips { ref layout, first_mip, layout_from, prefix_bytes, visible_bytes, .. } = moved;
    let end = layout.desc.mips;
    if !slot_history::reserve_mip_comparison(present, prefix_bytes) {
        return None;
    }
    let (old_snapshot, new_snapshot) = moved.read_pair(prefix_bytes);
    let old_bytes = old_snapshot.as_ref().and_then(MipPrefixRead::complete);
    let new_bytes = new_snapshot.as_ref().and_then(MipPrefixRead::complete);
    let prefix_equal = old_bytes.zip(new_bytes).map(|(old, new)| old == new);
    let visible_equal = old_bytes.zip(new_bytes)
        .and_then(|(old, new)| compare_visible_blocks(layout, first_mip, old, new));

    let copy = moved.old_copy();
    let old_kept_matches = copy.as_ref().map(|copy| copy.texture.as_raw() == kept.as_raw());
    let displayed = copy.as_ref().filter(|_| old_kept_matches == Some(true));
    let held = displayed.and_then(|copy| copy.holds.try_lock().ok().and_then(|held| *held));
    let held_from = held.map(|(first, _)| first);
    let held_prefix_bytes = held_from.filter(|&first| first < end).map(|first| layout.bytes_from(first));
    let (held_hash_status, held_hash_matches_new) = match (old_kept_matches, held, new_bytes) {
        (None, _, _) => ("old_copy_unavailable", None),
        (Some(false), _, _) => ("old_copy_not_kept", None),
        (Some(true), None, _) => ("held_hash_unavailable", None),
        (Some(true), Some((first, _)), _) if first != layout_from => ("held_hash_different_range", None),
        (Some(true), Some(_), None) => ("new_prefix_unreadable", None),
        (Some(true), Some((_, digest)), Some(bytes)) => {
            // Holds does not certify either a complete read or completion of
            // the upload that recorded it. Never use this as byte equality.
            ("unverified_staging_digest", Some(crate::texture::digest(bytes) == digest))
        }
    };
    Some(slot_history::MipComparison {
        first_mip, levels: end - first_mip, layout_from, prefix_bytes, visible_bytes,
        old_read_bytes: old_snapshot.as_ref().map(|read| read.amount),
        new_read_bytes: new_snapshot.as_ref().map(|read| read.amount),
        prefix_equal, visible_equal, old_kept_matches,
        old_host_serial: displayed.map(|copy| copy.serial),
        old_host_base: displayed.map(|copy| copy.base),
        held_from, held_prefix_bytes, held_hash_status, held_hash_matches_new,
    })
}

pub(crate) fn read_mip_prefix(address: usize, len: usize) -> MipPrefixRead {
    const PAGE: usize = 4096;
    let mut bytes = vec![0; len];
    let mut read = 0;
    let mut offset = 0;
    while offset < len {
        let at = address + offset;
        let size = (PAGE - at % PAGE).min(len - offset);
        if crate::host::read_into(at as *const u8, &mut bytes[offset..offset + size]) {
            read += size;
        }
        offset += size;
    }
    MipPrefixRead { bytes, amount: read }
}

/// Compare the BC blocks in the SRV's mip range, excluding tiling padding
/// and unrelated data that may share the prefix's mip tail.
#[cfg(feature = "diagnostics")]
pub(crate) fn compare_visible_blocks(
    layout: &victory_formats::texture::Layout, first: u32, old: &[u8], new: &[u8],
) -> Option<bool> {
    let mut old_linear = Vec::new();
    let mut new_linear = Vec::new();
    for (mip, level) in layout.mips.iter().enumerate().skip(first as usize) {
        let row = level.width as usize * layout.desc.element_bytes as usize;
        let len = row * level.height as usize;
        old_linear.resize(len, 0);
        new_linear.resize(len, 0);
        layout.detile(old, mip as u32, 0, &mut old_linear, row, len).ok()?;
        layout.detile(new, mip as u32, 0, &mut new_linear, row, len).ok()?;
        if old_linear != new_linear {
            return Some(false);
        }
    }
    Some(true)
}

/// Whether `[a, a + bytes)` and `[b, b + bytes)` hold the same first and last
/// 4 KiB (all of them under 8 KiB), read by `read` (false: unreadable).
pub(crate) fn same_ends(a: u64, b: u64, bytes: u64, read: impl Fn(u64, &mut [u8]) -> bool) -> bool {
    const END: u64 = 4096;
    if a == 0 || b == 0 || bytes == 0 {
        return false;
    }
    let ends = if bytes <= 2 * END { vec![(0, bytes)] } else { vec![(0, END), (bytes - END, END)] };
    let (mut x, mut y) = (vec![0u8; END as usize * 2], vec![0u8; END as usize * 2]);
    ends.into_iter().all(|(offset, len)| {
        let len = len as usize;
        read(a + offset, &mut x[..len]) && read(b + offset, &mut y[..len]) && x[..len] == y[..len]
    })
}

pub(crate) fn rewritten(kin: Kin, kept: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let class = match kin {
        Kin::Moved | Kin::Same => 0,
        Kin::Sized => 1,
        Kin::Other => 2,
        Kin::None => 3,
    };
    REWRITTEN[class].fetch_add(1, Relaxed);
    REWRITTEN[4].fetch_add(u64::from(kept), Relaxed);
    let n: u64 = REWRITTEN[..4].iter().map(|n| n.load(Relaxed)).sum();
    if n.is_multiple_of(5000) {
        tracing::info!(
            "slots that showed a texture and were written with another, since the start: {} of the same kind elsewhere, {} of another size, {} others, {} of another dimension; {} of them kept what they showed meanwhile (VICTORY_KEEP_SHOWN); moved ones checked: {} with the same bytes kept, {} with other bytes shown neutral (VICTORY_KEEP_SHOWN=checked)",
            REWRITTEN[0].load(Relaxed),
            REWRITTEN[1].load(Relaxed),
            REWRITTEN[2].load(Relaxed),
            REWRITTEN[3].load(Relaxed),
            REWRITTEN[4].load(Relaxed),
            CHECKED[0].load(Relaxed),
            CHECKED[1].load(Relaxed)
        );
    }
}

/// Diagnostics: whether a texture that a slot showed until its new one came
/// holds the new one's bytes (the title moved it), by the bytes their host
/// copies were filled from: equal, different, not known.
#[cfg(feature = "diagnostics")]
pub(crate) fn same_bytes(old: u64, new: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    static SEEN: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];
    let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
    let (Some(old), Some(new)) = (view(old), view(new)) else {
        return;
    };
    let held = |view: &View| {
        let View::Placed(false, resource, desc) = view else {
            return None;
        };
        let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
        crate::resource::texture_held(crate::resource::texture_at_made(address, resource)?)
    };
    let class = match kin(&old, &new) {
        Kin::Moved => 0,
        Kin::Same | Kin::None => return,
        _ => 3,
    };
    let which = match (held(&old), held(&new)) {
        (Some(a), Some(b)) if a == b => 0,
        (Some(a), Some(b)) if a.0 == b.0 => 1,
        _ => 2,
    };
    SEEN[class + which].fetch_add(1, Relaxed);
    let n: u64 = SEEN.iter().map(|n| n.load(Relaxed)).sum();
    if n.is_multiple_of(1000) {
        let seen: Vec<u64> = SEEN.iter().map(|n| n.load(Relaxed)).collect();
        tracing::info!(
            "slots that went on showing another texture until the new one came, since the start: of one of the same kind elsewhere {} had the new one's bytes, {} others, {} not known; of others {}, {}, {}",
            seen[0], seen[1], seen[2], seen[3], seen[4], seen[5]
        );
    }
}

/// For `crate::popwatch`, since the start: slots made null as they were
/// written with another texture, such that kept the old one, slots given the
/// neutral texture, slots made null as their memory was another's.
#[cfg(feature = "diagnostics")]
pub(crate) fn pop_causes() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    let all: u64 = REWRITTEN[..4].iter().map(|n| n.load(Relaxed)).sum();
    let kept = REWRITTEN[4].load(Relaxed);
    [all.saturating_sub(kept), kept, LATE[3].load(Relaxed), STALE[0].load(Relaxed)]
}

/// Whether a slot already made from its record is told so without the lock
/// (`VICTORY_QUICK_MIRROR=0`: with it, as before).
pub(crate) fn quick_mirror() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUICK_MIRROR").is_none_or(|v| v != "0"))
}

/// The records (`step` bytes each, the first is slot `first`) that differ
/// between `last` and `records` (of one length) go into `out` and `last`.
/// Most of a changed page is as it was: it is looked at sixteen records at a
/// time.
pub(crate) fn changed_records(last: &mut [u8], records: &[u8], step: usize, first: u32, out: &mut Vec<u32>) {
    const AT_A_TIME: usize = 16;
    let block = AT_A_TIME * step;
    for (b, (old, new)) in last.chunks_mut(block).zip(records.chunks(block)).enumerate() {
        if old == new {
            continue;
        }
        for (n, (old, new)) in old.chunks_exact_mut(step).zip(new.chunks_exact(step)).enumerate() {
            if old != new {
                old.copy_from_slice(new);
                out.push(first + (b * AT_A_TIME + n) as u32);
            }
        }
    }
}

/// Whether both are shader views of one texture the title placed in
/// memory: the same address and the same resource description, whatever
/// part of it each shows.
pub(crate) fn same_placed_texture(a: &View, b: &View) -> bool {
    match (a, b) {
        (View::Placed(false, resource, desc), View::Placed(false, other, other_desc)) => {
            // (Words 1 and 13 are the filler of the description's layout, not
            // part of what a texture is: `crate::resource::texture_at`.)
            let same = |from: usize, to: usize| resource[from..to] == other[from..to];
            resource[0] != 1 && resource[0] == other[0] && same(2, 13) && desc[10..12] == other_desc[10..12]
        }
        _ => false,
    }
}

/// A shader view of a texture the title placed in memory itself, as a view
/// of the resource made for that memory (on first use).
pub(crate) fn placed_texture(view: &View) -> Option<View> {
    const BUFFER: u32 = 1;
    let View::Placed(false, resource, desc) = view else {
        return None;
    };
    if resource[0] == BUFFER {
        return None;
    }
    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    let texture = crate::resource::texture_at(address, resource)?;
    crate::resource::want_level(texture, crate::resource::first_mip(desc));
    Some(View::Shader(texture as usize, desc[..10].try_into().ok()))
}
