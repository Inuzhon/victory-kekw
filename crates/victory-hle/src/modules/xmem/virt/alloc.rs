use super::*;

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
