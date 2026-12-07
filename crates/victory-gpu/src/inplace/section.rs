use super::*;

/// `VICTORY_INPLACE_PROBE`: 0 (unset) nothing; 1 the probe on memory of
/// its own at the first sweep, and the census 30 and 150 seconds later;
/// 2 also opens one part of the title's own memory for a moment at the
/// first census.
pub(crate) fn probe_level() -> u8 {
    static LEVEL: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| std::env::var("VICTORY_INPLACE_PROBE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// `VICTORY_INPLACE`: 0 (unset) off. 1: a window of title memory outside
/// buffers that lies in private memory committed whole is not copied: a
/// part of the title's allocation is opened as a host heap and the window
/// is a buffer placed over it ([`place_for`]). 2: title buffers too,
/// except the big ones in the card's memory. With the launcher's
/// `VICTORY_CARD_BUFFERS_MIN_KB=64` (or `VICTORY_CARD_ALL`) every registered
/// title buffer is one of those big ones, so stage 2 then places windows
/// only; it does not place buffers as its name suggests.
///
/// What stage 1 covers is private memory (`XMemVirtualAlloc`'s). View
/// memory (the page pool) is turned down here: its section is made
/// reserved, which the host refuses, and what a view shows changes when
/// the title maps pages.
///
/// What it assumes, for 2: nothing reads title memory that a submission
/// not yet run writes through such a buffer. With every submission waited
/// for that holds; with submissions in the air (the relay, on by default)
/// it does not, since the flights' rules know shader writes only by the
/// ranges copies declare. Do not combine 2 with late submissions: the host
/// warns at startup when it sees the combination, but nothing gates it.
///
/// shortcut: while a window is in place the title cannot decommit, free
/// or protect its pages (the call fails with error 87; the probe shows
/// it). The title's heaps are allocated once and kept, and nothing of the
/// kind was seen; [`title_memory_freeing`] is there for the runtime to
/// call before such a call once it takes them over.
pub(crate) fn level() -> u8 {
    static LEVEL: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| std::env::var("VICTORY_INPLACE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// `VICTORY_INPLACE_VIEW`: 0 (unset) off. 1: a window of title memory outside buffers that
/// lies in view memory (one contiguous run of one page-pool section) is placed over our own view
/// of that run instead of being copied - only where the window would otherwise be a copy in
/// system memory. The placed copy declares its shader writes to the copy machinery (Phase 5 of
/// `docs/copy-bridges.md`), so there is no flight gate. 2: title buffers too.
pub(crate) fn view_on() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_INPLACE_VIEW").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// The most title memory in place at once, in bytes
/// (`VICTORY_INPLACE_MB`, 4096): opening locks the pages into the PC's
/// memory, also those the title never touched.
pub(crate) fn most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| std::env::var("VICTORY_INPLACE_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(4096) << 20)
}

/// `[`Openability`]` of title memory `[start, start + len)`, as the view registry and Windows
/// report it now; no host object is created and the property is not reserved.
pub(crate) fn openability(start: u64, len: u64) -> Openability {
    let len = len.max(1);
    match cover(start as usize, len as usize) {
        Cover::Run(section, offset) => Openability::View { section, offset },
        Cover::Scattered => Openability::Refused(NotOpenable::Scattered),
        Cover::Holes => Openability::Refused(NotOpenable::Holes),
        Cover::None => {
            if private_whole(start as usize, len as usize) {
                Openability::Private
            } else {
                Openability::Refused(NotOpenable::Unmapped)
            }
        }
    }
}

/// Opens the 64 KiB pages that hold title memory `[start, start + len)`
/// as a heap of their own and places one buffer over all of them. `Err`
/// with nothing if the memory is not private memory committed whole
/// (nothing was asked of the host), with the host's error if it refused.
pub(crate) fn place_part(device: &ID3D12Device, start: u64, len: u64) -> Result<Placed, Option<windows::core::Error>> {
    let at = start & !(K64 as u64 - 1);
    let bytes = (start + len.max(1)).next_multiple_of(K64 as u64) - at;
    if !private_whole(at as usize, bytes as usize) {
        return Err(None);
    }
    let heap = open(device, From::Part(at as usize, bytes as usize)).map_err(Some)?;
    let buffer = place(device, &heap, 0, bytes).map_err(Some)?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + (start - at);
    Ok(Placed { buffer, heap, gpu, bias: start - at, keep: None })
}

/// Title memory `[start, start + len)` in place, for a window outside
/// buffers or a title buffer, if [`level`] asks for it and the memory can
/// be opened; `None` leaves the caller to make a copy, as before.
///
/// This is the first mechanism's policy (`VICTORY_INPLACE=1`, `=2`), which places a copy
/// wherever the memory can be opened. `=3` and more is the fallback policy
/// ([`place_fallback`]): it places only where the copy would otherwise stay in system memory,
/// so it must not also be taken by this path for a copy a device-local side would have served.
pub(crate) fn place_for(start: u64, len: u64, window: bool) -> Option<Placed> {
    let level = level();
    if level >= 3 || level < if window { 1 } else { 2 } {
        return None;
    }
    place_private(start, len, window)
}

/// Private title memory in place, if it can be opened; `None` leaves the caller to make a copy.
/// No switch here: the callers that ask it have done that ([`place_for`], [`place_fallback`]).
pub(crate) fn place_private(start: u64, len: u64, window: bool) -> Option<Placed> {
    // What the backing is, without opening anything. Only private memory is opened by this
    // stage; view memory is turned down here (a later stage opens a view of a section run) and
    // costs nothing to classify: the view registry already knows.
    match openability(start, len) {
        Openability::Private => {}
        Openability::View { section, offset } => {
            STATS[4].fetch_add(1, Ordering::Relaxed);
            crate::residency::direct_refused(len, crate::residency::NoDirect::NotOpenable);
            if STATS[4].load(Ordering::Relaxed) <= 8 {
                tracing::debug!(
                    start = format_args!("{start:#x}"),
                    len,
                    section = format_args!("{section:#x}"),
                    offset,
                    "title memory is a view of a section run: not opened by this stage"
                );
            }
            return None;
        }
        Openability::Refused(why) => {
            STATS[4].fetch_add(1, Ordering::Relaxed);
            crate::residency::direct_refused(len, crate::residency::NoDirect::NotOpenable);
            if STATS[4].load(Ordering::Relaxed) <= 8 {
                tracing::debug!(start = format_args!("{start:#x}"), len, ?why, "title memory cannot be opened: a copy instead");
            }
            return None;
        }
    }
    if STATS[1].load(Ordering::Relaxed) + STATS[3].load(Ordering::Relaxed) + len > most() {
        STATS[6].fetch_add(1, Ordering::Relaxed);
        crate::residency::direct_refused(len, crate::residency::NoDirect::Cap);
        return None;
    }
    let Some(host) = crate::host::host() else {
        crate::residency::direct_refused(len, crate::residency::NoDirect::HostUnavailable);
        return None;
    };
    if !part_opening(&host.device) {
        crate::residency::direct_refused(len, crate::residency::NoDirect::HostUnavailable);
        return None;
    }
    match place_part(&host.device, start, len) {
        Ok(placed) => {
            counted(window, len);
            Some(placed)
        }
        Err(None) => {
            STATS[4].fetch_add(1, Ordering::Relaxed);
            crate::residency::direct_refused(len, crate::residency::NoDirect::NotOpenable);
            None
        }
        Err(Some(e)) => {
            crate::residency::direct_refused(len, crate::residency::NoDirect::HostRefused);
            if STATS[5].fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::warn!(start = format_args!("{start:#x}"), len, error = %e, "title memory not opened in place: a copy instead");
            }
            None
        }
    }
}

/// Whether the device has the part-opening call (`ID3D12Device13`,
/// `OpenExistingHeapFromAddress1`), asked once per process: without it every placement is refused
/// as `HostUnavailable` and the copy is made as before, without a failed host call per ask.
pub(crate) fn part_opening(device: &ID3D12Device) -> bool {
    static CAPABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CAPABLE.get_or_init(|| device.cast::<ID3D12Device13>().is_ok())
}

/// How many section runs are open right now (for the tests).
#[cfg(test)]
pub(crate) fn region_count() -> usize {
    REGIONS.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// The heap and our view of the section run that holds `[at, end)` (64 KiB aligned), opened if
/// none does, and the title address the run starts at.
pub(crate) fn region_for(device: &ID3D12Device, at: u64, end: u64) -> Result<(ID3D12Heap, std::sync::Arc<SectionView>, u64), (crate::residency::NoDirect, String)> {
    use crate::residency::NoDirect;
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = regions.iter().find(|r| r.start <= at && end <= r.end) {
        return Ok((r.heap.clone(), r.view.clone(), r.start));
    }
    // The whole run of the title's views, if it is one and small enough to keep open; else only
    // the part asked for.
    // The duplicated handle is alive until the mapping is made: it is the exact section
    // generation the eligibility check was made against.
    let Some(stretch) = native_stretch(at as usize, (end - at) as usize) else {
        return Err((NoDirect::NotOpenable, format!("not one run of one section: {:?}", cover(at as usize, (end - at) as usize))));
    };
    let (first, run_bytes, run_offset) = (stretch.first, stretch.bytes, stretch.offset);
    let run_section = stretch.section as usize;
    let (area_start, area_bytes, section_offset) = if run_bytes as u64 <= REGION_MOST {
        (first as u64, run_bytes as u64, run_offset)
    } else {
        let Cover::Run(section, offset) = cover(at as usize, (end - at) as usize) else {
            return Err((NoDirect::NotOpenable, "not one run of one section".to_owned()));
        };
        debug_assert_eq!(section, run_section);
        (at, end - at, offset)
    };
    let area_bytes = area_bytes as usize;
    let Some(view) = SectionView::map(run_section, section_offset, area_bytes) else {
        return Err((NoDirect::HostRefused, "no view of the run".to_owned()));
    };
    if !committed(view.base(), area_bytes) {
        return Err((NoDirect::NotOpenable, "pages of the run are not committed".to_owned()));
    }
    let heap = match open(device, From::Part(view.base(), area_bytes)) {
        Ok(heap) => heap,
        Err(e) => return Err((NoDirect::HostRefused, format!("refused by the host: {e}"))),
    };
    regions.push(Region { start: area_start, end: area_start + area_bytes as u64, heap: heap.clone(), view: view.clone() });
    Ok((heap, view, area_start))
}

/// The title shows other pages at `[at, at + len)`: the region heaps there are dropped (what was
/// placed over them is let go by the caller); a view stays mapped while a placed buffer holds it.
pub(crate) fn forget_regions(at: usize, len: usize) {
    let (at, end) = (at as u64, (at as u64).saturating_add(len as u64));
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    regions.retain(|r| r.end <= at || r.start >= end);
}

/// [`place_view_checked`]'s work: the shared heap of the section run that holds
/// `[start, start + len)`, and one buffer placed in it over the aligned range. `Err` is the
/// reason a copy must be made and what the registry said.
pub(crate) fn place_view_part(device: &ID3D12Device, start: u64, len: u64) -> Result<Placed, (crate::residency::NoDirect, String)> {
    use crate::residency::NoDirect;
    let at = start & !(K64 as u64 - 1);
    let end = (start + len.max(1)).next_multiple_of(K64 as u64);
    let bytes = end - at;
    let (heap, view, region_start) = region_for(device, at, end)?;
    let buffer = match place(device, &heap, at - region_start, bytes) {
        Ok(buffer) => buffer,
        Err(e) => return Err((NoDirect::HostRefused, format!("no buffer placed in the heap: {e}"))),
    };
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + (start - at);
    Ok(Placed { buffer, heap, gpu, bias: start - at, keep: Some(view) })
}

/// [`place_fallback`]'s view-memory path, without the switch: our own view
/// of the aligned run of the section that holds `[start, start + len)`, a heap on it and a buffer
/// placed over it, with the in-place byte cap and the refusals counted.
pub(crate) fn place_view_checked(start: u64, len: u64, window: bool) -> Option<Placed> {
    use crate::residency::NoDirect;
    let at = start & !(K64 as u64 - 1);
    let bytes = (start + len.max(1)).next_multiple_of(K64 as u64) - at;
    if STATS[1].load(Ordering::Relaxed) + STATS[3].load(Ordering::Relaxed) + bytes > most() {
        STATS[6].fetch_add(1, Ordering::Relaxed);
        crate::residency::direct_refused(bytes, NoDirect::Cap);
        return None;
    }
    let Some(host) = crate::host::host() else {
        crate::residency::direct_refused(bytes, NoDirect::HostUnavailable);
        return None;
    };
    if !part_opening(&host.device) {
        crate::residency::direct_refused(bytes, NoDirect::HostUnavailable);
        return None;
    }
    match place_view_part(&host.device, start, len) {
        Ok(placed) => {
            counted(window, len);
            Some(placed)
        }
        Err((why, message)) => {
            let stat = if matches!(why, NoDirect::HostRefused) { 5 } else { 4 };
            let n = STATS[stat].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 8 || n.is_power_of_two() {
                tracing::warn!(start = format_args!("{start:#x}"), len, window, %message, "title memory not in place: a copy instead");
            }
            crate::residency::direct_refused(len, why);
            None
        }
    }
}

/// Which direct-placement paths a copy that was refused a device-local side may take, in order:
/// the page pool's view memory (`VICTORY_INPLACE_VIEW`), then private memory
/// (`VICTORY_INPLACE=3` and more, the fallback substitution). Pure, so the policy can be tested
/// without a device or the environment.
pub(crate) fn fallback_paths(level: u8, view: u8, window: bool) -> (bool, bool) {
    let view = view >= if window { 1 } else { 2 };
    let private = level >= 3;
    (view, private)
}

/// A direct placement where the policy refused the copy a device-local side: first the page
/// pool's view memory, then private memory. Those are exactly the copies that would otherwise
/// stay in system memory, so the memory class does not change; a carded copy is never replaced.
///
/// `None` leaves the caller to make the copy as before, which is the behaviour with the switches
/// off. Every refusal of an asked-for path is counted with its reason.
pub(crate) fn place_fallback(start: u64, len: u64, window: bool) -> Option<Placed> {
    let (view, private) = fallback_paths(level(), view_on(), window);
    if view && let Some(placed) = place_view_checked(start, len, window) {
        return Some(placed);
    }
    if private && let Some(placed) = place_private(start, len, window) {
        return Some(placed);
    }
    None
}

/// Something placed elsewhere (`crate::port`) in the same form: counted as
/// [`place_for`] counts, so that [`gone`] takes it off again.
pub(crate) fn counted(window: bool, bytes: u64) {
    let at = if window { 0 } else { 2 };
    STATS[at].fetch_add(1, Ordering::Relaxed);
    STATS[at + 1].fetch_add(bytes, Ordering::Relaxed);
}

/// What [`place_for`] gave is gone.
pub(crate) fn gone(window: bool, bytes: u64) {
    let at = if window { 0 } else { 2 };
    STATS[at].fetch_sub(1, Ordering::Relaxed);
    STATS[at + 1].fetch_sub(bytes, Ordering::Relaxed);
}

/// Whether anything is in place at all (a quick look, for callers that
/// would have to ask the system for a range first).
pub(crate) fn holds_any() -> bool {
    STATS[0].load(Ordering::Relaxed) + STATS[2].load(Ordering::Relaxed) != 0 || crate::port::holds_any()
}

/// Title memory `[at, at + len)` is about to show something else, or the
/// title is about to decommit, free or protect it: what is in place there
/// is let go (the tables forget it; its heap goes when the last list and
/// slot that hold it do). Called for memory the runtime maps anew, and
/// before the title's own `VirtualFree` (`crate::watch::title_memory_freed`).
pub fn title_memory_freeing(at: usize, len: usize) {
    // Our shared region heaps there: the title's addresses show other pages now.
    forget_regions(at, len);
    // Renderer port 1's regions there: no longer what the title shows.
    crate::port::forget(at, len);
    if STATS[0].load(Ordering::Relaxed) + STATS[2].load(Ordering::Relaxed) == 0 {
        return;
    }
    let gone = crate::shadow::in_place_let_go(at as u64, len as u64);
    STATS[7].fetch_add(gone, Ordering::Relaxed);
}

/// The line of what is in place, every ten seconds while [`level`] is on.
pub(crate) fn say() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 10_000 || LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    let s: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    tracing::info!(
        "title memory in place: {} windows {} MB, {} title buffers {} MB (no copy, no refresh, no copy-back); turned down: {} not private memory committed whole or not one section run, \
         {} refused by the host, {} over VICTORY_INPLACE_MB; {} let go because their memory changed",
        s[0],
        s[1] >> 20,
        s[2],
        s[3] >> 20,
        s[4],
        s[5],
        s[6],
        s[7]
    );
}

/// Opens a heap on memory the process has.
pub(crate) fn open(device: &ID3D12Device, from: From) -> windows::core::Result<ID3D12Heap> {
    // SAFETY: the calls take an address or a handle and check both
    // themselves; a refusal is an error code.
    unsafe {
        match from {
            From::Region(at) => device.cast::<ID3D12Device3>()?.OpenExistingHeapFromAddress(at as *const c_void),
            From::Part(at, bytes) => device.cast::<ID3D12Device13>()?.OpenExistingHeapFromAddress1(at as *const c_void, bytes),
            From::Section(handle) => device.cast::<ID3D12Device3>()?.OpenExistingHeapFromFileMapping(HANDLE(handle as *mut c_void)),
        }
    }
}

pub(crate) fn buffer_desc(size: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    }
}

/// A buffer of `size` bytes at `offset` (a multiple of 64 KiB) of an
/// opened heap, which shaders may read and write, in the common state.
pub(crate) fn place(device: &ID3D12Device, heap: &ID3D12Heap, offset: u64, size: u64) -> windows::core::Result<ID3D12Resource> {
    let mut placed: Option<ID3D12Resource> = None;
    // The heap is cross-adapter shared, so the buffer must say so too.
    let flags = D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    // SAFETY: plain creation in a live heap.
    unsafe { device.CreatePlacedResource(heap, offset, &buffer_desc(size, flags), D3D12_RESOURCE_STATE_COMMON, None, &mut placed)? };
    placed.ok_or_else(windows::core::Error::empty)
}

pub(crate) fn sync_view_bounds(v: &Views) {
    let min = v.views.first_key_value().map_or(usize::MAX, |(&base, _)| base);
    let max = v.views.last_key_value().map_or(0, |(&base, &(bytes, _, _))| base.saturating_add(bytes));
    VIEWS_MIN.store(min, Ordering::Release);
    VIEWS_MAX.store(max, Ordering::Release);
    PAGES_TWICE.store(v.pages_twice, Ordering::Release);
}

pub(crate) fn views() -> std::sync::RwLockReadGuard<'static, Views> {
    VIEWS.read().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn views_mut() -> std::sync::RwLockWriteGuard<'static, Views> {
    VIEWS.write().unwrap_or_else(|e| e.into_inner())
}

/// The runtime made a section of `bytes` for physical pages;
/// `native_importable` says this exact backing may be opened as a host heap.
/// In particular, disk-backed mappings under Wine are never eligible even
/// when the host import API itself returns success.
pub fn title_memory_section(section: usize, bytes: u64, native_importable: bool) {
    let mut v = views_mut();
    v.sections.retain(|s| s.0 != section);
    // A handle's number given out again: keep old views tied to their old
    // generation so they cannot inherit this section's eligibility.
    v.whole.retain(|w| w.0 != section);
    v.next_generation = v.next_generation.wrapping_add(1).max(1);
    let generation = v.next_generation;
    v.sections.push((section, bytes, native_importable, generation));
}

/// The runtime lets go of a section, and of its handle: no view the title
/// sees is of it any more, and [`beside`]'s view goes.
pub fn title_memory_section_gone(section: usize) {
    crate::alias_rt::section_gone(section);
    // Nothing of ours may outlive the section: the port's regions over it are forgotten here
    // (their views stay mapped only while placed buffers hold them).
    crate::port::section_gone(section);
    let whole = {
        let mut v = views_mut();
        v.sections.retain(|s| s.0 != section);
        let at = v.whole.iter().position(|w| w.0 == section);
        at.map(|i| v.whole.swap_remove(i).1)
    };
    if let Some(base) = whole.filter(|&base| base != 0) {
        // SAFETY: a view of ours. Who writes through it found the section
        // in a view the title saw and holds off its unmapping
        // (`crate::watch::title_memory_reading`), which came before this.
        unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: base as *mut c_void }) };
    }
}

/// The runtime mapped `[at, at + len)` as a view of `section` from
/// `offset` on. Call after [`crate::title_memory_remapped`] of the range.
pub fn title_memory_view(at: usize, len: usize, section: usize, offset: u64) {
    {
        let mut v = views_mut();
        v.views.insert(at, (len, section, offset));
        let identity = v
            .sections
            .iter()
            .find(|s| s.0 == section)
            .map(|s| SectionIdentity {
                handle: section,
                generation: s.3,
                native_importable: s.2,
            })
            .unwrap_or(SectionIdentity {
                handle: section,
                generation: 0,
                native_importable: false,
            });
        v.identities.insert(at, identity);
        for k in 0..len.div_ceil(K64) {
            let shown = v.pages.entry((section, offset + (k * K64) as u64)).or_default();
            shown.push(at + k * K64);
            let twice = shown.len() == 2;
            v.pages_twice += usize::from(twice);
        }
        sync_view_bounds(&v);
    }
    // This view is writable from now on: a guard over the same bytes at
    // another view must look at them again, and the pages are noted written
    // there (`crate::watch`).
    crate::watch::views_mapped(section, offset, len);
}

/// What `[at, at + len)` showed is gone ([`crate::title_memory_remapped`]):
/// the views that touch it are forgotten (the runtime tells again those it
/// maps anew).
pub(crate) fn views_gone(at: usize, len: usize) {
    // The hooked view heap's way to our view there goes too.
    crate::heap_hooks::views_gone(at, len);
    let mut v = views_mut();
    if v.views.is_empty() {
        return;
    }
    let end = at.saturating_add(len);
    let first = v.views.range(..=at).next_back().filter(|(base, view)| *base + view.0 > at).map(|(base, _)| *base);
    let gone: Vec<usize> = first.into_iter().chain(v.views.range(at.saturating_add(1)..end).map(|(base, _)| *base)).collect();
    for base in gone {
        let Some((bytes, section, offset)) = v.views.remove(&base) else {
            continue;
        };
        v.identities.remove(&base);
        for k in 0..bytes.div_ceil(K64) {
            let key = (section, offset + (k * K64) as u64);
            if let Some(pages) = v.pages.get_mut(&key) {
                let page = base + k * K64;
                let before = pages.len();
                pages.retain(|&shown| shown != page);
                let after = pages.len();
                if after == 0 {
                    v.pages.remove(&key);
                }
                v.pages_twice = v.pages_twice.saturating_sub(usize::from(before >= 2 && after < 2));
            }
        }
    }
    sync_view_bounds(&v);
}

/// The 64 KiB pages of `[start, end)` that the title shows at other
/// addresses too, in address order, each with those; not the ones it shows
/// in very many views (`crate::watch::MANY_VIEWS`).
pub(crate) fn shown_elsewhere(start: usize, end: usize) -> Vec<(usize, Vec<usize>)> {
    shown_elsewhere_in([(start, end)])
}

/// Resolves all of a landing job's spans under one view-table read lock.
pub(crate) fn shown_elsewhere_in(spans: impl IntoIterator<Item = (usize, usize)>) -> Vec<(usize, Vec<usize>)> {
    if PAGES_TWICE.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    let min = VIEWS_MIN.load(Ordering::Acquire);
    let max = VIEWS_MAX.load(Ordering::Acquire);
    if min >= max {
        return Vec::new();
    }
    let v = views();
    let mut out = Vec::new();
    if v.pages_twice == 0 {
        return out;
    }
    for (start, end) in spans {
        if start >= end || end <= min || start >= max {
            continue;
        }
        let first = v.views.range(..=start).next_back().filter(|(base, view)| *base + view.0 > start).map(|(base, _)| *base);
        for (&base, &(bytes, section, offset)) in v.views.range(first.unwrap_or(start)..end) {
            let from = start.max(base) & !(K64 - 1);
            for page in (from..end.min(base + bytes)).step_by(K64) {
                let Some(shown) = v.pages.get(&(section, offset + (page - base) as u64)) else {
                    continue;
                };
                if (2..=crate::watch::MANY_VIEWS).contains(&shown.len()) {
                    out.push((page, shown.iter().copied().filter(|&at| at != page).collect()));
                }
            }
        }
    }
    out
}

/// If `[start, start + len)` (rounded up to 64 KiB pages) is completely mapped
/// from one physical `Section` and at least one of its pages is currently
/// aliased at another virtual address (`shown.len() >= 2`), returns
/// `(section_handle, section_bytes, page_indices)`.
pub(crate) fn aliased_section_pages(start: usize, len: usize) -> Option<(usize, u64, Vec<u32>)> {
    if len == 0 || PAGES_TWICE.load(Ordering::Acquire) == 0 {
        return None;
    }
    let end = start.checked_add(len)?;
    if end <= VIEWS_MIN.load(Ordering::Acquire) || start >= VIEWS_MAX.load(Ordering::Acquire) {
        return None;
    }
    let v = views();
    if v.pages_twice == 0 {
        return None;
    }
    let page_start = start & !(K64 - 1);
    let page_end = start.checked_add(len)?.next_multiple_of(K64);
    let count = (page_end - page_start) / K64;
    let mut pages = Vec::with_capacity(count);
    let mut section_id: Option<usize> = None;
    let mut any_aliased = false;
    for at in (page_start..page_end).step_by(K64) {
        let (&base, &(_bytes, section, offset)) = v
            .views
            .range(..=at)
            .next_back()
            .filter(|(base, view)| at < *base + view.0)?;
        match section_id {
            None => section_id = Some(section),
            Some(prev) if prev != section => return None,
            Some(_) => {}
        }
        let page_off = offset + (at - base) as u64;
        if !any_aliased && v.pages.get(&(section, page_off)).is_some_and(|shown| shown.len() >= 2) {
            any_aliased = true;
        }
        pages.push((page_off / K64 as u64) as u32);
    }
    if !any_aliased {
        return None;
    }
    let section = section_id?;
    let section_bytes = v.sections.iter().find(|s| s.0 == section).map(|s| s.1)?;
    Some((section, section_bytes, pages))
}

/// The address of the 64 KiB page shown at `page` in every title view that
/// shows it, `page`'s own address included; empty if `page` is not a view.
pub(crate) fn pages_of(page: usize) -> Vec<usize> {
    let v = views();
    let Some((&base, &(bytes, section, offset))) = v.views.range(..=page).next_back() else {
        return Vec::new();
    };
    let within = page.wrapping_sub(base);
    if within >= bytes || !within.is_multiple_of(K64) {
        return Vec::new();
    }
    v.pages.get(&(section, offset + within as u64)).cloned().unwrap_or_default()
}

/// The title views that show any of the physical bytes `[offset, offset +
/// len)` of `section`, as `(address, bytes)` ranges in address order; not
/// those of a page shown in very many views (`MANY_VIEWS`).
pub(crate) fn views_of_section(section: usize, offset: u64, len: usize) -> Vec<(usize, usize)> {
    if len == 0 {
        return Vec::new();
    }
    let v = views();
    let end = offset.saturating_add(len as u64);
    let mut pages: Vec<usize> = Vec::new();
    let mut at = offset - offset % K64 as u64;
    while at < end {
        if let Some(shown) = v.pages.get(&(section, at))
            && shown.len() <= crate::watch::MANY_VIEWS
        {
            pages.extend(shown.iter().copied());
        }
        match at.checked_add(K64 as u64) {
            Some(next) => at = next,
            None => break,
        }
    }
    pages.sort_unstable();
    pages.dedup();
    let mut runs: Vec<(usize, usize)> = Vec::with_capacity(pages.len());
    for page in pages {
        match runs.last_mut() {
            Some((first, bytes)) if *first + *bytes == page => *bytes += K64,
            _ => runs.push((page, K64)),
        }
    }
    runs
}

/// How many bytes of `[at, at + len)` views of physical pages show; `None`
/// if no view touches it (nothing is mapped there, or memory of another
/// kind). The runtime's own record of what it mapped: no question to the
/// host.
pub(crate) fn shown_bytes(at: usize, len: usize) -> Option<u64> {
    let end = at.saturating_add(len);
    let v = views();
    let first = v.views.range(..=at).next_back();
    let rest = v.views.range(at.saturating_add(1)..end.max(at.saturating_add(1)));
    let (mut there, mut any) = (0u64, false);
    for (&base, view) in first.into_iter().chain(rest) {
        let (from, to) = (base.max(at), base.saturating_add(view.0).min(end));
        if from < to {
            there += (to - from) as u64;
            any = true;
        }
    }
    any.then_some(there)
}

/// What of `[at, at + len)` views of physical pages show, in order, pieces
/// that touch as one: (address, bytes). Empty: nothing, or memory of another
/// kind.
pub(crate) fn shown_runs(at: usize, len: usize) -> Vec<(usize, usize)> {
    let end = at.saturating_add(len);
    let v = views();
    let first = v.views.range(..=at).next_back();
    let rest = v.views.range(at.saturating_add(1)..end.max(at.saturating_add(1)));
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (&base, view) in first.into_iter().chain(rest) {
        let (from, to) = (base.max(at), base.saturating_add(view.0).min(end));
        if from >= to {
            continue;
        }
        match runs.last_mut() {
            Some((run, bytes)) if *run + *bytes == from => *bytes += to - from,
            _ => runs.push((from, to - from)),
        }
    }
    runs
}


impl SectionView {
/// Maps `bytes` of `section` from `offset` at an address of ours. The pages must be
/// committed (the caller checks it first); no heap is opened here.
pub(crate) fn map(section: usize, offset: u64, bytes: usize) -> Option<std::sync::Arc<SectionView>> {
    // SAFETY: the handle of a section the runtime made and still has a view of; a view of
    // our own of a committed range (`crate::port::open_region` asks `committed` first).
    let base = unsafe { mem::MapViewOfFile(section as _, mem::FILE_MAP_WRITE, (offset >> 32) as u32, offset as u32, bytes) }.Value as usize;
    if base == 0 {
        tracing::warn!(section = format_args!("{section:#x}"), offset, bytes, error = %std::io::Error::last_os_error(), "no view of the title's pages beside its own");
        return None;
    }
    Some(std::sync::Arc::new(SectionView { base }))
}

pub(crate) fn base(&self) -> usize {
    self.base
}
}
