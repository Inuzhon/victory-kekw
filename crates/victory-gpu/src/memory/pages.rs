use super::*;

impl Memory {
pub(crate) fn new() -> Option<Memory> {
    let host = host()?;
    let bytes = u64::from(MEMORY_PAGES) * 8;
    // Zeroed, and watched for writes as the title's memory is.
    let entries = crate::upload::reserve(bytes as usize)?;
    let directory = crate::shadow::by_address(entries as u64, bytes)?;
    // Ours alone to write ([`fill`]): its writes are told, not asked for.
    crate::watch::own(entries, bytes as usize);
    crate::host::name(&directory.buffer, || "title memory by address: directory".into());
    let (faults, data) = host.shared_buffer(u64::from(MEMORY_FAULTS) * 4)?;
    crate::host::name(&faults, || "title memory by address: faults".into());
    // SAFETY: a fresh mapping of at least that many bytes.
    unsafe { std::ptr::write_bytes(data, 0, MEMORY_FAULTS as usize * 4) };
    // SAFETY: a live buffer.
    let gpu = unsafe { faults.GetGPUVirtualAddress() };
    tracing::info!("title memory by address: a shader reads or writes through raw addresses");
    Some(Memory {
        directory: (entries as *mut u32, directory),
        faults: (faults, data.cast::<u32>(), gpu),
        copies: Vec::new(),
        numbers: HashMap::new(),
        arenas: Vec::new(),
        pages: HashMap::new(),
        order: Vec::new(),
        sweep: 0,
        windows: 0,
        packed: HashMap::new(),
        packed_order: Vec::new(),
        packed_sweep: 0,
        free: Vec::new(),
        open: Default::default(),
        fault_held: Faults::default(),
        heaps: HashMap::new(),
        frame: u64::MAX,
        refused: Default::default(),
        stats: Stats::default(),
        #[cfg(feature = "diagnostics")]
        dump: Default::default(),
        #[cfg(feature = "diagnostics")]
        trace: Default::default(),
    })
}

/// The directory's entry of `page`.
pub(crate) fn entry(&self, page: u64) -> *mut u32 {
    debug_assert!(page < u64::from(MEMORY_PAGES));
    // SAFETY: inside the directory.
    unsafe { self.directory.0.add(page as usize * 2) }
}

/// The place in `copies` of the copy that holds `page`, if one does.
pub(crate) fn copy_of(&self, page: u64) -> Option<usize> {
    if page >= u64::from(MEMORY_PAGES) {
        return None;
    }
    // SAFETY: an entry of the directory.
    ((unsafe { self.entry(page).read() } & !MEMORY_READ_ONLY) as usize).checked_sub(1)
}

/// Whether `page` can be given a place: in the directory, not turned down
/// this frame, and the title's GPU memory. (A shader's pointer, or a
/// constant taken for an address, may be anything.)
pub(crate) fn possible(&mut self, page: u64) -> bool {
    // Not the last entry: addresses past the directory read it, and it
    // stays empty.
    if page < 0x1_0000 || page >= u64::from(MEMORY_PAGES) - 1 || self.refused.contains(&page) {
        return false;
    }
    let at = (page * PAGE) as usize;
    let ours = crate::texture::committed(at as *const u8, PAGE as usize)
        && crate::watch::writes(at, at + PAGE as usize, true).is_some();
    if !ours {
        self.refused.insert(page);
        self.stats.unknown += 1;
    }
    ours
}

/// Gives a copy a number, if one is left.
pub(crate) fn number(&mut self, shadow: Arc<Shadow>) -> Option<usize> {
    let key = Arc::as_ptr(&shadow) as usize;
    if let Some(&n) = self.numbers.get(&key) {
        return Some(n);
    }
    if self.copies.len() >= COPIES as usize {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(COPIES, "title memory by address: no number left for another copy; its pages read zeros"));
        return None;
    }
    // SAFETY: a live buffer.
    let flags = unsafe { shadow.buffer.GetDesc() }.Flags;
    if flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0 {
        return None;
    }
    self.copies.push(shadow);
    let n = self.copies.len() - 1;
    self.numbers.insert(key, n);
    Some(n)
}

/// Gives `page` a place, if it has none and the memory is the title's;
/// whether it has one then.
pub(crate) fn map(&mut self, page: u64) -> bool {
    if self.copy_of(page).is_some() {
        return true;
    }
    if !self.possible(page) {
        return false;
    }
    let start = page * PAGE;
    if crate::shadow::in_buffer(start, PAGE).is_some() {
        let Some(shadow) = crate::shadow::find(start, PAGE) else {
            return false;
        };
        let fresh = !self.numbers.contains_key(&(Arc::as_ptr(&shadow) as usize));
        let Some(n) = self.number(shadow.clone()) else {
            return false;
        };
        // Every page the copy holds whole, not only the one asked for.
        // shortcut: a page of a title buffer inside this one that has a
        // copy of its own is given this copy too.
        if fresh {
            let (first, len) = shadow.span();
            let mut at = first.next_multiple_of(PAGE);
            while at + PAGE <= first + len && at / PAGE < u64::from(MEMORY_PAGES) - 1 {
                let entry = self.entry(at / PAGE);
                // SAFETY: an entry of the directory.
                if unsafe { entry.read() } == 0 {
                    close(entry, n, at - first);
                }
                at += PAGE;
            }
        }
        // SAFETY: as above.
        if unsafe { self.entry(page).read() } == 0 {
            close(self.entry(page), n, start - shadow.span().0);
        }
        return true;
    }
    // Small title buffers in it: what the builder stores in them comes
    // back, so title memory itself.
    if self.windows < WINDOWS && crate::shadow::small_buffer_in(start, PAGE, BACK) {
        if let Some(shadow) = crate::shadow::by_address(start, PAGE)
            && let Some(n) = self.number(shadow)
        {
            self.windows += 1;
            fill(self.entry(page), n, 0);
            return true;
        }
        return false;
    }
    if self.pages.len() >= MOST {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(MOST, "title memory by address: no more pages are taken; others read zeros"));
        return false;
    }
    if let Some((copy, at)) = self.free.pop() {
        self.hold(page, at, copy);
        return true;
    }
    if !self.another() {
        return false;
    }
    let Some((copy, at)) = self.free.pop() else {
        return false;
    };
    self.hold(page, at, copy);
    true
}

/// Another arena's pages.
///
/// After one that could not be made, no other is tried before
/// the next frame. `ready` asks for one at every dispatch of the builder
/// while the spares are low (thousands a frame); once the reservation
/// failed every ask searched the address range again under this lock,
/// and frames took 30 s until the title's watchdog ended the run (RTX
/// 4090, 11-27: 19 arenas for minutes, the recording threads 70 % in
/// the kernel under `upload::reserve`). A reservation whose copy could
/// not be made is given back, not left behind.
pub(crate) fn another(&mut self) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static FAILED: AtomicU64 = AtomicU64::new(u64::MAX);
    static WHY: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    let frame = crate::frame::current();
    if FAILED.load(Relaxed) == frame {
        return false;
    }
    let _timed = timing::Timed::new(&timing::ANOTHER);
    let arenas = self.arenas.len();
    let failed = |why: usize| {
        FAILED.store(frame, Relaxed);
        let n = WHY[why].fetch_add(1, Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::warn!(
                arenas,
                times = n,
                "title memory by address: no other arena ({}); none tried again this frame",
                ["the address range has no room for one", "its copy could not be made"][why]
            );
        }
    };
    let Some(at) = crate::upload::reserve(ARENA as usize) else {
        failed(0);
        return false;
    };
    // Written here alone ([`Memory::bring`], [`Memory::take`]), and every
    // write told: the kernel is not asked about 64 MiB for each list
    // that brings the arenas up to date.
    crate::watch::own(at, ARENA as usize);
    let Some(n) = crate::shadow::by_address(at as u64, ARENA).and_then(|s| self.number(s)) else {
        failed(1);
        crate::watch::disown(at);
        // SAFETY: the reservation just made, which nothing else knows of.
        unsafe {
            windows_sys::Win32::System::Memory::VirtualFree(at as *mut _, 0, windows_sys::Win32::System::Memory::MEM_RELEASE)
        };
        return false;
    };
    self.arenas.push((n, at));
    // The lowest first.
    self.free.extend((0..(ARENA / PAGE) as usize).rev().map(|i| (n, at + i * PAGE as usize)));
    true
}
}
