//! Host descriptor heaps behind the title's shader-visible heaps (decision
//! 0007, step 3). Translated shaders index the heaps directly at the
//! title's descriptor positions, so each host heap keeps the title heap's
//! order: slot `i` is made from what the title wrote at slot `i`, when it
//! writes it (view creation and descriptor copies) and again when a draw
//! reads it through a table and finds the slot changed.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Logs `what` the first time it happens.
macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

mod heap;
mod views;
mod types;

pub(crate) use views::*;
pub(crate) use types::*;
mod queue;
mod mips;

use victory_trace::tracy::streaming::{self, Count};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::places::Places;
use super::slots::DynamicSlots;
use super::{VIEW_TAG, View, view_at};
#[cfg(feature = "diagnostics")]
use crate::capture::dlss::slots as slot_history;
use crate::host::host;

impl Made {
    const LOCKS: usize = 512;

}

pub(crate) struct HostHeap {
    /// Identity of this host heap instance, checked by [`release`] so a stale
    /// list resetting after a title heap was replaced at the same address does
    /// not free slots belonging to the new heap.
    id: u64,
    pub(crate) buffer_sweep: Mutex<crate::draw::BufferSweep>,
    pub(crate) buffer_frame: std::sync::atomic::AtomicU64,
    pub(crate) heap: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    /// Slots mirroring the title's; view heaps have `dynamic` more.
    count: u32,
    /// Dynamic slots past `count`: [`DYNAMIC`] in view heaps, none in
    /// sampler heaps. (Upstream falls back to 2^16 on a capped host heap;
    /// ours keeps 2^18 there: 2^16 and 2^17 both ran out in this title.)
    dynamic: u32,
    sampler: bool,
    /// Where the raw twins of the title's slots start
    /// (`victory_shader::emit::raw_views`; 0: there are none), and which of
    /// them are not null.
    raw: u32,
    twins: Vec<std::sync::atomic::AtomicBool>,
    /// Maps title indices to a smaller physical heap, when enabled.
    places: Option<Places>,
    /// When each slot was written last (with `crate::book`; else empty).
    #[cfg(feature = "diagnostics")]
    written: Vec<std::sync::atomic::AtomicU32>,
    /// The record (view index and generation) each slot was last made from.
    made: Made,
    /// Short-lived proofs for the opt-in delayed BC7 keep, keyed by slot.
    visible_mip_keeps: VisibleMipKeeps,
    /// The same for a slot whose descriptor is made and stays (else 0): what
    /// [`HostHeap::mirror`] asks first, without the lock. Changed under it.
    quick: Vec<std::sync::atomic::AtomicU64>,
    /// The records of the title's heap as the pass over records copied in
    /// as bytes last saw them ([`Copied::changes`]). Made on first
    /// use.
    copied: Mutex<Vec<u8>>,
    /// New ones of them that wait for a draw ([`HostHeap::copied_wait`]),
    /// by the frame they were found in.
    waiting: Mutex<std::collections::VecDeque<(u64, Vec<u32>)>>,
    /// The slots made from a texture whose memory was found away, with what
    /// they were made from and when that was
    /// ([`HostHeap::texture_slot_gone`]).
    away: Mutex<std::collections::HashMap<u32, (u64, u64)>>,
    /// The slots [`HostHeap::texture_slot_gone`] gave up as streamed out
    /// (shown the neutral texture), until their memory is noted as mapped
    /// again: then they go first in the queue ([`HostHeap::texture_slots_remapped`]).
    gone_slots: Mutex<std::collections::HashSet<u32>>,
    /// The host resource each slot views, held while the slot does: shaders
    /// index heaps directly, so a slot the title has not rewritten since it
    /// released the resource may still be read, and a freed host resource
    /// read there is a GPU page fault (the console reads stale memory).
    ///
    /// A lock for each slot: one for the heap was what the recording threads
    /// waited for most (5.6 % of their time, profile waits-1: each descriptor
    /// made for a draw takes it, and lets go of what the slot held under it).
    kept: Box<[Mutex<Option<ID3D12Resource>>]>,
    /// With `VICTORY_QUICK_KEEP=1`, the identities in `kept`, published under
    /// each slot's lock. Only used to recognise a repeat of an already held
    /// resource. Taking or replacing an actual COM reference still locks.
    kept_ids: Box<[std::sync::atomic::AtomicUsize]>,
    /// Two-level 64-bit bitmap allocator for dynamic slots (taken by lists
    /// not yet reset), with its next-fit cursor and `too_long` watermark.
    next: Mutex<DynamicSlots>,
    /// How many dynamic slots are free (mirrored from `next` under its lock
    /// so lock-free readers and tests can observe it without locking).
    free: std::sync::atomic::AtomicU32,
    /// View heaps: the bytes per element of the buffer view at each title
    /// slot, for shaders that pick a buffer by an index they compute
    /// (`victory_shader::emit::SLOT_STRIDES`): an upload buffer of
    /// `SLOT_STRIDES_COUNT` dwords, optional physical places, then the
    /// guest view addresses. Also holds its GPU address and CPU mapping.
    strides: Option<(ID3D12Resource, u64, usize)>,
    strides_wb: bool,
    /// Title slots with a nonzero guest address, including views whose
    /// physical host descriptor is deferred. Used to clear overwritten slots.
    addressed: Slots,
    /// Title slots holding buffer views. Such a view gets its host slot
    /// (and its memory a host copy) only when something reads it: a draw
    /// through a table, or [`HostHeap::buffer_slots`] for shaders that pick
    /// buffers from the whole heap.
    buffers: Slots,
    /// Of those and of the slots that left the set: the ones written since
    /// [`HostHeap::buffer_changes`] last took them.
    changed: Slots,
    /// Title slots holding a view of a texture the title may fill itself (a
    /// placed texture, a texture object), with the frame from which they
    /// are due: such a texture is uploaded when a draw reads it through a
    /// table; one a shader picks by a computed index is brought up to date
    /// from here ([`HostHeap::texture_slots_due`]).
    textures: Mutex<TextureQueue>,
    /// Slots whose speculative texture recheck another pass is recording.
    checking: Mutex<std::collections::HashSet<u32>>,
    /// What `textures` holds, read without its lock ([`QueueMarks`]).
    marks: std::sync::Arc<QueueMarks>,
    /// Per-slot `(seq << 1) | keeps` generation bumped under `made.lock(index)`
    /// on every `TextureQueue` state change so published [`QueueBatch`] flushes
    /// drop superseded ops and stay linearizable with lock-free `marks` skips.
    slot_state: Box<[std::sync::atomic::AtomicU32]>,
    /// Capacity hints for [`Due`] (`again`, `fresh`, `checked`), pre-allocated
    /// before taking `textures`'s lock so steady-state passes avoid reallocs
    /// inside the critical section.
    due_hints: [std::sync::atomic::AtomicUsize; 3],
    /// Per title slot, the frame (plus one; 0: never) in which a draw last
    /// read it through a table, or made a table it lies in (with
    /// [`TABLED_READ`] set if the draw read it). The draw that
    /// reads such a slot brings its texture up to date itself and the slot
    /// then leaves `textures`; a write of a slot that was a table's within
    /// the last [`TABLED_FRAMES`] frames is due only [`TABLED_GRACE`]
    /// frames later, by when its draw has read it. A title that builds a
    /// table per draw writes thousands of texture views a frame into slots
    /// only tables read (the title: some 2,500 a frame in its
    /// opening cutscene, a few hundred textures over and over), and every
    /// one of them stood in the queue of textures picked by index, ahead
    /// of or behind the ones shaders do pick by index.
    tabled: Vec<std::sync::atomic::AtomicU32>,
    /// The title memory each placed texture view of this heap describes,
    /// by slot and by address ([`Spans`]): which slots a newer view of
    /// other memory there makes stale, and which to look at again when the
    /// runtime maps, unmaps or writes memory ([`remapped`]).
    placed: std::sync::Arc<Mutex<Spans>>,
    /// The slots that may be in `placed` (a slot noted there is put here
    /// under its lock, and taken out when it is forgotten there; a slot
    /// another's view made stale stays, which says only "may"): a write of
    /// any other view needs nothing of `placed` ([`spans_quick`]).
    spanned: Slots,
    /// Last remap processed by this heap. The lock also serializes its passes.
    remap_cursor: Mutex<u64>,
    /// Hardware ray tracing (`VICTORY_HW_RT=1`): the title's slots holding a
    /// ray-tracing structure's view, by the console structure's address, so
    /// [`HostHeap::refresh_tlas`] points them at the host structure when it
    /// is built or made again elsewhere. (Ported from
    /// Leslie-d-a/VIctory-NVIDIA-HWRT 61e389e0; original by dakisback2 ecc49d5b.)
    has_tlas_slots: std::sync::atomic::AtomicBool,
    tlas_slots: Mutex<std::collections::HashMap<u32, u64>>,
}

/// What a texture slot showed before its last write: its record (0: null or
/// the neutral texture), when (ms), and the submissions begun and finished.
#[cfg(feature = "diagnostics")]
static BEFORE: Mutex<std::collections::BTreeMap<u32, (u64, u64, (u64, u64), &'static str)>> =
    Mutex::new(std::collections::BTreeMap::new());

#[cfg(feature = "diagnostics")]
impl HostHeap {

}

impl PendingListFlip {

}

impl Spans {

}

impl RemapQueue {

}

thread_local! {
    /// The ranges [`remapped`] keeps for the queue while this thread is in
    /// [`remapped_gathered`]; `None` outside it.
    static GATHERED: std::cell::RefCell<Option<Vec<(usize, usize)>>> = const { std::cell::RefCell::new(None) };
}

impl QueueMarks {

}

impl Drop for QueueMarks {
    fn drop(&mut self) {
        if *self.has_held.get_mut() {
            HELD_HEAPS.fetch_sub(1, std::sync::atomic::Ordering::Release);
        }
    }
}

impl DueBuckets {
    const MAX_SPARE_CAP: usize = 8192;

}

impl TextureQueue {

}

impl Drop for TextureRecheck<'_> {
    fn drop(&mut self) {
        self.checking.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.index);
    }
}

impl Due {

}

impl TextureQueue {

}

impl QueueOp {
}

impl QueueBatch {
    #[allow(dead_code)] // referenced in test comments; flush trigger uses queue_batch_max()
    const LIMIT: usize = 64;

}

impl<'a> QueueFlusher<'a> {

}

impl Drop for QueueFlusher<'_> {
    fn drop(&mut self) {
        self.batch.flush(self.host);
    }
}

impl HostHeap {

}

impl std::ops::Deref for QueueGuard<'_> {
    type Target = TextureQueue;
    fn deref(&self) -> &TextureQueue {
        &self.queue
    }
}

impl std::ops::DerefMut for QueueGuard<'_> {
    fn deref_mut(&mut self) -> &mut TextureQueue {
        &mut self.queue
    }
}

impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        if let Some((site, since)) = self.held {
            super::QUEUE_LOCK[2][site].fetch_add(since.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl HostHeap {

    /// Textures a pass asks again for their levels
    /// ([`HostHeap::texture_slots_waiting`]): the first ones given tiles
    /// may take the room the others were asked for, and an upload that
    /// gives nothing is a whole texture staged and copied for nothing.
    const WAITING_A_PASS: usize = 128;

}

impl Kin {
}

impl MipKeepStage {

}

impl VisibleMipEvidence {

}

impl VisibleMipKeeps {

}

impl<'a> MovedMips<'a> {

}

impl MipPrefixRead {
}

// SAFETY: the bytes are reached through `changes` alone, whose callers take
// parts apart from one another; the guard stays with the thread that has it.
unsafe impl Sync for Copied<'_> {}

impl Copied<'_> {

}

#[cfg(test)]
mod changed_records_tests;

#[cfg(test)]
mod tests;

impl ListViews {
    const SLOTS: u32 = 8192;

}

thread_local! {
    static LIST_VIEWS: std::cell::RefCell<Option<ListViews>> = const { std::cell::RefCell::new(None) };
    /// The CPU addresses of this thread's [`ListViews`] slots ([`beside`]),
    /// kept apart so they can be asked while `LIST_VIEWS` is borrowed.
    static LIST_VIEW_SLOTS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
mod zero_alloc_tests;

#[cfg(test)]
mod bake_flip_tests;

#[cfg(all(test, windows))]
mod audit_regressions;

#[cfg(test)]
mod view_limit_tests;

thread_local! {
    /// Whether this thread is in [`HostHeap::mirror_for_pass`].
    static FOR_PASS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
