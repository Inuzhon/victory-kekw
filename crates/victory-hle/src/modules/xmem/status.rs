use super::*;

/// The title's memory limit (its budget less what it handed the system)
/// and our process's commit as what it uses.
pub(crate) fn title_memory() -> (usize, usize) {
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    let (gpu_optimal, standard) = victory_gpu::console::current().title_memory();
    let limit = gpu_optimal + standard - TRANSFERRED.load(Ordering::Relaxed);
    (limit, counters.PagefileUsage)
}

/// `GlobalMemoryStatusEx`, with the physical memory the title's: its limit
/// as the total and what [`XMemGetWorkingSetStatistics`] says it uses taken
/// from it, so both answers agree (the host's would be the PC's RAM). The
/// page file and virtual figures stay the host's, the page file's total at
/// least the physical one (its available part is never raised: it is the
/// commit the PC has left). The host checks `dwLength` and fails as it does.
/// What the console answers here is not known; this is
/// what the console's own memory figures imply. "Used" is all our process
/// has committed (see [`XMemGetWorkingSetStatistics`]), so in a long run
/// nothing may read as available.
pub extern "system" fn GlobalMemoryStatusEx(status: *mut MEMORYSTATUSEX) -> BOOL {
    // SAFETY: the title's structure, passed on as it gave it.
    if unsafe { windows_sys::Win32::System::SystemInformation::GlobalMemoryStatusEx(status) } == 0 {
        return 0;
    }
    let (limit, used) = title_memory();
    // SAFETY: the host filled it, so it is there and of its size.
    let status = unsafe { &mut *status };
    title_memory_status(status, limit as u64, used as u64);
    static LOGGED: std::sync::Once = std::sync::Once::new();
    LOGGED.call_once(|| {
        tracing::info!(
            total_mb = status.ullTotalPhys >> 20,
            available_mb = status.ullAvailPhys >> 20,
            load = status.dwMemoryLoad,
            "the title asks the system's memory status"
        );
    });
    1
}

pub(crate) fn title_memory_status(status: &mut MEMORYSTATUSEX, limit: u64, used: u64) {
    let available = limit.saturating_sub(used);
    status.ullTotalPhys = limit;
    status.ullAvailPhys = available;
    status.dwMemoryLoad = (limit.min(used) * 100).checked_div(limit).unwrap_or(100) as u32;
    status.ullTotalPageFile = status.ullTotalPageFile.max(limit);
    // The available page file stays the host's: raising it to the title's
    // available memory would promise commit the PC does not have.
}

/// The title's budget and our process's commit as what it uses. No tools
/// memory: a retail console.
// shortcut: all fields are filled whatever the flags ask for, and use is
// not split by bandwidth class (GPU-optimal use reads 0); track
// allocations per class if a title budgets from that field.
pub extern "system" fn XMemGetWorkingSetStatistics(_which: u32, out: *mut WorkingSet) -> BOOL {
    if out.is_null() {
        return 0;
    }
    let (title_limit, title_used) = title_memory();
    let stats = WorkingSet {
        title_limit,
        title_used,
        gpu_optimal_limit: victory_gpu::console::current().title_memory().0,
        ..Default::default()
    };
    // What the title is told, logged at the first asking and at every
    // 1,024th: "used" is all the process has committed, the layer's own
    // memory and the card's included (27 GB in run 60's gameplay against a
    // limit of 13.5 GB). A title that budgets its streaming from these two
    // figures believes it is far over its limit.
    // shortcut: the figure is not yet the title's own memory alone (its
    // heaps and the pages it mapped); count those if this line shows the
    // title asking.
    static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let asked = ASKED.fetch_add(1, Ordering::Relaxed);
    if asked.is_multiple_of(1024) {
        tracing::info!(
            asked = asked + 1,
            which = _which,
            limit_mb = stats.title_limit >> 20,
            used_mb = stats.title_used >> 20,
            "the title asks how much memory it uses"
        );
    }
    static PEAK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let peak = PEAK
        .fetch_max(title_used, Ordering::Relaxed)
        .max(title_used);
    // SAFETY: checked non-null; the title passes room for the structure.
    unsafe { out.write(stats) };
    if has_working_set_tail(super::super::xgameruntime::runtime_build()) {
        // SAFETY: a title of such a build passes the longer structure.
        unsafe {
            out.add(1)
                .cast::<WorkingSetTail>()
                .write_unaligned(WorkingSetTail::with_peak(peak))
        };
    }
    1
}

pub(crate) fn has_working_set_tail(build: u64) -> bool {
    build >= WORKING_SET_TAIL_BUILD
}

/// Hands title memory (standard, in 2 MiB pages) to the system. The other
/// transfers involve tools memory, which a retail console has none of.
pub extern "system" fn XMemTransferMemory(kind: u32, size: usize) -> BOOL {
    const TITLE_TO_SYSTEM: u32 = 0;
    tracing::info!(kind, size, "XMemTransferMemory");
    if size == 0 {
        return 1;
    }
    let Some(size) = size.checked_next_multiple_of(2 * MIB) else {
        return 0;
    };
    let standard = victory_gpu::console::current().title_memory().1;
    let moved = kind == TITLE_TO_SYSTEM
        && TRANSFERRED
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                t.checked_add(size).filter(|&t| t <= standard)
            })
            .is_ok();
    moved.into()
}

/// The title's own `VirtualFree`. What the GPU side noted of the memory goes
/// first: the address may be other memory's the moment it is free.
pub(crate) extern "system" fn title_virtual_free(address: *mut c_void, size: usize, kind: u32) -> BOOL {
    const MEM_COALESCE_PLACEHOLDERS: u32 = 1;
    // A lazy view there is a view to the title (whose calls on it then fail
    // as they did), not the placeholder the host has.
    materialize_for(address as usize, size, Touch::TitleCall);
    // Splitting and joining placeholders changes nothing they show.
    if kind & (MEM_PRESERVE_PLACEHOLDER | MEM_COALESCE_PLACEHOLDERS) == 0 {
        victory_gpu::title_memory_freed(address as usize, size);
    }
    // SAFETY: the title's own arguments.
    let ok = unsafe { VirtualFree(address, size, kind) };
    if ok != 0 && kind == MEM_RELEASE {
        victory_gpu::title_graphics_release(address as usize, size);
    }
    if ok != 0
        && kind & MEM_COALESCE_PLACEHOLDERS != 0
        && let Some((page_at, page_size)) = page_aligned_range(address as usize, size)
    {
        victory_gpu::title_memory_gpu_writable(page_at, page_size);
    }
    ok
}

/// The title's own `VirtualQuery`, while views are kept in the books alone
/// ([`soft_views`]): such a view at the address is a view to the title, not
/// the placeholder the host has.
pub(crate) extern "system" fn title_virtual_query(address: *const c_void, out: *mut MEMORY_BASIC_INFORMATION, size: usize) -> usize {
    use windows_sys::Win32::System::Memory::VirtualQuery;
    materialize_for(address as usize, 1, Touch::TitleCall);
    // SAFETY: the title's own arguments.
    unsafe { VirtualQuery(address, out, size) }
}

/// The title's own `VirtualProtect`, as [`title_virtual_query`]. A heap opened on the pages
/// would make the call fail (the pages are pinned while it stands), so what is in place there is
/// let go first, through the same path a mapping change uses.
pub(crate) extern "system" fn title_virtual_protect(address: *const c_void, size: usize, protect: u32, old: *mut u32) -> BOOL {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualProtect, VirtualQuery};
    victory_gpu::title_memory_freeing(address as usize, size.max(1));
    materialize_for(address as usize, size, Touch::TitleCall);
    // The console's GPU bits are no host CPU protection: forward the CPU part
    // only (Windows refuses a value with them, and then the GPU change was
    // never noted). A change with GPU bits alone leaves the CPU's as it is.
    let cpu = protect & HOST_PROTECTION;
    let ok = if cpu != 0 {
        // SAFETY: the title's own arguments, without the console's bits.
        unsafe { VirtualProtect(address, size, cpu, old) }
    } else {
        if !old.is_null() {
            // SAFETY: plain data the query fills in.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: our own process and a sized structure.
            if unsafe { VirtualQuery(address, &mut info, size_of_val(&info)) } != 0 {
                // SAFETY: checked non-null; the protection it had stays.
                unsafe { *old = info.Protect };
            }
        }
        1
    };
    // The GPU part stands whether or not the CPU's changed: the console reads
    // the bits as the memory's GPU protection.
    note_gpu_protection(address as usize, size, protect);
    ok
}

/// `XMemGetAllocationHysteresis(type, large)`: what the title set (0 until
/// it does). `XMemAllocDefault` serves each allocation as it comes, so
/// nothing else changes with it.
pub extern "system" fn XMemGetAllocationHysteresis(kind: u32, large: BOOL) -> usize {
    let hysteresis = HYSTERESIS.lock().unwrap_or_else(|e| e.into_inner());
    hysteresis.get(&(kind, large != 0)).copied().unwrap_or(0)
}

pub extern "system" fn XMemSetAllocationHysteresis(kind: u32, large: BOOL, size: usize) -> BOOL {
    let mut hysteresis = HYSTERESIS.lock().unwrap_or_else(|e| e.into_inner());
    hysteresis.insert((kind, large != 0), size);
    1
}

/// `XMemPreallocateFreeSpace(type, large)`: there is no pool to fill ahead;
/// the host's memory is taken as allocations come.
pub extern "system" fn XMemPreallocateFreeSpace(_kind: u32, _large: BOOL) -> BOOL {
    1
}

/// `XMemCreateWin32Heap(flags, base)`: a host heap with the flags the host
/// knows (no serialization, exceptions, executable); the XMem memory type
/// in the others and the base address are not used.
pub extern "system" fn XMemCreateWin32Heap(flags: u64, _base: *mut c_void) -> HANDLE {
    use windows_sys::Win32::System::Memory::{
        HEAP_CREATE_ENABLE_EXECUTE, HEAP_GENERATE_EXCEPTIONS, HEAP_NO_SERIALIZE, HeapCreate,
    };
    let known = HEAP_NO_SERIALIZE | HEAP_GENERATE_EXCEPTIONS | HEAP_CREATE_ENABLE_EXECUTE;
    // SAFETY: a growable heap with flags the host accepts.
    unsafe { HeapCreate(flags as u32 & known, 0, 0) }
}

/// `XMemGetTitleHeap()`: the process heap.
pub extern "system" fn XMemGetTitleHeap() -> *mut c_void {
    // SAFETY: a plain query.
    unsafe { windows_sys::Win32::System::Memory::GetProcessHeap() }
}

/// `XMemSetWin32HeapName(heap, name, size)`: kept for `XMemGetWin32HeapName`.
pub extern "system" fn XMemSetWin32HeapName(heap: HANDLE, name: *const u8, size: usize) -> BOOL {
    if heap.is_null() || name.is_null() {
        return 0;
    }
    // SAFETY: the title passes `size` bytes of name, NUL-terminated or not.
    let bytes = unsafe { std::slice::from_raw_parts(name, size) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let name = String::from_utf8_lossy(&bytes[..end]).into_owned();
    HEAP_NAMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(heap as usize, name);
    1
}

/// `XMemGetWin32HeapName(heap, buffer, size, length)`: the name set, NUL
/// included in `length`; fails for a heap without one or a buffer too small
/// (`length` still says how much it takes).
pub extern "system" fn XMemGetWin32HeapName(
    heap: HANDLE,
    buffer: *mut u8,
    size: usize,
    length: *mut usize,
) -> BOOL {
    let names = HEAP_NAMES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(name) = names.get(&(heap as usize)) else {
        return 0;
    };
    let needed = name.len() + 1;
    if !length.is_null() {
        // SAFETY: checked non-null.
        unsafe { length.write(needed) };
    }
    if buffer.is_null() || size < needed {
        return 0;
    }
    // SAFETY: the buffer holds `size` bytes, checked above.
    unsafe {
        buffer.copy_from_nonoverlapping(name.as_ptr(), name.len());
        buffer.add(name.len()).write(0);
    }
    1
}

/// `XMemSetOption(option)`: XMem's own debugging and tagging options, for
/// its allocators, which ours stand in for.
/// shortcut: logged, not acted on.
pub extern "system" fn XMemSetOption(option: MemOption) {
    tracing::info!(
        option = option.option,
        value = option.value,
        "XMemSetOption: logged only"
    );
}
