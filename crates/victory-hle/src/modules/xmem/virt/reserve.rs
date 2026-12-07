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
