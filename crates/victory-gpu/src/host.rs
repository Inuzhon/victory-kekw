//! The host GPU: one D3D12 device and direct queue (decision 0007), and a
//! window to present on.
//!
//! shortcut: every submission is waited for, so CPU and GPU never overlap
//! (unless `VICTORY_LATE_WAIT=1`, see [`late`]);
//! overlap them with per-submission fences once more than clears run.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};

pub(crate) struct Host {
    pub(crate) device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// The last value signalled on `fence`, behind the submission lock.
    submitted: Mutex<u64>,
    event: HANDLE,
    // Kept alive so `rtv_start` remains valid.
    #[allow(dead_code)]
    rtvs: ID3D12DescriptorHeap,
    rtv_start: usize,
    rtv_size: u32,
    /// A ring of depth views, used as `rtvs`.
    #[allow(dead_code)]
    dsvs: ID3D12DescriptorHeap,
    dsv_start: usize,
    dsv_size: u32,
    next_dsv: AtomicU32,
    /// With `VICTORY_D3D12_DEBUG` set (diagnostics builds): the debug
    /// layer's messages.
    messages: Option<ID3D12InfoQueue>,
    next_rtv: AtomicU32,
    presenter: Mutex<Presentation>,
    /// The adapter the device is on, for its memory budget
    /// ([`Host::video_memory`]); `None` if the system does not name it.
    adapter: Option<IDXGIAdapter3>,
    /// 1-descriptor shader-visible fallback heaps bound when a command list
    /// omits a view or sampler heap while using directly-indexed root signatures.
    fallback_view: OnceLock<Option<ID3D12DescriptorHeap>>,
    fallback_sampler: OnceLock<Option<ID3D12DescriptorHeap>>,
    /// With [`relay_copy`]: the card's copy queue and the list for it, made
    /// once ([`Host::relay_copying`]); `None` inside if they could not be.
    relay_copying: OnceLock<Option<(Prelude, ID3D12CommandQueue)>>,
}

// SAFETY: D3D12 devices, queues, fences and descriptor heaps are
// free-threaded; the event handle is only waited on under `submitted`.
unsafe impl Send for Host {}
// SAFETY: as above.
unsafe impl Sync for Host {}

// SAFETY: what is retired is D3D12 objects (free-threaded) and the
// reference-counted wrappers holding them, dropped once.
unsafe impl Send for Retired {}

impl<S> MappedBarrier<S> {

}

// SAFETY: D3D12 objects are free-threaded, the event is waited on by one
// thread at a time (the lock).
unsafe impl Send for Aside {}

#[cfg(test)]
mod bury_tests;

// SAFETY: a fence (free-threaded) behind a lock.
unsafe impl Send for CardClock {}
// SAFETY: as above.
unsafe impl Sync for CardClock {}

impl Host {
}

#[cfg(test)]
mod tests;

/// A host command list and its allocator, always used together.
pub(crate) struct HostList {
    /// Its command allocator and when it was made ([`now_ms`]): with
    /// [`allocator_trim`] a reset now and then takes a new one, and the old
    /// one, which keeps the most memory its list ever recorded into it, goes.
    allocator: Mutex<(ID3D12CommandAllocator, u64)>,
    pub(crate) list: ID3D12GraphicsCommandList,
    /// The same list as `ID3D12GraphicsCommandList7`, asked once when it was
    /// made: the narrow barriers and the placed copies use it on every
    /// submission, and each `.cast::<>()` there is a `QueryInterface`.
    list7: Option<ID3D12GraphicsCommandList7>,
    /// Work for submission time, in recorded order.
    deferred: Mutex<Deferred>,
    pub(crate) queries: Mutex<crate::query::Recording>,
    query_readback: OnceLock<Option<(ID3D12Resource, usize)>>,
    /// Upload memory for data the list's draws make (expanded vertices),
    /// reused after a reset.
    scratch: Mutex<Scratch>,
    /// Shared memory for root constant buffers (`fill_scratch`) that the card
    /// may fill too ([`card_steps`]), reused after a reset.
    shared_scratch: Mutex<Scratch>,
    /// Host texture states the list assumes, by host copy: at its start and
    /// at its end. Lists are recorded on many threads and run in submission
    /// order, so the transitions from a texture's real state are made at
    /// submission, in `prelude`. Holding the copies keeps every texture the
    /// list names alive until it is reset, even if the title releases the
    /// resource first.
    states: Mutex<States>,
    /// What the list does with depth textures that have a colour twin, by
    /// twin ([`TwinUse`]).
    twins: Mutex<std::collections::HashMap<usize, TwinUse>>,
    /// Physical-page ownership tracker for aliased transient RTs (`crate::alias_rt`),
    /// so aliasing barriers are emitted only on cross-resource write handoffs.
    alias_tracker: Mutex<crate::alias_rt::ListAliasTracker>,
    /// Set once `deferred.prelude_uploads` is non-empty so `prelude_uploads`
    /// skips locking `deferred` on lists with none.
    has_prelude_uploads: std::sync::atomic::AtomicBool,
    /// Set once `twins` is non-empty so `twins_written` skips locking on
    /// lists with no depth twins.
    has_twins: std::sync::atomic::AtomicBool,
    /// The list that runs those transitions just before this one: taken
    /// from [`PRELUDES`] when a submission of the list first needs one, given
    /// back when the list is reset (every submission of it has run).
    /// With it, when its allocator was made ([`allocator_trim`]).
    prelude: Mutex<Option<(Prelude, u64)>>,
    /// The pipelines the list binds, for reports of slow submissions.
    pipelines: std::sync::Arc<Mutex<std::collections::BTreeSet<String>>>,
    /// What its indirect executions ran, for the report of a removed device.
    #[cfg(feature = "diagnostics")]
    indirects: indirects::Shared,
    /// The work its indirect executions may still do (`indirect`): a
    /// shader-writable word, zeroed when the list is submitted, and after
    /// it what the clamp notes about mesh records. In memory the CPU maps:
    /// a buffer of its own, or with [`budget_pack`] a slot of a shared one.
    budget: OnceLock<Option<Budget>>,
    /// The same words in the card's own memory ([`card_budget`]), which the
    /// clamp uses instead when there is one: zeroed in the list before its
    /// first clamp, its notes copied to `budget` when the list closes.
    card_budget: OnceLock<Option<ID3D12Resource>>,
    /// Device-local scratch buffer for clamped indirect arguments (`indirect`),
    /// grown to the largest indirect execution recorded on the list.
    indirect_args: Mutex<Option<(ID3D12Resource, u64)>>,
    /// Scratch buffers of the batched clamps (`crate::indirect::batch`), and
    /// how many batches of this recording have a place in them.
    batch_args: Mutex<(Vec<ID3D12Resource>, u32)>,
    /// Refreshes of host copies that a thread of ours is still finding, and
    /// where among the list's steps they belong ([`aside`]).
    coming: Mutex<Option<(usize, std::sync::Arc<aside::Coming>)>>,
    /// Another number each time something changes that what a draw reads
    /// depends on ([`HostList::changed_something`]); no two lists have the
    /// same.
    epoch: std::sync::atomic::AtomicU64,
    /// The title calls that may record into the list ([`HostList::title_call`]).
    title_calls: std::sync::atomic::AtomicU64,
    /// The run of indirect executions the list's last one belongs to
    /// ([`crate::indirect::merge`]), and its execution if it is held back.
    indirect_run: Mutex<Option<(crate::indirect::merge::Run, Option<crate::indirect::merge::Held>)>>,
    /// Whether an execution is held back.
    holding: std::sync::atomic::AtomicBool,
    /// Whether this recording has any `Step::Placed` copy (`place::HostList::place_constant`).
    has_placed: std::sync::atomic::AtomicBool,
    /// The upscaling (`crate::streamline`) recorded in the list, noted for
    /// the present after its submission; 0 for none.
    upscale: std::sync::atomic::AtomicU64,
    /// The copy of the colour without the interface (`crate::streamline`)
    /// recorded in the list, noted likewise; 0 for none.
    hudless: std::sync::atomic::AtomicU64,
    /// Left open and empty, as made or reset, for the title's next reset
    /// ([`HostList::leave_open`]): that reset finds nothing to undo. The
    /// list's title calls and epoch then, each plus one (0: not left open).
    left_open: [std::sync::atomic::AtomicU64; 2],
    /// A mesh pipeline is bound on the list ([`HostList::leave_mesh`]).
    mesh_bound: std::sync::atomic::AtomicBool,
    /// The times the rest pipeline was bound in place of a mesh pipeline
    /// ([`crate::mesh_rest`]): a draw state that saw another number binds
    /// its pipeline and root signature again.
    rests: std::sync::atomic::AtomicU64,
    /// Counts the list in [`ALIVE`] while it lives.
    _alive: Counted,
    /// The pair of timestamps its run is timed with since its last reset
    /// (`crate::cardmeter`), or none.
    meter: AtomicU32,
    /// With `crate::cardmeter::pipelines`: the pair of the pipeline bound
    /// last, open until the next one is bound or the list closes.
    pipeline_meter: AtomicU32,
    /// The texts of the markers `note_op` set, in order (for device-removed
    /// data without marker texts), with the host GPU range a copy reads.
    #[cfg(feature = "diagnostics")]
    notes: std::sync::Arc<Mutex<Vec<Note>>>,
    /// With `VICTORY_GPU_TIMING`: a GPU timestamp before each noted command
    /// and at the end, and where they are read back.
    #[cfg(feature = "diagnostics")]
    stamps: OnceLock<Option<(ID3D12QueryHeap, ID3D12Resource)>>,
}

impl Drop for HostList {
    fn drop(&mut self) {
        crate::streamline::discard_pending(*self.upscale.get_mut());
        if self.prelude.get_mut().unwrap_or_else(|e| e.into_inner()).is_some() {
            PRELUDES_ALIVE.fetch_sub(1, Ordering::Relaxed);
        }
        let mut uavs = Vec::new();
        if let Some(card) = self.card_budget.take().flatten() {
            uavs.push((card, uav_pool::CARD_BUDGET_BYTES));
        }
        if let Some(ind) = self.indirect_args.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            uavs.push(ind);
        }
        let batches = std::mem::take(&mut self.batch_args.get_mut().unwrap_or_else(|e| e.into_inner()).0);
        uavs.extend(batches.into_iter().map(|b| (b, uav_pool::BATCH_ARGS_BYTES)));
        uav_pool::retire_uavs(uavs);
    }
}

// Allocator trim: memory stack by skornuta (skornuta/victory-memory-stack 57fb136, GPL-3.0),
// patches 13 and 17.

// SAFETY: D3D12 allocators, lists, resources and barriers are free-threaded;
// parallel recording only runs when every `list` pointer in the slice is
// unique, and every referenced `HostList` and texture stays alive until
// `Host::submit` finishes.
unsafe impl Send for PreludeJob {}
unsafe impl Sync for PreludeJob {}

impl PreludeSlots {
    /// # Safety
    /// Caller must ensure `index` is in bounds and not accessed concurrently.
    unsafe fn write(&self, index: usize, value: Option<ID3D12CommandList>) {
        // SAFETY: caller guarantees exclusive access to `index`.
        unsafe { *self.0[index].get() = value };
    }
}

#[cfg(test)]
mod prelude_tests;

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for PlanePass {}
// SAFETY: as above.
unsafe impl Sync for PlanePass {}

impl PlanePass {

}

// Indirect budgets packed: memory stack by skornuta (skornuta/victory-memory-stack 57fb136,
// GPL-3.0), patch 23.

impl Drop for BudgetSlot {
    fn drop(&mut self) {
        retire(BudgetFree(self.slab, self.offset));
    }
}

impl Budget {

}

impl Counted {
    fn new() -> Counted {
        ALIVE[0].fetch_add(1, Ordering::Relaxed);
        LISTS[3].fetch_add(1, Ordering::Relaxed);
        Counted {
            fresh: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// The list is reset: it is in use.
    fn used(&self) {
        if self.fresh.swap(false, Ordering::Relaxed) {
            LISTS[3].fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        ALIVE[0].fetch_sub(1, Ordering::Relaxed);
        self.used();
    }
}

// SAFETY: a D3D12 resource (free-threaded) and its persistent mapping,
// written only by the list that holds the chunk.
unsafe impl Send for Chunk {}

impl Scratch {
    fn shared() -> Self {
        Scratch {
            chunks: Vec::new(),
            current: 0,
            used: 0,
            shared: true,
        }
    }
}

// SAFETY: the chunk pointers are persistent mappings of D3D12 buffers.
unsafe impl Send for Scratch {}

impl Drop for Scratch {
    fn drop(&mut self) {
        give_chunks_to(std::mem::take(&mut self.chunks), self.shared);
    }
}

impl<T> Spare<T> {

}

// SAFETY: D3D12 objects (free-threaded) and persistent readback mapping,
// published once via `OnceLock` and read-only afterward.
unsafe impl Send for CardShared {}
unsafe impl Sync for CardShared {}

impl CardShared {
    /// The compare's slots and capture (parameters 4 and 5), for a list
    /// with its root signature set: bound for every pass, read only by
    /// those told to capture.
    ///
    /// # Safety
    /// An open list with the compare's root signature.
    unsafe fn bind_capture(&self, list: &ID3D12GraphicsCommandList) {
        // SAFETY: the caller's; live buffers of ours.
        unsafe {
            let slots = self.slots.0.GetGPUVirtualAddress();
            list.SetComputeRootUnorderedAccessView(4, slots);
            list.SetComputeRootUnorderedAccessView(5, self.capture.as_ref().map_or(slots, |c| c.0.GetGPUVirtualAddress()));
        }
    }
}

impl Capture {
    fn constants(self) -> [u32; 3] {
        [self.counter, self.base, self.limit]
    }
}

impl CaptureRing {

}

// SAFETY: D3D12 objects (free-threaded) and persistent mappings, guarded by
// `CARD_WORK`.
unsafe impl Send for CardWork {}

impl CardPlan {

}

impl Deferred {

}

impl Drop for Deferred {
    fn drop(&mut self) {
        give_chunks(std::mem::take(&mut self.plane_uploads));
        give_uploads(std::mem::take(&mut self.pooled));
        let mut uavs = std::mem::take(&mut self.retired_uavs);
        uavs.append(&mut self.between_uavs);
        uav_pool::retire_uavs(uavs);
        ALIVE[6].fetch_sub(self.uploads.len() as u64, Ordering::Relaxed);
        ALIVE[7].fetch_sub(self.upload_bytes, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod relay_tests;

impl CardDeclared<'_> {

}

impl CardLooked<'_> {
    fn is_empty(&self, declared: &CardDeclared<'_>) -> bool {
        match self {
            Self::Borrowed(slice) => !slice.iter().any(|l| !declared.contains_shadow(&l.0)),
            Self::Owned(vec) => vec.is_empty(),
        }
    }

    fn iter<'b>(&'b self, declared: &'b CardDeclared<'_>) -> impl Iterator<Item = &'b crate::picked::Range> + 'b {
        let (slice, filter_declared) = match self {
            Self::Borrowed(slice) => (*slice, true),
            Self::Owned(vec) => (vec.as_slice(), false),
        };
        slice.iter().filter(move |l| !filter_declared || !declared.contains_shadow(&l.0))
    }
}

impl CardBatcher {

}

impl Iterator for CardBatchIter<'_> {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        if self.cur == CARD_BATCH_NO_NEXT {
            return None;
        }
        let node = self.nodes[self.cur as usize];
        self.cur = node.next;
        Some(node.idx)
    }
}

impl CardRecordScratch {
    fn reset(&mut self) {
        self.ranges.clear();
        self.prepared.clear();
        self.batcher.clear();
        if self.ranges.capacity() > CARD_RECORD_SCRATCH_CAP {
            self.ranges = Vec::new();
        }
        if self.prepared.capacity() > CARD_RECORD_SCRATCH_CAP {
            self.prepared = Vec::new();
        }
        self.batcher.shrink_if_oversized();
    }
}

thread_local! {
    static CARD_RECORD_SCRATCH: std::cell::Cell<Option<CardRecordScratch>> = const { std::cell::Cell::new(None) };
}

impl Drop for CardRecordScratchGuard {
    fn drop(&mut self) {
        self.0.reset();
        CARD_RECORD_SCRATCH.with(|c| c.set(Some(std::mem::take(&mut self.0))));
    }
}

// SAFETY: D3D12 objects are free-threaded; a handoff is touched by the
// thread that publishes it and then by the sender alone.
unsafe impl Send for Handoff {}

// SAFETY: D3D12 objects (free-threaded) and host lists nothing records
// into; touched under the lock.
unsafe impl Send for Line {}

impl Line {

}

thread_local! {
    /// Which kind of read the next `WHY_READ` settle is for; set by [`late_blocked`].
    static READ_KIND: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

/// What the wait that comes next is for, and why not on the card.
#[cfg(feature = "diagnostics")]
static BLAMED: Mutex<(Option<(Blamed, usize)>, &'static str)> = Mutex::new((None, ""));

/// Fills of upload memory that wait only for flights, made beside the
/// submission (`VICTORY_TEAM_FAST=1`; off by default, and only with
/// [`relay_exact`] and [`relay_copy`]).
///
/// A submission whose only reads of memory flights may write are fills
/// waited on the submitting thread until those flights landed. Here the
/// submission is prepared without those fills and sent behind a wait on a
/// fence of ours; a thread of ours waits for the landings, makes the fills
/// and signals the fence. The card
/// still reads them only once made; the title's thread goes on. The
/// fetches that land flights go over the copy queue, not behind that wait.
///
/// What can go wrong: a fill takes the title's bytes as they are once the
/// flights landed, not as they were at the submission, so what the title
/// wrote there in between is read too (a view's constants a frame early).
mod beside;

impl RelayBack {

}

pub(crate) mod aside;
mod cards;
mod lists;
mod submit;
mod upload;
mod present;
mod memory;
mod meter;
mod batch_work;
mod relay;
mod budgets;
mod card_work;
mod deferred;
mod mapped;
mod residency;
mod retired;
mod device;
mod prelude;
mod planes;
mod pools;
mod card_compare;
mod late;
mod refresh;
mod window;
mod defrag;
mod window_proc;
mod types;

pub use device::*;
pub use defrag::*;
pub use pools::*;
pub(crate) use residency::*;
pub(crate) use types::*;
pub(crate) use retired::*;
pub(crate) use prelude::*;
pub(crate) use planes::*;
pub(crate) use card_compare::*;
pub(crate) use late::*;
pub(crate) use relay::*;
pub(crate) use refresh::*;
pub(crate) use window::*;
pub(crate) use window_proc::*;
mod frame_log;
pub(crate) mod awake;
#[cfg(test)]
mod bus;
mod card_steps;
#[cfg(feature = "diagnostics")]
mod fill_wait;
#[cfg(feature = "diagnostics")]
pub(crate) mod indirects;
mod font;
mod lazy;
#[cfg(test)]
mod membench;
pub(crate) mod gaps;
mod menu;
pub use menu::{settings_env_character, settings_pad_capture, settings_pad_key};
mod panel;
mod modlayer;
pub(crate) mod place;
mod pacing;
mod recycle;

mod send;
pub(crate) use send::{goes_as_words, own as own_sends, words_under};
#[cfg(feature = "diagnostics")]
pub(crate) mod spans;
mod torn;
#[cfg(feature = "diagnostics")]
mod traffic;
pub(crate) mod two_queues;
pub(crate) mod upcheck;
mod uav_pool;
mod upq;
#[cfg(feature = "diagnostics")]
mod stamps;
#[cfg(feature = "diagnostics")]
pub(crate) use stamps::{timeline_ready, timeline_restart, timeline_stamps};

#[cfg(test)]
mod late_tests;

thread_local! {
    /// Empty tables reused by consecutive collections on this thread.
    static SPARE_DECLARED: std::cell::Cell<Option<DeclaredScratch>> = const { std::cell::Cell::new(None) };
}

impl Host {

}

impl HostList {

}

impl SubmissionTiming {
    fn new(start: Instant, lists: usize, parts: usize) -> Self {
        Self { start, phase_start: start, phase: "submit: the submission lock", lists, parts, phases: Vec::new() }
    }

    fn next(&mut self, phase: &'static str) {
        let now = Instant::now();
        let us = now.duration_since(self.phase_start).as_micros() as u64;
        if us >= 1_000 {
            self.phases.push((self.phase, us));
        }
        self.phase = phase;
        self.phase_start = now;
    }
}

impl Drop for SubmissionTiming {
    fn drop(&mut self) {
        let total_us = self.start.elapsed().as_micros() as u64;
        if total_us >= 10_000 {
            self.next("");
            tracing::info!(lists = self.lists, parts = self.parts, total_us, phases_us = ?self.phases, "slow host submission");
        }
    }
}

#[cfg(test)]
mod wide_refresh_tests;

thread_local! {
    /// The last submission's [`Batch`] on this thread, emptied, with the
    /// room its tables and lists grew to: some 28 submissions a frame
    /// each made them anew, grown from nothing (hash tables rehashed as
    /// they grew, about 2% of the submitting thread in profile-y-prof60).
    static SPARE_BATCH: std::cell::Cell<Option<Batch>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod batch_copy_tests;

#[cfg(test)]
mod written_spans_tests;

impl Batch {

}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    /// The kernel's write into a process's memory, `(process, address,
    /// bytes, length, written out)`: an NTSTATUS, negative when a page of
    /// the range is not there or not writable. It changes no protection.
    fn NtWriteVirtualMemory(
        process: *mut std::ffi::c_void,
        base: *mut std::ffi::c_void,
        buffer: *const std::ffi::c_void,
        size: usize,
        written: *mut usize,
    ) -> i32;
}

impl Host {

}

/// The swap chain's `Present` on a thread of its own.
///
/// What was found (RTX 5090, native 4K, 2026-11-28): the NVIDIA driver lets `Present` return
/// when the card has run the frame, not before. It sleeps in the call (1 to 10 ms, 7 ms on
/// average with DLAA, 1.5 ms with DLSS Quality where the card has half the work), and the
/// thread that prepares the submissions, which is what the frame waits for, stood still for as
/// long: a frame was that thread's work plus the card's tail, and the card had nothing to run
/// while the next frame's first submission was prepared. No setting of the driver's changes it
/// (maximum pre-rendered frames 0, 1 or 3 in the profile), nor the swap chain's buffers (3),
/// nor presents that may not tear, nor a window that covers the screen.
///
/// - `VICTORY_PRESENT_ASIDE=1`: the call alone is handed to the thread. No gain: the driver
///   keeps its lock while it sleeps, and the preparing thread waits at its next call into it.
/// - `VICTORY_PRESENT_QUEUE=1`: the swap chain is made on a queue of its own. The frame is
///   drawn into a stand-in texture on the main queue; the thread has its queue wait (on the
///   card: `ID3D12CommandQueue::Wait`) for that, copies the stand-in to the back buffer and
///   presents. What the driver waits for is then that queue's.
///
/// Either way the preparing thread waits for the present handed over last to have returned
/// before it hands over the next (or changes the swap chain).
mod present_aside;

impl SwapChainRetry {
    /// `Some(result)` when the call may be made now (a failed call waits a
    /// second before the next), `None` while it may not.
    fn attempt<T, E>(
        &mut self,
        now: Instant,
        operation: impl FnOnce() -> Result<T, E>,
    ) -> Option<Result<T, E>> {
        if self.next_attempt.is_some_and(|next| now < next) {
            return None;
        }
        let result = operation();
        self.next_attempt = result.is_err().then(|| now + Duration::from_secs(1));
        Some(result)
    }
}

#[cfg(feature = "diagnostics")]
impl FrameTimes {
    const MAX: usize = 50_000;

}

impl Drop for Meter {
    fn drop(&mut self) { self.report_budget(); }
}

impl Meter {

}

impl Host {

}

/// Tests: what a present put into the back buffer, read back before the
/// panel, notice and menu are drawn over it.
#[cfg(test)]
mod present_seen;

#[cfg(test)]
mod packed_present_tests;

#[cfg(test)]
mod title_window_tests;

impl Host {

}

impl Host {
}

fn root_with_direct_heaps(device: &ID3D12Device) -> bool {
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                    | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
                ..Default::default()
            },
        },
    };
    // SAFETY: the description lives through the calls; the blob is read in
    // full before it is released.
    unsafe {
        let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        if D3D12SerializeVersionedRootSignature(&desc, &mut blob, None).is_err() {
            return false;
        }
        let Some(blob) = blob else { return false };
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature::<ID3D12RootSignature>(0, bytes).is_ok()
    }
}

#[cfg(all(test, feature = "diagnostics"))]
mod frame_times;

#[cfg(test)]
mod trail;

#[cfg(test)]
mod spare;

#[cfg(test)]
mod refresh_tests;

#[cfg(test)]
mod batch; // Batch::texture_due lives here; `mod tests` is already taken at the top of this file

