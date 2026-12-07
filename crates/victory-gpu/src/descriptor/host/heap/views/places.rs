use super::*;

impl HostHeap {
/// Where a descriptor for slot `index` is made, then [`HostHeap::put`]:
/// a slot of this thread's in a heap the card does not see
/// ([`staged`]), or the slot itself.
pub(crate) fn at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    staged(self.sampler, 0).unwrap_or_else(|| self.cpu(index))
}

/// The descriptor this thread made last ([`HostHeap::at`]) goes to slot
/// `index`.
pub(crate) fn put(&self, index: u32) {
    let _ = self.visible_mip_keeps.take(index, None);
    self.copy_to(index, 0);
}

/// The raw twin this thread made last goes to that of slot `index`.
pub(crate) fn put_twin(&self, index: u32) {
    if self.twin(index).is_some() {
        self.copy_to(self.raw + index, 1);
    }
}

pub(crate) fn copy_to(&self, to: u32, which: u32) {
    #[cfg(feature = "diagnostics")]
    if let Some(written) = self.written.get(to as usize) {
        written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(from) = staged(self.sampler, which) {
        let (Some(host), Some(at)) = (host(), self.cpu_for_write(to)) else { return };
        let kind = if self.sampler {
            D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
        } else {
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        };
        // SAFETY: a slot of our heap, and one of this thread's heap slots.
        unsafe { host.device.CopyDescriptorsSimple(1, at, from, kind) };
    }
    self.publish_view_place(to);
}

pub(crate) fn cpu(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    self.cpu_for_write(index)
        .unwrap_or_else(|| self.cpu_at(self.places.as_ref().expect("only remapped heaps exhaust places").sink()))
}

pub(crate) fn cpu_for_write(&self, index: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    let at = if let Some(places) = &self.places {
        if let Some(at) = places.claim(index) {
            at
        } else {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| tracing::warn!(index, "no free place for a title descriptor; it reads null"));
            return None;
        }
    } else {
        index
    };
    // New memory the descriptor could show must be resident first.
    crate::host::settle();
    Some(self.cpu_at(at))
}

pub(crate) fn cpu_at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: self.cpu + index as usize * self.step as usize,
    }
}

pub(crate) fn has_view_place(&self, index: u32) -> bool {
    self.places.as_ref().is_none_or(|places| places.get(index).is_some())
}

pub(crate) fn view_place(&self, index: u32) -> u32 {
    self.places.as_ref().map_or(index, |places| places.get(index).unwrap_or_else(|| places.null()))
}

pub(crate) fn publish_view_place(&self, index: u32) {
    if self.places.is_some() {
        self.write_view_place(index, self.view_place(index));
    }
}

pub(crate) fn release_view_place(&self, index: u32) {
    if let Some(places) = &self.places {
        places.release(index, || self.write_view_place(index, places.null()));
    }
}

pub(crate) fn write_view_place(&self, index: u32, at: u32) {
    if index >= victory_shader::emit::SLOT_STRIDES_COUNT {
        return;
    }
    if let Some((_, _, data)) = &self.strides {
        // SAFETY: the placement table starts right after the strides
        // in this heap's upload buffer. Each entry is one aligned word.
        unsafe {
            let table = (*data as *mut u8).add(VIEW_PLACES_OFFSET as usize).cast::<std::sync::atomic::AtomicU32>();
            (*table.add(index as usize)).store(at, Ordering::Release);
        }
    }
}

/// The records last seen of the title's heap, `step` bytes each, held for
/// threads that compare what they read of its changed pages beside one
/// another ([`Copied::changes`]; `super::super::sync_heaps`: the title copies
/// records into its heap as bytes).
///
/// The page says only that something on it was written, and `mirror`
/// by itself would take every buffer or placed-texture record on it for
/// newly written each time (it leaves such a slot unmade until a draw
/// or a pass uses it): the texture queue's entry for the slot would
/// start again, and the buffer pass would look at 2,048 slots for one
/// that changed.
pub(crate) fn copied_begin(&self, step: usize) -> Copied<'_> {
    let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
    if copied.is_empty() {
        // Nothing there: a slot never looked at that holds nothing is
        // as it was.
        copied.resize(self.count as usize * step, 0);
    }
    let (at, len) = (copied.as_mut_ptr(), copied.len());
    Copied { at, len, step, _held: copied }
}

/// Whether new records of draws' tables are left to the draws
/// (`VICTORY_HEAP_SYNC=all`: every new record is mirrored at once, as
/// it first was).
///
/// The title builds each draw's tables in its heap by copying records
/// there as bytes: 60,000 to 210,000 a frame in its world (session
/// play-1125-0127), 0.9 microseconds each on the submitting thread and
/// 1.4 more in the buffer pass they were all handed to, 120 to 600 ms
/// of every frame, and the draws make what they read of them anyway.
pub(crate) fn copied_waits(&self) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_SYNC").is_none_or(|v| v != "all"))
}

/// Whether a draw read title slot `index` through a table within the
/// last few frames before `frame` ([`HostHeap::tabled`]): what it holds
/// is such a draw's to make.
pub(crate) fn copied_tabled(&self, index: u32, frame: u64) -> bool {
    if !self.copied_waits() {
        return false;
    }
    let stamp = self.tabled_stamp(index) & !TABLED_READ;
    let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
    stamp != 0 && now.wrapping_sub(stamp) & !TABLED_READ <= COPIED_FRAMES
}

/// New records the title copied into slots `slots` in `frame` wait for
/// the draw that may read them through a table.
pub(crate) fn copied_wait(&self, frame: u64, slots: Vec<u32>) {
    self.waiting.lock().unwrap_or_else(|e| e.into_inner()).push_back((frame, slots));
}

/// The slots that have waited long enough at `frame`
/// ([`HostHeap::copied_wait`]), each once.
pub(crate) fn copied_before(&self, frame: u64) -> Vec<u32> {
    let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    while waiting.front().is_some_and(|(written, _)| written + COPIED_GRACE <= frame) {
        out.extend(waiting.pop_front().into_iter().flat_map(|(_, slots)| slots));
    }
    drop(waiting);
    out.sort_unstable();
    out.dedup();
    out
}
}
