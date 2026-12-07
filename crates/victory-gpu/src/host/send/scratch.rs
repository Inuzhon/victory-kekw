use super::*;

/// One copy's sends: slice bounds in [`PlanBuffers::runs`] (offset in the
/// copy, in the memory, bytes), and its pairs (where in the memory, how many).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Copy {
    pub(crate) runs_start: usize,
    pub(crate) runs_len: usize,
    pub(crate) pairs: (u64, u32),
}

pub(crate) const MAX_SPARE_PLANS: usize = 4;
pub(crate) const MAX_SPARE_COPIES: usize = 4096;
pub(crate) const MAX_SPARE_RUNS: usize = 16_384;
pub(crate) const MAX_SCRATCH_CAP: usize = 16_384;
pub(crate) const MAX_BARRIER_SCRATCH_CAP: usize = 4096;

/// Recycled flattened plan buffers (`copies` + contiguous `runs`).
pub(crate) static SPARE_PLANS: Mutex<Vec<(Vec<Copy>, Vec<(usize, u64, usize)>)>> = Mutex::new(Vec::new());

/// Flattened per-submission send plan (`copies` indexing into one contiguous
/// `runs` buffer), recycled into [`SPARE_PLANS`] on drop.
#[derive(Default)]
pub(crate) struct PlanBuffers {
    pub(crate) copies: Vec<Copy>,
    pub(crate) runs: Vec<(usize, u64, usize)>,
}

impl PlanBuffers {
pub(crate) fn take() -> Self {
        let (mut copies, mut runs) = SPARE_PLANS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_default();
        copies.clear();
        runs.clear();
        Self { copies, runs }
    }

    #[inline]
pub(crate) fn copy_runs(&self, copy: &Copy) -> &[(usize, u64, usize)] {
        &self.runs[copy.runs_start..copy.runs_start + copy.runs_len]
    }
}

impl Drop for PlanBuffers {
fn drop(&mut self) {
        if self.copies.capacity() == 0 && self.runs.capacity() == 0 {
            return;
        }
        self.copies.clear();
        self.runs.clear();
        if self.copies.capacity() > MAX_SPARE_COPIES {
            self.copies = Vec::new();
        }
        if self.runs.capacity() > MAX_SPARE_RUNS {
            self.runs = Vec::new();
        }
        if self.copies.capacity() == 0 && self.runs.capacity() == 0 {
            return;
        }
        let mut spare = SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner());
        if spare.len() < MAX_SPARE_PLANS {
            spare.push((std::mem::take(&mut self.copies), std::mem::take(&mut self.runs)));
        }
    }
}

/// Reusable thread-local scratch buffers for [`take`].
#[derive(Default)]
pub(crate) struct TakeScratch {
    pub(crate) chunk_plans: Vec<(usize, usize, usize, u64)>,
    pub(crate) moves: Vec<(usize, usize, usize)>,
    pub(crate) copy_pieces: Vec<(usize, usize, usize)>,
    pub(crate) copy_tasks: Vec<(usize, usize)>,
}

impl TakeScratch {
pub(crate) fn reset(&mut self) {
        self.chunk_plans.clear();
        self.moves.clear();
        self.copy_pieces.clear();
        self.copy_tasks.clear();
        if self.chunk_plans.capacity() > MAX_SCRATCH_CAP {
            self.chunk_plans = Vec::new();
        }
        if self.moves.capacity() > MAX_SCRATCH_CAP {
            self.moves = Vec::new();
        }
        if self.copy_pieces.capacity() > MAX_SCRATCH_CAP {
            self.copy_pieces = Vec::new();
        }
        if self.copy_tasks.capacity() > MAX_SCRATCH_CAP {
            self.copy_tasks = Vec::new();
        }
    }
}

thread_local! {
    static TAKE_SCRATCH: std::cell::Cell<Option<TakeScratch>> = const { std::cell::Cell::new(None) };
}

pub(crate) struct TakeScratchGuard(pub(crate) TakeScratch);

impl TakeScratchGuard {
pub(crate) fn take() -> Self {
        let mut s = TAKE_SCRATCH.with(|c| c.take()).unwrap_or_default();
        s.chunk_plans.clear();
        s.moves.clear();
        s.copy_pieces.clear();
        s.copy_tasks.clear();
        Self(s)
    }
}

impl Drop for TakeScratchGuard {
fn drop(&mut self) {
        self.0.reset();
        TAKE_SCRATCH.with(|c| c.set(Some(std::mem::take(&mut self.0))));
    }
}

/// Reusable thread-local barrier scratch for [`Own::record`].
#[derive(Default)]
pub(crate) struct RecordScratch {
    pub(crate) first: Vec<D3D12_RESOURCE_BARRIER>,
    pub(crate) last: Vec<D3D12_RESOURCE_BARRIER>,
}

impl RecordScratch {
pub(crate) fn reset(&mut self) {
        self.first.clear();
        self.last.clear();
        if self.first.capacity() > MAX_BARRIER_SCRATCH_CAP {
            self.first = Vec::new();
        }
        if self.last.capacity() > MAX_BARRIER_SCRATCH_CAP {
            self.last = Vec::new();
        }
    }
}

thread_local! {
    static RECORD_SCRATCH: std::cell::Cell<Option<RecordScratch>> = const { std::cell::Cell::new(None) };
}

pub(crate) struct RecordScratchGuard(pub(crate) RecordScratch);

impl RecordScratchGuard {
pub(crate) fn take() -> Self {
        let mut s = RECORD_SCRATCH.with(|c| c.take()).unwrap_or_default();
        s.first.clear();
        s.last.clear();
        Self(s)
    }
}

impl Drop for RecordScratchGuard {
fn drop(&mut self) {
        self.0.reset();
        RECORD_SCRATCH.with(|c| c.set(Some(std::mem::take(&mut self.0))));
    }
}

/// Where a submission's bytes are taken to.
pub(crate) struct Own {
    pub(crate) memory: Memory,
    pub(crate) plan: PlanBuffers,
    pub(crate) used: u64,
    /// The long runs, still being copied on the kept threads
    /// ([`beside`]); [`Own::copied`] waits for them.
    pub(crate) copying: std::sync::Mutex<Option<crate::shadow::Beside>>,
}
