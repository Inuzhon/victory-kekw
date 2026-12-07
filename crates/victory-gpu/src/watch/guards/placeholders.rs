use super::*;

/// Whether `block` lies in a placeholder: a reservation in which pages come
/// to be only by mapping a view (or an allocation) in its place, which an
/// ordinary commit cannot do.
pub(crate) fn placeholder(block: usize) -> bool {
    /// `MEMORY_REGION_INFORMATION` (ntddk).
    #[repr(C)]
    #[derive(Default)]
    struct Region {
        allocation_base: usize,
        allocation_protect: u32,
        region_type: u32,
        region_size: usize,
        commit_size: usize,
        partition_id: usize,
        node_preference: usize,
    }
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn NtQueryVirtualMemory(
            process: *mut std::ffi::c_void,
            at: *const std::ffi::c_void,
            class: u32,
            out: *mut std::ffi::c_void,
            len: usize,
            returned: *mut usize,
        ) -> i32;
    }
    // (Class 3 answers with the kind of memory in that word, not the flags.)
    const MEMORY_REGION_INFORMATION_EX: u32 = 7;
    const PLACEHOLDER_RESERVATION: u32 = 1 << 8;
    // `STATUS_INVALID_INFO_CLASS`: a host that does not know the class
    // (Wine and Proton). There the runtime's own placeholders tell
    // ([`title_placeholder_reserved`]); else no hole was ever known and each
    // asking put a question to the host for each of them (16,000 a frame
    // under the guards' lock on Proton, 50 ms a frame of all threads' time
    // waiting for it).
    const STATUS_INVALID_INFO_CLASS: i32 = 0xC000_0003_u32 as i32;
    static UNKNOWN_CLASS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if reserved_placeholder(block) {
        return true;
    }
    if UNKNOWN_CLASS.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    let mut region = Region::default();
    // SAFETY: the answer's room and its size.
    let status = unsafe {
        NtQueryVirtualMemory(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            (block * BLOCK) as *const _,
            MEMORY_REGION_INFORMATION_EX,
            (&raw mut region).cast(),
            size_of::<Region>(),
            std::ptr::null_mut(),
        )
    };
    if status == STATUS_INVALID_INFO_CLASS {
        if !UNKNOWN_CLASS.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                "the host does not tell placeholders (MemoryRegionInformationEx): the runtime's own reservations are taken instead"
            );
        }
        return reserved_placeholder(block);
    }
    status >= 0 && region.region_type & PLACEHOLDER_RESERVATION != 0
}

/// The runtime reserved `[at, at + len)` for the title as a placeholder,
/// into which pages come only by mapping a view (or an allocation) in its
/// place. Splitting it later keeps every part a placeholder.
pub fn title_placeholder_reserved(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    PLACEHOLDERS.lock().unwrap_or_else(|e| e.into_inner()).insert(at, at.saturating_add(len));
}

/// Whether `block` lies in a placeholder the runtime reserved.
pub(crate) fn reserved_placeholder(block: usize) -> bool {
    let at = block * BLOCK;
    let held = PLACEHOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    held.range(..=at).next_back().is_some_and(|(_, &end)| at + BLOCK <= end)
}

/// Whether `[first, last)` overlaps any placeholder the runtime reserved.
pub(crate) fn reserved_placeholder_any(first: usize, last: usize) -> bool {
    if first >= last {
        return false;
    }
    let start = first * BLOCK;
    let end = last * BLOCK;
    let held = PLACEHOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    if held.range(..=start).next_back().is_some_and(|(_, &r_end)| r_end > start) {
        return true;
    }
    held.range(start..end).next().is_some()
}

/// Whether `[first, last)` (in 64 KiB pages) is known not to be Windows
/// write-watched memory (already guarded, mapped view memory, or reserved
/// placeholder), so `GetWriteWatch` would always refuse it.
pub(crate) fn not_write_watched(first: usize, last: usize) -> bool {
    if !light() || first >= last {
        return false;
    }
    let start = first * PAGE;
    let len = (last - first) * PAGE;
    PROTECTED.any(first, last)
        || crate::inplace::cover(start, len) != crate::inplace::Cover::None
        || reserved_placeholder_any(first, last)
}

/// The reservations of [`PLACEHOLDERS`] that `[at, at + len)` frees (with no
/// length: the one beginning at `at`) are none any more.
pub(crate) fn placeholders_freed(at: usize, len: usize) {
    let mut held = PLACEHOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    if held.is_empty() {
        return;
    }
    if len == 0 {
        held.remove(&at);
        return;
    }
    let end = at.saturating_add(len);
    let gone: Vec<usize> = held.range(..end).filter(|&(_, &e)| e > at).map(|(&s, _)| s).collect();
    for start in gone {
        held.remove(&start);
    }
}

/// The runtime gave the title memory at `[at, at + len)`, allocated or
/// committed: what was known of holes there is asked again.
pub fn title_memory_allocated(at: usize, len: usize) {
    refusals_given(at, len);
    if len == 0 || !known_holes() {
        return;
    }
    let mut g = guards();
    let blocks: Vec<usize> = g.held.range(at / BLOCK..at.saturating_add(len).div_ceil(BLOCK)).collect();
    for block in blocks {
        g.held.remove(block);
        PUBLISHED.clear(block);
    }
}
