use super::super::*;

use super::*;

pub(crate) struct MappedBarrier<S> {
    pub(in crate::host) needed: std::sync::atomic::AtomicU64,
    pub(in crate::host) done: std::sync::atomic::AtomicU64,
    pub(in crate::host) state: Mutex<S>,
}

/// A queue of its own that new memory is waited for with ([`mapped`]).
pub(crate) struct Aside {
    pub(in crate::host) queue: ID3D12CommandQueue,
    pub(in crate::host) list: ID3D12CommandList,
    pub(in crate::host) fence: ID3D12Fence,
    pub(in crate::host) event: windows::Win32::Foundation::HANDLE,
    pub(in crate::host) value: u64,
    pub(in crate::host) _keep: (ID3D12CommandAllocator, [ID3D12Resource; 2]),
}

pub(crate) struct BuryPool {
    pub(in crate::host) queue: Mutex<std::collections::VecDeque<Vec<(u64, Retired)>>>,
    pub(in crate::host) ready: std::sync::Condvar,
}

/// What [`CARD_CLOCK_US`] is measured with.
pub(crate) struct CardClock {
    pub(in crate::host) fence: ID3D12Fence,
    /// Signals sent so far; and, while the card has reached the last of
    /// them, since when and what [`worked`] said then.
    pub(in crate::host) state: Mutex<(u64, Option<(std::time::Instant, u64)>)>,
    pub(in crate::host) sent: std::sync::Condvar,
}

/// What a list does with a depth texture that has a colour twin
/// ([`crate::resource::Twin`]). Lists are recorded on many threads and run
/// in submission order, so a list cannot know which side an earlier list
/// leaves behind: it notes which sides it uses as it finds them, and its
/// prelude copies one side into the other at submission if that side is
/// behind then. From its first use of a side on, the list knows.
pub(crate) struct TwinUse {
    /// The depth texture (the title resource's host copy) and its twin.
    pub(in crate::host) depth: std::sync::Arc<crate::resource::HostTexture>,
    pub(in crate::host) twin: std::sync::Arc<crate::resource::Twin>,
    /// The sides (depth texture, twin) the list uses as it finds them.
    pub(in crate::host) needs: [bool; 2],
    /// Whether each side lacks what the other was written last, where the
    /// list is now; `None`: as the list found it.
    pub(in crate::host) behind: [Option<bool>; 2],
    /// The draw or dispatch being prepared writes the twin.
    pub(in crate::host) writing: bool,
    /// The depth plane's twin holds what the plane lacks although the list
    /// copied the twins since: the plane's pass waits for the list's close.
    pub(in crate::host) late: bool,
}

pub(crate) struct PreludePlan {
    pub(in crate::host) syncs: Vec<(std::sync::Arc<crate::resource::HostTexture>, std::sync::Arc<crate::resource::Twin>, bool)>,
    pub(in crate::host) aliasing: Vec<D3D12_RESOURCE_BARRIER>,
    pub(in crate::host) to_copy: Vec<D3D12_RESOURCE_BARRIER>,
    pub(in crate::host) barriers: Vec<D3D12_RESOURCE_BARRIER>,
    pub(in crate::host) uploads: Vec<(crate::texture::PreludeUpload, bool)>,
    pub(in crate::host) detiles: Vec<std::sync::Arc<crate::texture::Staging>>,
    pub(in crate::host) _aliased: Vec<std::sync::Arc<crate::resource::HostTexture>>,
    pub(in crate::host) submission: u64,
}

pub(crate) struct PreludeJob {
    pub(in crate::host) list: *const HostList,
    pub(in crate::host) plan: PreludePlan,
}

pub(crate) struct PreludeSlots(pub(crate) Vec<std::cell::UnsafeCell<Option<ID3D12CommandList>>>);

// SAFETY: each worker writes exclusively to its own index `i`.
unsafe impl Sync for PreludeSlots {}

/// Per kind of twin and depth format, the root signature and pipeline
/// made when first needed (`None` if the host refused).
pub(crate) struct PlanePass {
    pub(in crate::host) made: Mutex<Vec<(bool, i32, Option<PlanePipeline>)>>,
}

/// A slot of [`BUDGET_SLABS`]: its buffer (held, for the copy of the
/// card's notes into it), where in it, and the slot's mapped address. Given
/// back when dropped, behind the submissions running then.
pub(crate) struct BudgetSlot {
    pub(in crate::host) buffer: ID3D12Resource,
    pub(in crate::host) slab: usize,
    pub(in crate::host) offset: u64,
    pub(in crate::host) data: usize,
}

/// Gives a slot back when dropped ([`retire`] drops it once the
/// submissions running at its list's end have finished).
pub(crate) struct BudgetFree(pub(crate) usize, pub(crate) u64);

impl Drop for BudgetFree {
    fn drop(&mut self) {
        BUDGET_SLABS.lock().unwrap_or_else(|e| e.into_inner()).1.push((self.0, self.1));
    }
}

/// One in [`ALIVE`]`[0]` while it lives (a host list), and one in
/// [`LISTS`]`[3]` until it is first reset.
pub(crate) struct Counted {
    /// Not reset since it was made.
    pub(in crate::host) fresh: std::sync::atomic::AtomicBool,
}

/// A chunk of scratch/upload memory for lists: the buffer, its mapping, its
/// cached GPU virtual address, and whether it uses CPU write-back (`L0`) memory.
pub(crate) struct Chunk {
    pub(in crate::host) buffer: ID3D12Resource,
    pub(in crate::host) data: usize,
    pub(in crate::host) gpu: u64,
    pub(in crate::host) wb: bool,
}

/// Scratch chunks handed out front to back: the chunks (each with its
/// bytes), the one in use, the bytes used in it, and whether the chunks lie
/// in [`Host::shared_buffer`] memory instead of upload memory.
#[derive(Default)]
pub(crate) struct Scratch {
    pub(in crate::host) chunks: Vec<(Chunk, u64)>,
    pub(in crate::host) current: usize,
    pub(in crate::host) used: u64,
    pub(in crate::host) shared: bool,
}

/// Things of some sizes that nothing holds now, kept for whoever next asks
/// for one of the same size.
pub(crate) struct Spare<T> {
    pub(in crate::host) kept: Vec<(T, u64)>,
    pub(in crate::host) bytes: u64,
    /// The fewest bytes kept since the last [`Spare::trim`]: kept all that
    /// while and never asked for (memory stack by skornuta,
    /// skornuta/victory-memory-stack 57fb136, GPL-3.0).
    pub(in crate::host) low: u64,
}

pub(crate) struct CardShared {
    pub(in crate::host) root: ID3D12RootSignature,
    pub(in crate::host) pso: ID3D12PipelineState,
    /// Batched piece-table variant ([`CARD_COMPARE_BATCH`]): collapses many
    /// scattered spans of one copy into a single dispatch.
    pub(in crate::host) batch_root: ID3D12RootSignature,
    pub(in crate::host) batch_pso: ID3D12PipelineState,
    /// Persistent upload ring of `[piece, out_at_bytes]` job entries read by
    /// [`CARD_COMPARE_BATCH`] (buffer, mapping, bytes). A plan writes only
    /// the entries it took ([`take_card_jobs`]).
    pub(in crate::host) jobs: (ID3D12Resource, usize, u64),
    /// One dword per piece compared, odd where the piece differs: PC
    /// memory, mapped (buffer, mapping, bytes).
    pub(in crate::host) differs: (ID3D12Resource, usize, u64),
    /// Beside `differs`, the slot of [`CardShared::capture`] each piece went
    /// to ([`land_capture`]), and past them the plans' counters: PC memory,
    /// mapped.
    pub(in crate::host) slots: (ID3D12Resource, usize, u64),
    /// With [`land_capture`]: the pieces the compare found differing, as it
    /// found them (PC memory, mapped). Which slots plans hold is
    /// [`CardWork::ring`].
    pub(in crate::host) capture: Option<(ID3D12Resource, usize, u64)>,
}

/// What the host keeps for copies in the card's own memory
/// ([`crate::shadow::cards`]): three lists of ours and the compare.
pub(crate) struct CardWork {
    /// Before a submission's lists: what changed on the copies' CPU side
    /// goes to their card side. Those not in use: a plan takes one and
    /// gives it back when its submission has run (`Host::card_done`), so
    /// that submissions sent ahead ([`late`]) each have their own.
    pub(in crate::host) sync: Vec<Prelude>,
    /// After them, in the same submission: the compare of the declared
    /// ranges with their bytes from before. As `sync`.
    pub(in crate::host) check: Vec<Prelude>,
    /// After it ran: the pieces that differ come down.
    pub(in crate::host) fetch: Prelude,
    /// Entries of [`CardShared::jobs`] taken by plans still in flight
    /// ([`take_card_jobs`]).
    pub(in crate::host) jobs_taken: u32,
    /// Where the pieces that differ are fetched to: PC memory, mapped.
    pub(in crate::host) fetched: Option<(ID3D12Resource, usize, u64)>,
    /// Last time this capacity was needed, not merely read from.
    pub(in crate::host) fetched_large_at: u64,
    /// The dwords of `differs` taken by plans whose results were not read
    /// yet.
    pub(in crate::host) taken: u32,
    /// Plans made and not done with (`Host::card_done`).
    pub(in crate::host) out: u32,
    /// With [`land_capture`]: which slots of [`CardShared::capture`] plans
    /// hold.
    pub(in crate::host) ring: CaptureRing,
    /// The next of the plans' counters.
    pub(in crate::host) counter: u32,
}

/// A plan's slots of the capture: its counter (bytes into the slots
/// buffer), its first slot, how many.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Capture {
    pub(in crate::host) counter: u32,
    pub(in crate::host) base: u32,
    pub(in crate::host) limit: u32,
}

/// Which slots of the capture the plans out hold: runs, in the order the
/// plans were made, which is the order they are done with.
#[derive(Default)]
pub(crate) struct CaptureRing {
    pub(in crate::host) held: std::collections::VecDeque<(u32, u32)>,
    /// Where the next run starts.
    pub(in crate::host) head: u32,
}

/// One declared range of a copy in the card's memory, in a submission.
pub(crate) struct CardRange {
    pub(in crate::host) shadow: std::sync::Arc<crate::shadow::Shadow>,
    /// As declared (title addresses), for the statistics.
    pub(in crate::host) declared: (usize, usize),
    pub(in crate::host) span: crate::shadow::CardSpan,
    /// Its first piece's dword in the compare's results.
    pub(in crate::host) at: u32,
    /// Whether the card compares it; else every piece is fetched.
    pub(in crate::host) compared: bool,
    /// Looked at by `crate::picked`, and not declared: what is found changed
    /// there was written through a view nobody declared. Not landed.
    pub(in crate::host) picked: bool,
    /// Picked by [`lazy`]: compared and stored (mode 2), and what is found
    /// tells `lazy` which pieces were written lately.
    pub(in crate::host) lazy: bool,
}

/// What a submission does for copies in the card's memory.
pub(crate) struct CardPlan {
    pub(in crate::host) ranges: Vec<CardRange>,
    /// The compare, run after the submission's lists.
    pub(in crate::host) check: Option<ID3D12CommandList>,
    /// The copies whose card side was brought up to date, alive until the
    /// submission has run.
    pub(in crate::host) _synced: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    /// The lists of ours the plan recorded (whether the compare, the
    /// list), given back by `Host::card_done`.
    pub(in crate::host) lists: Vec<(bool, Prelude)>,
    /// With [`relay`]: the number of the send to copies in the card's memory
    /// that the submission ran behind ([`QUEUE_ORDER`]).
    pub(in crate::host) sent_as: u64,
    /// With [`upcheck`]: the look at what it sent up.
    pub(in crate::host) looks: Option<upcheck::Looks>,
    /// With [`send`]: the memory its sends come from.
    pub(in crate::host) sends: Option<send::Memory>,
    /// Per-shadow backups held until the GPU finishes a submission whose packed upload failed.
    pub(in crate::host) _fallback_uploads: Vec<ID3D12Resource>,
    /// Held through completion of the DIRECT commands consuming the copy.
    pub(in crate::host) upload_slot: Option<upq::Slot>,
    /// With [`land_capture`]: its slots of the capture, and the run of the
    /// ring they are (given back by `Host::card_done`).
    pub(in crate::host) capture: Option<(Capture, (u32, u32))>,
}

/// What a list does on the CPU when it is submitted: copies between host
/// memory regions (title buffers, upload buffers and buffer copies), and
/// the upload buffers its GPU commands read, kept until the list is reset.
#[derive(Default)]
pub(crate) struct Deferred {
    pub(in crate::host) framegen_camera: crate::streamline::fsr::camera::Recording,
    /// Destination, source, bytes.
    pub(in crate::host) copies: Vec<Step>,
    pub(in crate::host) uploads: Vec<ID3D12Resource>,
    /// Copy sources from [`HostList::upload`]'s pool: the buffer, its size
    /// class, whether it is a shared buffer. Given back to the pool when the
    /// list is reset.
    pub(in crate::host) pooled: Vec<(Chunk, u64, bool)>,
    /// Standalone upload footprints kept through this list's fence (movie planes).
    pub(in crate::host) plane_uploads: Vec<(Chunk, u64)>,
    /// Title textures whose upload the list's prelude records if the check at
    /// submission finds it due (`crate::texture::prelude_uploads`).
    pub(in crate::host) prelude_uploads: Vec<crate::texture::PreludeUpload>,
    /// Title textures whose staging buffer the list's prelude detiles on the
    /// card before the list copies from it (`crate::gpudetile`).
    pub(in crate::host) detiles: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// The bytes of `uploads` (counted in [`ALIVE`] while they are held).
    pub(in crate::host) upload_bytes: u64,
    /// Host objects the list's commands name (pipelines, root signatures,
    /// descriptor heaps): the title may release its objects before it
    /// submits the list.
    pub(in crate::host) kept: Vec<windows::core::IUnknown>,
    /// Frame generation snapshots cannot be reused while this list can write them.
    #[allow(dead_code)] // DLSS-only path
    pub(in crate::host) fg_snapshots: Vec<std::sync::Arc<crate::streamline::FgSnapshot>>,
    /// The pipelines and root signatures [`HostList::bind_pipeline`] kept, by address.
    pub(in crate::host) bound: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// Buffer ranges refreshed since the last title copy (host copy,
    /// address, bytes): refreshing them again would find the same bytes.
    pub(in crate::host) refreshed: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    /// Ranges declared written by shaders since the list last wrote title
    /// memory (host copy, address, bytes): declaring them again would
    /// change nothing.
    pub(in crate::host) gpu_written: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    /// Ranges declared written by shaders since the open batched clamp
    /// ([`HostList::batch_opened`]).
    pub(in crate::host) batch_writes: Option<crate::indirect::batch::WriteLog>,
    /// Scratch memory [`HostList::fill_scratch`] fills since the list last
    /// wrote title memory (source, bytes): its host address.
    pub(in crate::host) filled: std::collections::HashMap<(usize, usize), u64, std::hash::BuildHasherDefault<AddressHash>>,
    /// Scratch memory of constant views since the list last wrote title
    /// memory, with `VICTORY_CBV_ONCE=1` (source, bytes): the buffer, its
    /// GPU address, the CPU address of its fill, and whether more than one
    /// slot shows it ([`HostList::constants_held`]).
    pub(in crate::host) constants: std::collections::HashMap<(usize, usize), (ID3D12Resource, u64, usize, bool), std::hash::BuildHasherDefault<AddressHash>>,
    /// Textures whose contents the list brings up to date.
    pub(in crate::host) textures: std::collections::HashSet<usize>,
    /// Bottom-of-pipe writes, done once the list has run: address, what,
    /// bytes.
    pub(in crate::host) writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Textures read back (texture to buffer copies), done once the list
    /// has run: the host buffer the list copies the texels into, the title
    /// memory they go to, the bytes of a row, the rows, the title's row
    /// pitch.
    pub(in crate::host) backs: Vec<(crate::texback::ReadBack, usize, crate::resource::ReadbackRows)>,
    /// Title textures of the kinds copied back ([`crate::texback`]) that
    /// the list's shaders write, copied when the list closes.
    pub(in crate::host) back_wanted: Vec<crate::texback::Target>,
    /// Those copies, whose texels go to title memory once the list has run.
    pub(in crate::host) texture_backs: Vec<crate::texback::Back>,
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) dlss_capture: Vec<crate::capture::dlss::Pair>,
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) material_probes: Vec<crate::capture::material::Probe>,
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) gbuffer_capture: Vec<crate::capture::dlss::GBufferSample>,
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) gbuffer_depth: Option<crate::capture::dlss::DepthSample>,
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) gbuffer_pre_resolve: Option<crate::capture::dlss::PreResolveSample>,
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) gbuffer_pre_resolve_attempted: bool,
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) gbuffer_cbv: Vec<crate::capture::dlss::CbvSample>,
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) gbuffer_early_alias: bool,
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) gbuffer_native_mesh_calls: u32,
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) gbuffer_third_draw: Option<Box<crate::capture::dlss::ThirdDrawSample>>,
    /// Whether the indirect-work budget is zeroed for this recording (a
    /// step on the CPU, or in the list for the card's copy).
    pub(in crate::host) budget_zeroed: bool,
    /// The indirect scratch buffer (`HostList::indirect_args`, by its
    /// interface pointer) that a clamp in this recording left readable as
    /// indirect arguments; 0 if none. It stays readable until the next
    /// clamp into it ([`HostList::indirect_state`]).
    pub(in crate::host) indirect_readable: usize,
    /// Ranges `[dst, dst + len)` written on the GPU by `Step::Placed` in
    /// this recording, in order, with the destination host copy.
    pub(in crate::host) placed_written: Vec<(usize, usize, std::sync::Arc<crate::shadow::Shadow>)>,
    /// Current per-recording GPU buffer `(buffer, capacity, used)` for
    /// inline placed constant snapshots ([`place`]).
    pub(in crate::host) placed_cbv: Option<(ID3D12Resource, u64, u64)>,
    /// Device-local buffers of `HostList::between` left in `COPY_SOURCE` until
    /// `HostList::close` returns them to `COMMON`.
    pub(in crate::host) between_uavs: Vec<(ID3D12Resource, u64)>,
    /// Device-local scratch buffers already in `COMMON`, recycled on drop.
    pub(in crate::host) retired_uavs: Vec<(ID3D12Resource, u64)>,
    /// What of ours the list's commands use and that may be used again only
    /// once the list has run its last time: let go when it is reset
    /// ([`HostList::hold`]).
    pub(in crate::host) held: Vec<Box<dyn Send>>,
}

pub(crate) struct FlaggedSpan {
    pub(in crate::host) copy: usize,
    pub(in crate::host) id: u64,
    pub(in crate::host) first: u32,
    pub(in crate::host) pieces: u32,
    pub(in crate::host) at: u32,
    pub(in crate::host) compared: bool,
}

/// What [`Host::submit`] hands back for a submission it sent and did not
/// wait for.
pub(crate) struct Sent {
    /// Its number among the submissions started.
    pub(in crate::host) number: u64,
    pub(in crate::host) card: Option<CardPlan>,
    pub(in crate::host) back: Vec<Declared>,
    /// What was taken off it to be done on the card.
    pub(in crate::host) own: Option<card_steps::Taken>,
    /// Title-memory ranges written when its shader textures are copied back.
    pub(in crate::host) texture_back_ranges: Vec<(usize, usize)>,
    /// Its bottom-of-pipe writes.
    pub(in crate::host) writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Published ([`split_send`]): what the thread that sends it does.
    pub(in crate::host) handoff: Option<Box<Handoff>>,
}

/// What [`Host::submit`] took for copies in the card's memory, for
/// [`Host::card_record`].
pub(crate) struct CardTake<'a> {
    pub(in crate::host) declared: CardDeclared<'a>,
    pub(in crate::host) looked: CardLooked<'a>,
    pub(in crate::host) sent_as: u64,
    pub(in crate::host) dirty: Vec<(std::sync::Arc<crate::shadow::Shadow>, std::sync::Arc<Vec<(usize, usize)>>)>,
    pub(in crate::host) whole: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    pub(in crate::host) own: Option<send::Own>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CardBatchKey {
    pub(in crate::host) buf_gpu: u64,
    pub(in crate::host) before_gpu: u64,
    pub(in crate::host) skew: u32,
    pub(in crate::host) size: u32,
    pub(in crate::host) mode: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardBatchGroup {
    pub(in crate::host) key: CardBatchKey,
    pub(in crate::host) pieces: u64,
    pub(in crate::host) count: usize,
    pub(in crate::host) head: u32,
    pub(in crate::host) tail: u32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CardBatchNode {
    pub(in crate::host) idx: usize,
    pub(in crate::host) next: u32,
}

/// Groups compare-list range indices by [`CardBatchKey`] in O(N) amortized
/// time without per-group `Vec` allocations, preserving first-seen group order
/// and insertion order within each group.
#[derive(Default)]
pub(crate) struct CardBatcher {
    pub(in crate::host) groups: Vec<CardBatchGroup>,
    pub(in crate::host) nodes: Vec<CardBatchNode>,
    pub(in crate::host) index: std::collections::HashMap<CardBatchKey, usize, std::hash::BuildHasherDefault<AddressHash>>,
}

pub(crate) struct CardBatchIter<'a> {
    pub(in crate::host) nodes: &'a [CardBatchNode],
    pub(in crate::host) cur: u32,
}

#[derive(Default)]
pub(crate) struct CardRecordScratch {
    pub(in crate::host) ranges: Vec<(usize, usize)>,
    pub(in crate::host) prepared: Vec<PreparedCardRange>,
    pub(in crate::host) batcher: CardBatcher,
}

pub(crate) struct CardRecordScratchGuard(pub(crate) CardRecordScratch);

impl CardRecordScratchGuard {
    pub(crate) fn take() -> Self {
        let mut s = CARD_RECORD_SCRATCH.with(|c| c.take()).unwrap_or_default();
        s.ranges.clear();
        s.prepared.clear();
        s.batcher.clear();
        Self(s)
    }
}

/// A published submission ([`split_send`]), for [`sender`].
pub(crate) struct Handoff {
    /// Its number among the submissions started, and its fence value.
    pub(in crate::host) number: u64,
    pub(in crate::host) fence: u64,
    pub(in crate::host) lists: Vec<Option<ID3D12CommandList>>,
    pub(in crate::host) mappings: Option<crate::tilepool::Mappings>,
    /// Where each run's lists begin in `lists`, and the runs at which
    /// another part begins.
    pub(in crate::host) firsts: Vec<usize>,
    pub(in crate::host) parts: Vec<usize>,
    pub(in crate::host) take: Option<CardTake<'static>>,
    pub(in crate::host) flown: bool,
    pub(in crate::host) heaps: crate::descriptor::SyncedHeaps,
    /// The slots its steps on the card fill ([`off_line`]).
    pub(in crate::host) slots: Option<card_steps::Slots>,
}

/// A submission on the card that has not been waited for ([`late`]): its
/// host lists, taken from the title's (which it may reset meanwhile), and
/// what is to be done once it has run.
pub(crate) struct Flight {
    pub(in crate::host) number: u64,
    /// The value signalled on the host's fence behind it.
    pub(in crate::host) fence: u64,
    pub(in crate::host) lists: Vec<crate::list::Detached>,
    pub(in crate::host) order: Vec<usize>,
    pub(in crate::host) card: Option<CardPlan>,
    pub(in crate::host) back: Vec<Declared>,
    /// The list of ours that ran ahead of them ([`card_steps`]).
    pub(in crate::host) own: Option<card_steps::Taken>,
    pub(in crate::host) texture_back_ranges: Vec<(usize, usize)>,
}

pub(crate) struct Line {
    pub(in crate::host) line: Vec<Late>,
    /// The title memory the flights' shaders and texture readbacks may write
    /// (address, end), in order and joined.
    pub(in crate::host) written: Vec<(usize, usize)>,
    /// `written`, with big card copies' parts only where written lately
    /// ([`lazy::narrow`]; empty when that is off): what steps wait for.
    pub(in crate::host) narrow: Vec<(usize, usize)>,
    /// Host lists in the flights.
    pub(in crate::host) lists: usize,
    /// The value signalled on the host's fence behind the last flight.
    pub(in crate::host) target: u64,
    /// A settle has taken the line and is not done: a signal still goes
    /// behind it.
    pub(in crate::host) settling: bool,
    /// Something was settled away from a queue's own calls: the helper
    /// thread looks at what queues hold.
    pub(in crate::host) poke: bool,
    /// Host lists of settled flights, reset and given back outside the
    /// submission lock ([`land`]: a settle may run under a caller's own
    /// locks).
    pub(in crate::host) landed: Vec<(Vec<crate::list::Detached>, Vec<usize>)>,
    /// With [`relay`]: the bottom-of-pipe writes of the flights being
    /// landed (taken out of `line`, not done yet), for [`late_met`].
    pub(in crate::host) in_hand: Vec<(usize, crate::queue::Written, usize)>,
    /// With [`card_steps`]: what the flights being landed write.
    pub(in crate::host) landing: Vec<card_steps::Writer>,
    /// With [`relay`]: things of the line landed so far, and how many the
    /// landing under way took ([`settle_unlocked`]).
    pub(in crate::host) landed_items: u64,
    pub(in crate::host) taking: u64,
}

/// What the thread that lands flights fetches card copies' pieces with
/// ([`relay`]): a list, a fence and an event of its own (the host's are
/// behind the submission lock), and the memory the pieces come down to.
pub(crate) struct RelayFetch {
    pub(in crate::host) list: Prelude,
    /// With [`relay_copy`]: the card's copy queue, which `list` is for.
    pub(in crate::host) queue: Option<ID3D12CommandQueue>,
    pub(in crate::host) fence: ID3D12Fence,
    pub(in crate::host) event: HANDLE,
    /// The last value signalled on `fence`.
    pub(in crate::host) sent: u64,
    /// Buffer, mapping, bytes.
    pub(in crate::host) buffer: Option<(ID3D12Resource, usize, u64)>,
    /// Last time this capacity was needed, not merely read from.
    pub(in crate::host) buffer_large_at: u64,
    /// Pieces caught while a later flight was writing them.
    pub(in crate::host) suspects: torn::Suspects,
    /// What earlier fetches brought of flights not landed yet.
    pub(in crate::host) had: crate::land::Had,
}

/// [`relay`]: what shaders wrote to the declared ranges `back` of copies
/// in the PC's memory goes into title memory. As [`hand_back`], each byte
/// once, the pieces that differ found on several threads; but the merge is
/// `Shadow::relay_merge`, which does not write the copy, and the ranges
/// are not done with here (each flight's are, afterwards). In two steps:
/// what is to be looked through and what of it differs ([`RelayBack::look`],
/// which needs nothing that the fetch from the card's memory brings), and
/// the merge.
pub(crate) struct RelayBack {
    pub(in crate::host) work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    pub(in crate::host) found: Option<Vec<Vec<(usize, usize)>>>,
}

#[derive(Default)]
pub(crate) struct DeclaredScratch {
    pub(in crate::host) places: ByCopy<usize>,
    pub(in crate::host) seen: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
}

/// A hash for addresses of ours: the bits that tell them apart, spread. The
/// tables it serves are asked 40,000 times a frame, and hold no one's keys
/// but our own.
#[derive(Default)]
pub(crate) struct AddressHash(pub(crate) u64);

impl std::hash::Hasher for AddressHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_usize(usize::from(b));
        }
    }
    fn write_usize(&mut self, n: usize) {
        let h = (self.0.rotate_left(5) ^ n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = h ^ (h >> 32);
    }
    fn write_u64(&mut self, n: u64) {
        self.write_usize(n as usize);
    }
    fn write_u32(&mut self, n: u32) {
        self.write_usize(n as usize);
    }
}
