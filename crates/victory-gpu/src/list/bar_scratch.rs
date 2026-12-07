use windows::Win32::Graphics::Direct3D12::*;

use super::{Barrier, This};

#[derive(Default)]
pub(super) struct BarScratch {
    pub(super) globals: Vec<D3D12_GLOBAL_BARRIER>,
    pub(super) buffers: Vec<D3D12_BUFFER_BARRIER>,
    pub(super) kept: Vec<ID3D12Resource>,
    pub(super) seen: Vec<(This, u32, u32)>,
    pub(super) uavs: Vec<Barrier>,
    pub(super) groups: Vec<D3D12_BARRIER_GROUP>,
}

impl Drop for BarScratch {
    fn drop(&mut self) {
        self.clear();
    }
}

impl BarScratch {
    /// Empties every vector, dropping what `pResource` holds, and keeps the
    /// capacity.
    pub(super) fn clear(&mut self) {
        for b in &mut self.buffers {
            // SAFETY: each entry was made with `ManuallyDrop::new(Some(clone))` once.
            unsafe { std::mem::ManuallyDrop::drop(&mut b.pResource) };
        }
        self.buffers.clear();
        self.globals.clear();
        self.kept.clear();
        self.seen.clear();
        self.uavs.clear();
        self.groups.clear();
    }
}

thread_local! {
    static SCRATCH: std::cell::RefCell<BarScratch> = std::cell::RefCell::new(BarScratch::default());
}

/// The scratch of this thread, empty: it is taken out of the thread-local
/// and put back, emptied, when it goes, so a panic in the caller holds
/// nothing.
pub(super) struct Guard {
    scratch: BarScratch,
}

impl std::ops::Deref for Guard {
    type Target = BarScratch;
    fn deref(&self) -> &BarScratch {
        &self.scratch
    }
}

impl std::ops::DerefMut for Guard {
    fn deref_mut(&mut self) -> &mut BarScratch {
        &mut self.scratch
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.scratch.clear();
        let scratch = std::mem::take(&mut self.scratch);
        let _ = SCRATCH.try_with(|cell| {
            if let Ok(mut cell) = cell.try_borrow_mut() {
                *cell = scratch;
            }
        });
    }
}

/// The thread's scratch, empty.
pub(super) fn take() -> Guard {
    Guard { scratch: SCRATCH.with(|cell| cell.replace(BarScratch::default())) }
}
