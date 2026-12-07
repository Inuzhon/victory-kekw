use super::*;

/// Whether we run under Wine (its ntdll exports `wine_get_version`).
pub(crate) fn on_wine() -> bool {
    static WINE: LazyLock<bool> = LazyLock::new(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // SAFETY: plain lookups in ntdll, always loaded.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
        }
    });
    *WINE
}

/// Expands `[at, at + size)` to the whole 4 KiB host pages that Windows
/// `VirtualProtect` / `VirtualAlloc2` modify.
pub(crate) fn page_aligned_range(at: usize, size: usize) -> Option<(usize, usize)> {
    if at == 0 || size == 0 {
        return None;
    }
    let start = at & !(HOST_PAGE - 1);
    let end = at.checked_add(size)?.checked_next_multiple_of(HOST_PAGE)?;
    Some((start, end - start))
}

pub(crate) fn classify_gpu_protection(asked: u32) -> GpuProtection {
    if asked & PAGE_GRAPHICS_RO_MASK != 0 && asked & PAGE_GRAPHICS_RW_MASK == 0 {
        GpuProtection::ReadOnly
    } else if asked & PAGE_GRAPHICS_RW_MASK != 0
        || asked & (PAGE_GRAPHICS_NOACCESS | PAGE_GRAPHICS_RO_MASK) == 0
    {
        // Either explicitly GPU-writable or no GPU protection bits (e.g.
        // plain `PAGE_READWRITE` on re-commit/re-protect): conservatively
        // clear any prior read-only tracking so it cannot stay stale.
        GpuProtection::Clear
    } else {
        GpuProtection::Keep
    }
}

pub(crate) fn note_gpu_protection(at: usize, size: usize, asked: u32) {
    let Some((at, size)) = page_aligned_range(at, size) else {
        return;
    };
    victory_gpu::title_memory_protection(at, size, asked);
    match classify_gpu_protection(asked) {
        GpuProtection::ReadOnly => victory_gpu::title_memory_gpu_readonly(at, size),
        GpuProtection::Clear => victory_gpu::title_memory_gpu_writable(at, size),
        GpuProtection::Keep => {}
    }
}

/// Reserves [`TITLE_SPARE`] (address space only); call it first thing.
pub fn reserve_title_spare() {
    reserve_low_spare();
    const MEM_TOP_DOWN: u32 = 0x10_0000;
    let mb = std::env::var("VICTORY_TITLE_SPARE_MB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(8192);
    if mb == 0 {
        return;
    }
    let (lowest, highest) = address_range(0);
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: 0,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: a fresh reservation; the parameter points at `requirements`,
    // which outlives the call.
    let at = unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            mb << 20,
            MEM_RESERVE | MEM_TOP_DOWN,
            PAGE_NOACCESS,
            &mut parameter,
            1,
        )
    };
    if at.is_null() {
        tracing::warn!(mb, error = %std::io::Error::last_os_error(), "title spare not reserved");
        return;
    }
    *TITLE_SPARE.lock().unwrap_or_else(|e| e.into_inner()) = at as usize;
    tracing::info!(mb, at = format_args!("{at:p}"), "address space kept for the title (VICTORY_TITLE_SPARE_MB)");
}

/// Reserves [`LOW_SPARE`]; called by [`reserve_title_spare`].
pub(crate) fn reserve_low_spare() {
    let mb = std::env::var("VICTORY_LOW_SPARE_MB").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(512);
    if mb == 0 {
        return;
    }
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: 0x1_0000 as *mut c_void,
        HighestEndingAddress: u32::MAX as usize as *mut c_void,
        Alignment: 0,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: a fresh reservation; the parameter points at `requirements`,
    // which outlives the call.
    let at = unsafe { VirtualAlloc2(GetCurrentProcess(), std::ptr::null(), mb << 20, MEM_RESERVE | 0x10_0000, PAGE_NOACCESS, &mut parameter, 1) };
    if at.is_null() {
        tracing::warn!(mb, error = %std::io::Error::last_os_error(), "no address space below 4 GiB kept for the title (VICTORY_LOW_SPARE_MB)");
        return;
    }
    *LOW_SPARE.lock().unwrap_or_else(|e| e.into_inner()) = at as usize;
    tracing::info!(mb, at = format_args!("{at:p}"), "address space below 4 GiB kept for the title (VICTORY_LOW_SPARE_MB)");
}

/// Gives [`TITLE_SPARE`] and [`LOW_SPARE`] back: whether there was one.
pub(crate) fn release_title_spare() -> bool {
    let mut freed = false;
    for spare in [&TITLE_SPARE, &LOW_SPARE] {
        let mut spare = spare.lock().unwrap_or_else(|e| e.into_inner());
        if *spare != 0 {
            // SAFETY: our own reservation, nothing in it.
            freed |= unsafe { VirtualFree(*spare as *mut c_void, 0, MEM_RELEASE) } != 0;
            *spare = 0;
        }
    }
    freed
}

/// The largest free run of addresses in [`lowest`, `highest`], and how many
/// free runs there are: said when a reservation there is refused.
pub(crate) fn largest_free_gap(lowest: usize, highest: usize) -> (usize, usize) {
    const MEM_FREE: u32 = 0x1_0000;
    let (mut at, mut best, mut runs) = (lowest, 0usize, 0usize);
    while at < highest {
        // SAFETY: plain data, filled by the call.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is an out-parameter of the right size.
        let n = unsafe {
            VirtualQueryEx(GetCurrentProcess(), at as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>())
        };
        if n == 0 || info.RegionSize == 0 {
            break;
        }
        let end = (info.BaseAddress as usize).saturating_add(info.RegionSize).min(highest);
        if info.State == MEM_FREE {
            runs += 1;
            best = best.max(end - at);
        }
        at = end;
    }
    (best, runs)
}

/// Whether the title's reservations in its window are placed at an address
/// our own walk of the window found ([`reserve_first_fit`]), not by the
/// system's search (`VICTORY_XMEM_OWN_SEARCH=0`: the system's, as before).
/// On a second start with a saved pipeline library, its pipelines starting
/// early beside the title's 3.9 GB placeholder, the system's search for that
/// placeholder ran 27 s in the kernel (`nt!RtlFindClearBitsEx` under
/// `MiFindEmptyAddressRange`) holding the process's address-space lock; the
/// graphics kernel's memory manager (`dxgmms2`), waiting for that lock under
/// its own, held up every program's GPU allocations behind it, and the PC
/// needed its power button (a kernel dump, trustno1-coder/VIctory-NVIDIA#3765,
/// also #2737). A walk of the regions (`VirtualQueryEx`, a few hundred) holds
/// no lock that long, and an address given to the system is not searched for:
/// with it, the same saved library started twice on the reporter's PC.
pub(crate) fn own_search() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var_os("VICTORY_XMEM_OWN_SEARCH").is_some_and(|v| v == "0");
        tracing::info!(
            on,
            "the title's reservations in its window are placed by our own walk of it, not the system's search (VICTORY_XMEM_OWN_SEARCH=0: the system's)"
        );
        on
    })
}

/// The first address from `from` at which `size` bytes, `align`ed (64 KiB at
/// least, the allocation granularity), fit inside one free region of
/// `regions` (start, length, free; in address order) and end by `highest`
/// (the window's last address, inclusive). Regions are read only as far as
/// the first that holds it.
pub(crate) fn first_fit(
    regions: impl IntoIterator<Item = (usize, usize, bool)>,
    from: usize,
    highest: usize,
    size: usize,
    align: usize,
) -> Option<usize> {
    let align = align.max(64 << 10).next_power_of_two();
    let limit = highest.saturating_add(1);
    regions.into_iter().filter(|&(_, _, free)| free).find_map(|(start, len, _)| {
        let end = start.saturating_add(len).min(limit);
        let at = start.max(from).checked_add(align - 1)? & !(align - 1);
        (at < end && end - at >= size).then_some(at)
    })
}

/// This process's regions of addresses from `from` up to `highest`: start,
/// length and whether free, in address order, each asked for as it is read.
pub(crate) fn regions(from: usize, highest: usize) -> impl Iterator<Item = (usize, usize, bool)> {
    const MEM_FREE: u32 = 0x1_0000;
    let mut at = from;
    std::iter::from_fn(move || {
        if at > highest {
            return None;
        }
        // SAFETY: plain data, filled by the call.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is an out-parameter of the right size.
        let n = unsafe {
            VirtualQueryEx(GetCurrentProcess(), at as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>())
        };
        let start = info.BaseAddress as usize;
        let next = start.saturating_add(info.RegionSize);
        if n == 0 || info.RegionSize == 0 || next <= at {
            return None;
        }
        at = next;
        Some((start, info.RegionSize, info.State == MEM_FREE))
    })
}

/// Reserves (or reserves and commits, as `kind` says) `size` bytes in
/// [`lowest`, `highest`] at the first place [`first_fit`] finds there, the
/// address given to the system so that it searches nothing. Tried a few
/// times, further on each time, as another thread may take the place between
/// the walk and the call; `None` when nothing fits or every try was refused
/// (the system's own search is asked then).
pub(crate) fn reserve_first_fit(
    lowest: usize,
    highest: usize,
    size: usize,
    align: usize,
    kind: u32,
    protect: u32,
) -> Option<*mut c_void> {
    let step = align.max(64 << 10).next_power_of_two();
    // Not from 0 (the 32-bit window's start): a null address is the system's
    // to choose, anywhere.
    let mut from = lowest.max(step);
    for _ in 0..4 {
        let at = first_fit(regions(from, highest), from, highest, size, align)?;
        // SAFETY: a free range of our own addresses, as the walk just found
        // it; the system refuses it if it has been taken since.
        let got = unsafe { VirtualAlloc2(GetCurrentProcess(), at as *const c_void, size, kind, protect, std::ptr::null_mut(), 0) };
        if !got.is_null() {
            return Some(got);
        }
        from = at.saturating_add(step);
    }
    None
}

/// For tests: `VICTORY_TEST_REFUSE_MB=<n>` acts as if Windows refused the
/// title's first reservation of `n` MiB (rounded down) at an address of our
/// choice: 6236 for its 6.5 GB heap.
pub(crate) fn refuse_for_test(size: usize) -> bool {
    static AT_LEAST: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(at_least) = *AT_LEAST.get_or_init(|| {
        std::env::var("VICTORY_TEST_REFUSE_MB").ok()?.trim().parse::<usize>().ok().map(|mb| mb << 20)
    }) else {
        return false;
    };
    size >> 20 == at_least >> 20 && !DONE.swap(true, std::sync::atomic::Ordering::Relaxed)
}

/// The addresses XMem `flags` allow, first and last: the low 4 GiB for
/// 32-bit memory; else from 4 GiB (kept for 32-bit requests, which the
/// title's big pools would otherwise crowd out) up to 46 down to 40 bits
/// from the field at bit 12, or 40 bits without one: the console keeps
/// title memory there, and its ray-tracing structures must be (
/// the title's BVH builder refuses one above; the title asks for its GPU heap
/// with no field). Decision 0001.
pub(crate) fn address_range(flags: u64) -> (usize, usize) {
    let bits = match (flags & ADDRESS_32BIT, flags >> 12 & 7) {
        (0, 0) => 40,
        (0, field) => 47 - field,
        _ => return (0, u32::MAX as usize),
    };
    // Below the by-address directory's reach: the title's pools fit there
    // many times over, and shaders read nothing above it.
    (1 << 32, (1 << bits.min(TITLE_TOP_BITS as u64)) - 1)
}

pub extern "system" fn XMemVirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    flags: u64,
    protect: u32,
) -> *mut c_void {
    // Asked of addresses a lazy view shows: as if the view were mapped.
    if !base.is_null() {
        materialize_for(base as usize, size, Touch::TitleCall);
    }
    let (lowest, highest) = address_range(flags);
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: if kind & (PAGES_2M | PAGES_64K_BIT) == PAGES_2M || flags & ALIGN_2M != 0 {
            2 * MIB
        } else {
            0
        },
    };
    let asked = protect;
    let mut protect = match protect & HOST_PROTECTION {
        0 => PAGE_NOACCESS,
        p => p,
    };
    // A reservation of 64 KiB pages takes physical pages later
    // (`XMemMapPhysicalPages`); on the host only a placeholder can.
    // shortcut: committing part of such a reservation later would fail
    // (the title's 23 calls never do); replace that part of the
    // placeholder then.
    let placeholder = kind & PAGES_64K == PAGES_64K && kind & MEM_COMMIT == 0;
    if placeholder && kind & MEM_REPLACE_PLACEHOLDER != 0 {
        // Part of a placeholder the title split: it stays one.
        // Still record console GPU page-protection bits (e.g.
        // PAGE_GRAPHICS_EXECUTE_READ vs PAGE_GRAPHICS_READWRITE on split
        // sub-regions of a shared placed buffer).
        if !base.is_null() {
            note_gpu_protection(base as usize, size, asked);
        }
        return base;
    }
    let mut kind = kind & !(PAGES_2M | PAGES_64K_BIT);
    if placeholder {
        kind |= MEM_RESERVE | MEM_RESERVE_PLACEHOLDER;
    }
    // VirtualAlloc2 requires PAGE_NOACCESS for both translated and explicit placeholders.
    if kind & MEM_RESERVE_PLACEHOLDER != 0 {
        protect = PAGE_NOACCESS;
    }
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // Address requirements apply to reservations at an address of our choice.
    let constrained = base.is_null();
    // A reservation can be watched at a title-chosen address too. Keep
    // placeholder operations and explicit requests for write watching as asked.
    let watch_placement = !constrained
        && kind & MEM_RESERVE != 0
        && kind & (MEM_RESERVE_PLACEHOLDER | MEM_REPLACE_PLACEHOLDER | MEM_WRITE_WATCH) == 0;
    if constrained {
        kind |= MEM_RESERVE;
    }
    // The GPU side copies only the pages the title wrote since its last
    // copy (`victory_gpu`, decision 0007). Placeholders cannot be watched.
    if watch_placement || constrained && kind & MEM_RESERVE_PLACEHOLDER == 0 {
        kind |= MEM_WRITE_WATCH;
    }
    const MEM_TOP_DOWN: u32 = 0x10_0000;
    let align = requirements.Alignment;
    let mut allocate = |kind: u32| {
        // In the window, at the place our own walk of it found (see
        // [`own_search`]); from its top, as the system finds it.
        if constrained
            && kind & MEM_TOP_DOWN == 0
            && own_search()
            && let Some(at) = reserve_first_fit(lowest, highest, size, align, kind, protect)
        {
            return at;
        }
        // SAFETY: the title's own arguments, cleaned of console bits; the
        // parameter points at `requirements`, which outlives the call.
        unsafe {
            VirtualAlloc2(
                GetCurrentProcess(),
                base,
                size,
                kind,
                protect,
                if constrained {
                    &mut parameter
                } else {
                    std::ptr::null_mut()
                },
                constrained.into(),
            )
        }
    };
    let mut at = if constrained && refuse_for_test(size) { std::ptr::null_mut() } else { allocate(kind) };
    if at.is_null() && constrained {
        let error = std::io::Error::last_os_error();
        let (gap, runs) = largest_free_gap(lowest, highest);
        let spare = release_title_spare();
        if spare {
            at = allocate(kind);
        }
        tracing::warn!(
            size,
            kind = format_args!("{kind:#x}"),
            flags = format_args!("{flags:#x}"),
            %error,
            largest_free_mb = gap >> 20,
            free_runs = runs,
            spare_given_back = spare,
            at = format_args!("{at:p}"),
            "XMemVirtualAlloc: no room at first in the title's window"
        );
    }
    if at.is_null() && watch_placement {
        // Keep the title's placement usable if the host refuses to watch it.
        kind &= !MEM_WRITE_WATCH;
        at = allocate(kind);
        if !at.is_null() {
            tracing::warn!(
                size,
                at = format_args!("{at:p}"),
                "XMemVirtualAlloc placement taken unwatched"
            );
        }
    }
    if !at.is_null() && kind & MEM_WRITE_WATCH == 0 && size >= 1 << 20 {
        // Copies of such memory on the GPU side are taken whole at every
        // refresh: said for the first ones, to tell who makes them.
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
            tracing::info!(
                at = format_args!("{:#x}", at as usize),
                size,
                kind = format_args!("{kind:#x}"),
                flags = format_args!("{flags:#x}"),
                asked_at = format_args!("{:#x}", base as usize),
                "XMemVirtualAlloc without write watching (the title's own address, or a placeholder)"
            );
        }
    }
    if at.is_null() {
        let error = std::io::Error::last_os_error();
        if kind & MEM_COMMIT != 0 {
            commit_refused(size, "virtual memory", error);
        } else {
            tracing::warn!(
                size,
                kind = format_args!("{kind:#x}"),
                flags = format_args!("{flags:#x}"),
                %error,
                "XMemVirtualAlloc refused"
            );
        }
    }
    if base.is_null() {
        tracing::debug!(
            size,
            kind = format_args!("{kind:#x}"),
            flags = format_args!("{flags:#x}"),
            at = format_args!("{at:p}"),
            "XMemVirtualAlloc"
        );
    }
    if !at.is_null() && !placeholder {
        victory_gpu::title_memory_allocated(at as usize, size);
    }
    // For hosts that cannot be asked whether memory is a placeholder (Wine).
    if !at.is_null() && kind & MEM_RESERVE_PLACEHOLDER != 0 {
        victory_gpu::title_placeholder_reserved(at as usize, size);
    }
    // Write-combined: memory the title's CPU writes and does not read.
    if !at.is_null() && asked & 0x400 != 0 {
        victory_gpu::title_memory_write_combined(at as usize, size);
    }
    if !at.is_null() {
        // Fresh reservation (null-base or fixed-address): clear any stale
        // GPU-read-only records before applying this reservation's protection.
        if kind & MEM_RESERVE != 0
            && let Some((page_at, page_size)) = page_aligned_range(at as usize, size)
        {
            victory_gpu::title_memory_gpu_writable(page_at, page_size);
        }
        note_gpu_protection(at as usize, size, asked);
    }
    // (the game asks for its 32-bit heap with kind 0x42000,
    // without the 64 KiB page bits: not `placeholder` above, though the host
    // makes a placeholder of it all the same.)
    if !at.is_null() && constrained && kind & MEM_COMMIT == 0 && flags & ADDRESS_32BIT != 0 {
        LOW_RESERVATIONS.lock().unwrap_or_else(|e| e.into_inner()).push((at as usize, size));
        if kind & MEM_RESERVE_PLACEHOLDER != 0 && flags == (GRAPHICS | ADDRESS_32BIT) {
            victory_gpu::title_graphics_reservation(at as usize, size);
        }
        tracing::info!(at = format_args!("{:#x}", at as usize), size, "renderer port 1: a 32-bit graphics reservation of the title (its pages are arranged in address order when mapped)");
    }
    note_protection(asked, kind, flags, at as usize, size);
    at
}

/// What the title asks its memory to be (the console's protection, with the
/// bits that say how each processor reaches it: 0x200 uncached, 0x400
/// write-combined, 0x800 and on the GPU's): said for the 1st, 2nd, 4th.. time of
/// each, with how much so far. (For placing it: memory the CPU reaches
/// uncached or write-combined is memory it does not read.)
pub(crate) fn note_protection(protect: u32, kind: u32, flags: u64, at: usize, size: usize) {
    type Seen = std::collections::HashMap<(u32, u32, u64), (u64, usize)>;
    static SEEN: std::sync::Mutex<Option<Seen>> = std::sync::Mutex::new(None);
    let (n, bytes) = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let e = seen.get_or_insert_with(Default::default).entry((protect, kind, flags)).or_default();
        *e = (e.0 + 1, e.1 + size);
        *e
    };
    if n.is_power_of_two() {
        tracing::info!(
            "title memory asked for as protection {protect:#x}, kind {kind:#x}, flags {flags:#x}: {n} times, {} MB, last {at:#x}+{size:#x}",
            bytes >> 20
        );
    }
}

// shortcut: every committed page reports graphics memory and no tag, since
// all of it is GPU-reachable here (the title's BVH builder, the
// only caller, wants graphics memory); remember the flags of
// `XMemVirtualAlloc` regions if a title tells CPU-only memory apart.
pub extern "system" fn XMemVirtualQuery(
    process: HANDLE,
    address: *const c_void,
    out: *mut BasicInformation,
) -> BOOL {
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    // A lazy view is committed memory to the title.
    materialize_for(address as usize, 1, Touch::TitleCall);
    // SAFETY: the title passes room for the whole structure; the host
    // fails on a null one.
    unsafe {
        if VirtualQueryEx(process, address, out.cast(), size) == 0 {
            return 0;
        }
        let info = &mut *out;
        info.flags = if info.host.State == MEM_COMMIT {
            GRAPHICS
        } else {
            0
        };
        info.tag_code = 0;
        info.tag = [0; 4];
    }
    1
}

pub(crate) fn layout(size: usize, attributes: u64) -> Option<Layout> {
    let align = (1usize << (attributes >> ALIGNMENT_SHIFT & 0x1f)).max(HEADER);
    Layout::from_size_align(size.checked_add(align)?, align).ok()
}

/// `VICTORY_WATCH_LARGE_XMEM=0`: keep large blocks on the host heap.
pub(crate) fn watch_large() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WATCH_LARGE_XMEM").is_none_or(|v| v != "0"))
}

/// Reserves a large block so the kernel can report which pages were written.
/// Uses [`address_range`] so 64-bit allocations stay out of the low 4 GiB
/// reserved for 32-bit requests and within the 64-bit upper bound.
/// The GPU rounds its write-watch queries out to 64 KiB boundaries.
pub(crate) fn watched_reservation(layout: Layout) -> *mut c_void {
    let large_align = layout.align() > PAGE;
    let (lowest, highest) = address_range(0);
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: if large_align { layout.align() } else { 0 },
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: the host chooses an address within `requirements`, which
    // outlives the call via `parameter`.
    unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null_mut(),
            layout.size().next_multiple_of(PAGE),
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
            &mut parameter,
            1,
        )
    }
}

/// The allocation and free routines the title's exe exports as
/// `__XMemAllocationHooks__` (the title does): `XMemAlloc` and
/// `XMemFree` call them, for the title's own calls and its middleware's;
/// the `…Default` exports do not.
pub(crate) fn hooks() -> [usize; 2] {
    static AT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let at = match AT.get() {
        Some(&at) => at,
        // Looked up once the title is mapped, which is before it runs.
        None => match crate::runtime::main_image() {
            Some(base) => *AT.get_or_init(|| {
                use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
                // SAFETY: a mapped image and a NUL-terminated name.
                let at = unsafe {
                    GetProcAddress(base as _, c"__XMemAllocationHooks__".as_ptr().cast())
                }
                .map_or(0, |f| f as usize);
                tracing::info!(found = at != 0, "xmem allocation hooks");
                at
            }),
            None => 0,
        },
    };
    if at == 0 {
        return [0; 2];
    }
    // SAFETY: the export is two routine pointers.
    unsafe { (at as *const [usize; 2]).read() }
}

/// The title's general allocator, for middleware too: its hook if it has
/// one, else [`XMemAllocDefault`].
pub extern "system" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    match hooks()[0] {
        0 => XMemAllocDefault(size, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let alloc: AllocRoutine = unsafe { std::mem::transmute(hook) };
            alloc(size, attributes)
        }
    }
}

/// See [`XMemAlloc`].
pub extern "system" fn XMemFree(address: *mut c_void, attributes: u64) {
    match hooks()[1] {
        0 => XMemFreeDefault(address, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let free: FreeRoutine = unsafe { std::mem::transmute(hook) };
            free(address, attributes)
        }
    }
}

pub(crate) fn virtual_blocks() -> MutexGuard<'static, std::collections::HashSet<usize>> {
    VIRTUAL_BLOCKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether [`XMemAllocDefault`] serves `attributes` from
/// [`XMemVirtualAlloc`]: graphics and physical memory types, and 32-bit
/// addresses; heap memory comes from the host heap.
pub(crate) fn virtual_block(attributes: u64) -> bool {
    attributes >> MEMORY_TYPE_SHIFT & 0xf != 0 || attributes & ALLOC_32BIT != 0
}

/// A block of graphics (or physical, or 32-bit) memory: committed through
/// [`XMemVirtualAlloc`], so the GPU side tracks it as title memory and
/// watches its writes, at the asked alignment (a reservation is aligned to
/// 64 KiB, or to 2 MiB for more; none above 512 KiB is named) and in
/// 2 MiB pages if asked.
// shortcut: the cache attributes of the memory types (write-combined,
// uncached, GPU read-only, non-coherent, executable) are not applied: the
// block is cacheable read-write host memory, as `XMemVirtualAlloc`'s is.
pub(crate) fn virtual_alloc(size: usize, attributes: u64) -> *mut c_void {
    const ALLOCATION_GRANULARITY: usize = 64 << 10;
    let align = 1usize << (attributes >> ALIGNMENT_SHIFT & 0x1f);
    if align > 2 * MIB {
        tracing::warn!(size, align, "XMemAllocDefault: an alignment past 2 MiB");
        return std::ptr::null_mut();
    }
    let mut flags = GRAPHICS;
    if attributes & ALLOC_32BIT != 0 {
        flags |= ADDRESS_32BIT;
    }
    if align > ALLOCATION_GRANULARITY {
        flags |= ALIGN_2M;
    }
    let mut kind = MEM_RESERVE | MEM_COMMIT;
    if attributes >> PAGE_SIZE_SHIFT & 3 == PAGE_SIZE_2MB {
        kind |= PAGES_2M;
    }
    let size = size.max(1);
    let at = XMemVirtualAlloc(std::ptr::null_mut(), size, kind, flags, PAGE_READWRITE);
    if !at.is_null() {
        virtual_blocks().insert(at as usize);
    }
    at
}

/// The system allocator behind [`XMemAlloc`].
pub extern "system" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    if virtual_block(attributes) {
        return virtual_alloc(size, attributes);
    }
    let Some(layout) = layout(size, attributes) else {
        return std::ptr::null_mut();
    };
    // shortcut: the host heap's addresses lie above 2^40, unlike the
    // console's; nothing seen builds ray-tracing structures in this memory
    // (the title uses its GPU heap). Sub-allocate from a
    // reservation below 2^40 if one does.
    let reservation = if layout.size() >= MIB && watch_large() {
        watched_reservation(layout)
    } else {
        std::ptr::null_mut()
    };
    let block = if reservation.is_null() {
        // SAFETY: the layout has a non-zero size.
        unsafe { alloc(layout) }
    } else {
        victory_gpu::title_memory_allocated(reservation as usize, layout.size());
        reservation.cast()
    };
    if block.is_null() {
        tracing::warn!(size, "XMemAllocDefault: the host heap is out of memory");
        return block.cast();
    }
    victory_gpu::procmem::heap_block(layout.size(), true);
    // SAFETY: the block holds the alignment (at least the header) and then
    // `size` bytes.
    unsafe {
        let user = block.add(layout.align());
        user.sub(HEADER)
            .cast::<AllocHeader>()
            .write(AllocHeader { layout, reservation });
        user.cast()
    }
}

/// Frees what [`XMemAllocDefault`] returned: a reservation it made is
/// released (whatever attributes come with it), anything else goes back to
/// the heap.
pub extern "system" fn XMemFreeDefault(address: *mut c_void, _attributes: u64) {
    if address.is_null() {
        return;
    }
    if virtual_blocks().remove(&(address as usize)) {
        // What the GPU side noted of it goes first, as for the title's own.
        title_virtual_free(address, 0, MEM_RELEASE);
        return;
    }
    // SAFETY: the address came from `XMemAllocDefault`'s heap path: a
    // header-prefixed block.
    unsafe {
        let user = address.cast::<u8>();
        let header = user.sub(HEADER).cast::<AllocHeader>().read();
        victory_gpu::procmem::heap_block(header.layout.size(), false);
        if header.reservation.is_null() {
            dealloc(user.sub(header.layout.align()), header.layout);
        } else {
            victory_gpu::title_memory_freed(header.reservation as usize, header.layout.size());
            VirtualFree(header.reservation, 0, MEM_RELEASE);
        }
    }
}

/// A retail console has no tools memory.
pub extern "system" fn XMemIsToolsMemAvailable() -> BOOL {
    0
}

/// Uses uniquely owned sparse files for physical-page sections under Wine.
/// The caller has already applied the repository path policy and created
/// `dir`. A repeated setup cannot change the backing of a running title.
pub fn use_page_files(dir: PathBuf) {
    let _ = PAGE_FILES.set(dir);
}

/// A new file no other process can open while it backs a section. The
/// delete-on-close flag handles normal lifetime; existing names are never
/// opened or removed, because they may belong to another Wine process.
pub(crate) fn page_file(dir: &Path) -> io::Result<File> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..64 {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("victory-pages-{}-{id}.tmp", std::process::id()));
        match File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(path)
        {
            Ok(file) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique physical-page backing file",
    ))
}

/// Trace backing-section lifetimes without logging individual page mappings.
pub(crate) fn trace_sections() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_XMEM_SECTIONS").is_some_and(|v| v == "1"));
    *ON
}


impl Section {
pub(super) fn new(size: usize, pages: usize, dir: Option<&Path>) -> io::Result<Self> {
    let backing = if let Some(dir) = dir {
        let file = page_file(dir)?;
        let mut returned = 0;
        // SAFETY: a new writable file; no input or output buffer.
        if unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        file.set_len(size as u64)?;
        Some(file)
    } else {
        None
    };
    // Wine already implements a committed pagefile section as a sparse
    // file. On Windows, reserve pagefile-backed sections until mapped.
    // A real file mapping takes neither SEC_COMMIT nor SEC_RESERVE.
    let flags = if backing.is_some() {
        0
    } else if on_wine() {
        SEC_COMMIT
    } else {
        SEC_RESERVE
    };
    // SAFETY: an unnamed section of our file, or the system pagefile as
    // before. The File remains owned by this Section on success.
    let handle = unsafe {
        CreateFileMappingW(
            backing
                .as_ref()
                .map_or(INVALID_HANDLE_VALUE, AsRawHandle::as_raw_handle),
            std::ptr::null(),
            PAGE_READWRITE | flags,
            (size as u64 >> 32) as u32,
            size as u32,
            std::ptr::null(),
        )
    };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(Self {
        handle,
        pages,
        backing,
        reserved: flags == SEC_RESERVE,
        window: OnceLock::new(),
        committed: (0..pages.div_ceil(64))
            .map(|_| std::sync::atomic::AtomicU64::new(0))
            .collect(),
    })
}

/// File-backed sections are deliberately not eligible for native GPU
/// heap imports: a successful host API call is not proof that this
/// backing preserves GPU-visible bytes under Wine.
pub(super) fn native_gpu_importable(&self) -> bool {
    self.backing.is_none()
}

pub(super) fn commit_view(&self, base: usize, len: usize) -> bool {
    !self.reserved || commit(base, len)
}

/// Where bytes of `n` pages from page `index` on can be written,
/// whether or not the pages are mapped anywhere, committed.
///
/// Every DirectStorage write mapped a view of its pages, committed it,
/// faulted each of its 4 KiB pages in and unmapped it again, all of it
/// under the process's one address-space lock, with 24 workers, the
/// title's own mapping calls (about 100,000 views of one page) and our
/// guards asking for the same lock. One view of the section, kept,
/// costs that once per page.
/// `VICTORY_SECTION_WINDOW=0`: a view for each write, as before.
pub(super) fn window(&self, index: usize, n: usize) -> Option<usize> {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_SECTION_WINDOW").is_none_or(|v| v != "0"));
    if !*ON || index + n > self.pages {
        return None;
    }
    let base = *self.window.get_or_init(|| {
        // SAFETY: the whole of a section we own.
        unsafe { MapViewOfFile(self.handle, FILE_MAP_WRITE, 0, 0, self.pages * PAGE) }.Value as usize
    });
    if base == 0 {
        return None;
    }
    let missing = |page: usize| self.committed[page / 64].load(Ordering::Acquire) >> (page % 64) & 1 == 0;
    let mut page = index;
    while page < index + n {
        if !missing(page) {
            page += 1;
            continue;
        }
        let run = (page..index + n).take_while(|&p| missing(p)).count();
        if run == 0 {
            continue; // another worker committed it meanwhile
        }
        if !self.commit_view(base + page * PAGE, run * PAGE) {
            return None;
        }
        for p in page..page + run {
            self.committed[p / 64].fetch_or(1 << (p % 64), Ordering::AcqRel);
        }
        page += run;
    }
    Some(base + index * PAGE)
}

/// Commits the pages from `index` on that a view at `base` shows, unless
/// all of them are ([`lean`]): committed for one view is for all.
pub(super) fn commit_shown(&self, index: usize, base: usize, len: usize) -> bool {
    use std::sync::atomic::Ordering;
    let pages = index..(index + len / PAGE).min(self.pages);
    let bit = |p: usize| (&self.committed[p / 64], 1 << (p % 64));
    let done = || {
        pages.clone().all(|p| {
            let (word, bit) = bit(p);
            word.load(Ordering::Acquire) & bit != 0
        })
    };
    if lean() && done() {
        return true;
    }
    if self.reserved && !counted(Call::Commit, || commit(base, len)) {
        return false;
    }
    for p in pages {
        let (word, bit) = bit(p);
        word.fetch_or(bit, Ordering::AcqRel);
    }
    true
}
}
