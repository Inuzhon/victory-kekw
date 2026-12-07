use super::*;

pub(crate) struct MappedBarrier<S> {
    pub(super) needed: std::sync::atomic::AtomicU64,
    pub(super) done: std::sync::atomic::AtomicU64,
    pub(super) state: Mutex<S>,
}

/// A queue of its own that new memory is waited for with ([`mapped`]).
pub(crate) struct Aside {
    pub(super) queue: ID3D12CommandQueue,
    pub(super) list: ID3D12CommandList,
    pub(super) fence: ID3D12Fence,
    pub(super) event: windows::Win32::Foundation::HANDLE,
    pub(super) value: u64,
    pub(super) _keep: (ID3D12CommandAllocator, [ID3D12Resource; 2]),
}

pub(crate) struct BuryPool {
    pub(super) queue: Mutex<std::collections::VecDeque<Vec<(u64, Retired)>>>,
    pub(super) ready: std::sync::Condvar,
}

/// What [`CARD_CLOCK_US`] is measured with.
pub(crate) struct CardClock {
    pub(super) fence: ID3D12Fence,
    /// Signals sent so far; and, while the card has reached the last of
    /// them, since when and what [`worked`] said then.
    pub(super) state: Mutex<(u64, Option<(std::time::Instant, u64)>)>,
    pub(super) sent: std::sync::Condvar,
}

/// What a list does with a depth texture that has a colour twin
/// ([`crate::resource::Twin`]). Lists are recorded on many threads and run
/// in submission order, so a list cannot know which side an earlier list
/// leaves behind: it notes which sides it uses as it finds them, and its
/// prelude copies one side into the other at submission if that side is
/// behind then. From its first use of a side on, the list knows.
pub(crate) struct TwinUse {
    /// The depth texture (the title resource's host copy) and its twin.
    pub(super) depth: std::sync::Arc<crate::resource::HostTexture>,
    pub(super) twin: std::sync::Arc<crate::resource::Twin>,
    /// The sides (depth texture, twin) the list uses as it finds them.
    pub(super) needs: [bool; 2],
    /// Whether each side lacks what the other was written last, where the
    /// list is now; `None`: as the list found it.
    pub(super) behind: [Option<bool>; 2],
    /// The draw or dispatch being prepared writes the twin.
    pub(super) writing: bool,
    /// The depth plane's twin holds what the plane lacks although the list
    /// copied the twins since: the plane's pass waits for the list's close.
    pub(super) late: bool,
}

pub(crate) struct PreludePlan {
    pub(super) syncs: Vec<(std::sync::Arc<crate::resource::HostTexture>, std::sync::Arc<crate::resource::Twin>, bool)>,
    pub(super) aliasing: Vec<D3D12_RESOURCE_BARRIER>,
    pub(super) to_copy: Vec<D3D12_RESOURCE_BARRIER>,
    pub(super) barriers: Vec<D3D12_RESOURCE_BARRIER>,
    pub(super) uploads: Vec<(crate::texture::PreludeUpload, bool)>,
    pub(super) detiles: Vec<std::sync::Arc<crate::texture::Staging>>,
    pub(super) _aliased: Vec<std::sync::Arc<crate::resource::HostTexture>>,
    pub(super) submission: u64,
}

pub(crate) struct PreludeJob {
    pub(super) list: *const HostList,
    pub(super) plan: PreludePlan,
}

pub(crate) struct PreludeSlots(pub(super) Vec<std::cell::UnsafeCell<Option<ID3D12CommandList>>>);

// SAFETY: each worker writes exclusively to its own index `i`.
unsafe impl Sync for PreludeSlots {}

/// Per kind of twin and depth format, the root signature and pipeline
/// made when first needed (`None` if the host refused).
pub(crate) struct PlanePass {
    pub(super) made: Mutex<Vec<(bool, i32, Option<PlanePipeline>)>>,
}

/// A slot of [`BUDGET_SLABS`]: its buffer (held, for the copy of the
/// card's notes into it), where in it, and the slot's mapped address. Given
/// back when dropped, behind the submissions running then.
pub(crate) struct BudgetSlot {
    pub(super) buffer: ID3D12Resource,
    pub(super) slab: usize,
    pub(super) offset: u64,
    pub(super) data: usize,
}

/// Gives a slot back when dropped ([`retire`] drops it once the
/// submissions running at its list's end have finished).
pub(crate) struct BudgetFree(pub(super) usize, pub(super) u64);

impl Drop for BudgetFree {
    fn drop(&mut self) {
        BUDGET_SLABS.lock().unwrap_or_else(|e| e.into_inner()).1.push((self.0, self.1));
    }
}

/// One in [`ALIVE`]`[0]` while it lives (a host list), and one in
/// [`LISTS`]`[3]` until it is first reset.
pub(crate) struct Counted {
    /// Not reset since it was made.
    pub(super) fresh: std::sync::atomic::AtomicBool,
}

/// A chunk of scratch/upload memory for lists: the buffer, its mapping, its
/// cached GPU virtual address, and whether it uses CPU write-back (`L0`) memory.
pub(crate) struct Chunk {
    pub(super) buffer: ID3D12Resource,
    pub(super) data: usize,
    pub(super) gpu: u64,
    pub(super) wb: bool,
}

/// Scratch chunks handed out front to back: the chunks (each with its
/// bytes), the one in use, the bytes used in it, and whether the chunks lie
/// in [`Host::shared_buffer`] memory instead of upload memory.
#[derive(Default)]
pub(crate) struct Scratch {
    pub(super) chunks: Vec<(Chunk, u64)>,
    pub(super) current: usize,
    pub(super) used: u64,
    pub(super) shared: bool,
}

/// Things of some sizes that nothing holds now, kept for whoever next asks
/// for one of the same size.
pub(crate) struct Spare<T> {
    pub(super) kept: Vec<(T, u64)>,
    pub(super) bytes: u64,
    /// The fewest bytes kept since the last [`Spare::trim`]: kept all that
    /// while and never asked for (memory stack by skornuta,
    /// skornuta/victory-memory-stack 57fb136, GPL-3.0).
    pub(super) low: u64,
}

pub(crate) struct CardShared {
    pub(super) root: ID3D12RootSignature,
    pub(super) pso: ID3D12PipelineState,
    /// Batched piece-table variant ([`CARD_COMPARE_BATCH`]): collapses many
    /// scattered spans of one copy into a single dispatch.
    pub(super) batch_root: ID3D12RootSignature,
    pub(super) batch_pso: ID3D12PipelineState,
    /// Persistent upload ring of `[piece, out_at_bytes]` job entries read by
    /// [`CARD_COMPARE_BATCH`] (buffer, mapping, bytes). A plan writes only
    /// the entries it took ([`take_card_jobs`]).
    pub(super) jobs: (ID3D12Resource, usize, u64),
    /// One dword per piece compared, odd where the piece differs: PC
    /// memory, mapped (buffer, mapping, bytes).
    pub(super) differs: (ID3D12Resource, usize, u64),
    /// Beside `differs`, the slot of [`CardShared::capture`] each piece went
    /// to ([`land_capture`]), and past them the plans' counters: PC memory,
    /// mapped.
    pub(super) slots: (ID3D12Resource, usize, u64),
    /// With [`land_capture`]: the pieces the compare found differing, as it
    /// found them (PC memory, mapped). Which slots plans hold is
    /// [`CardWork::ring`].
    pub(super) capture: Option<(ID3D12Resource, usize, u64)>,
}

/// What the host keeps for copies in the card's own memory
/// ([`crate::shadow::cards`]): three lists of ours and the compare.
pub(crate) struct CardWork {
    /// Before a submission's lists: what changed on the copies' CPU side
    /// goes to their card side. Those not in use: a plan takes one and
    /// gives it back when its submission has run (`Host::card_done`), so
    /// that submissions sent ahead ([`late`]) each have their own.
    pub(super) sync: Vec<Prelude>,
    /// After them, in the same submission: the compare of the declared
    /// ranges with their bytes from before. As `sync`.
    pub(super) check: Vec<Prelude>,
    /// After it ran: the pieces that differ come down.
    pub(super) fetch: Prelude,
    /// Entries of [`CardShared::jobs`] taken by plans still in flight
    /// ([`take_card_jobs`]).
    pub(super) jobs_taken: u32,
    /// Where the pieces that differ are fetched to: PC memory, mapped.
    pub(super) fetched: Option<(ID3D12Resource, usize, u64)>,
    /// Last time this capacity was needed, not merely read from.
    pub(super) fetched_large_at: u64,
    /// The dwords of `differs` taken by plans whose results were not read
    /// yet.
    pub(super) taken: u32,
    /// Plans made and not done with (`Host::card_done`).
    pub(super) out: u32,
    /// With [`land_capture`]: which slots of [`CardShared::capture`] plans
    /// hold.
    pub(super) ring: CaptureRing,
    /// The next of the plans' counters.
    pub(super) counter: u32,
}

/// A plan's slots of the capture: its counter (bytes into the slots
/// buffer), its first slot, how many.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Capture {
    pub(super) counter: u32,
    pub(super) base: u32,
    pub(super) limit: u32,
}

/// Which slots of the capture the plans out hold: runs, in the order the
/// plans were made, which is the order they are done with.
#[derive(Default)]
pub(crate) struct CaptureRing {
    pub(super) held: std::collections::VecDeque<(u32, u32)>,
    /// Where the next run starts.
    pub(super) head: u32,
}

/// One declared range of a copy in the card's memory, in a submission.
pub(crate) struct CardRange {
    pub(super) shadow: std::sync::Arc<crate::shadow::Shadow>,
    /// As declared (title addresses), for the statistics.
    pub(super) declared: (usize, usize),
    pub(super) span: crate::shadow::CardSpan,
    /// Its first piece's dword in the compare's results.
    pub(super) at: u32,
    /// Whether the card compares it; else every piece is fetched.
    pub(super) compared: bool,
    /// Looked at by `crate::picked`, and not declared: what is found changed
    /// there was written through a view nobody declared. Not landed.
    pub(super) picked: bool,
    /// Picked by [`lazy`]: compared and stored (mode 2), and what is found
    /// tells `lazy` which pieces were written lately.
    pub(super) lazy: bool,
}

/// What a submission does for copies in the card's memory.
pub(crate) struct CardPlan {
    pub(super) ranges: Vec<CardRange>,
    /// The compare, run after the submission's lists.
    pub(super) check: Option<ID3D12CommandList>,
    /// The copies whose card side was brought up to date, alive until the
    /// submission has run.
    pub(super) _synced: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    /// The lists of ours the plan recorded (whether the compare, the
    /// list), given back by `Host::card_done`.
    pub(super) lists: Vec<(bool, Prelude)>,
    /// With [`relay`]: the number of the send to copies in the card's memory
    /// that the submission ran behind ([`QUEUE_ORDER`]).
    pub(super) sent_as: u64,
    /// With [`upcheck`]: the look at what it sent up.
    pub(super) looks: Option<upcheck::Looks>,
    /// With [`send`]: the memory its sends come from.
    pub(super) sends: Option<send::Memory>,
    /// Per-shadow backups held until the GPU finishes a submission whose packed upload failed.
    pub(super) _fallback_uploads: Vec<ID3D12Resource>,
    /// Held through completion of the DIRECT commands consuming the copy.
    pub(super) upload_slot: Option<upq::Slot>,
    /// With [`land_capture`]: its slots of the capture, and the run of the
    /// ring they are (given back by `Host::card_done`).
    pub(super) capture: Option<(Capture, (u32, u32))>,
}

/// What a list does on the CPU when it is submitted: copies between host
/// memory regions (title buffers, upload buffers and buffer copies), and
/// the upload buffers its GPU commands read, kept until the list is reset.
#[derive(Default)]
pub(crate) struct Deferred {
    pub(super) framegen_camera: crate::streamline::fsr::camera::Recording,
    /// Destination, source, bytes.
    pub(super) copies: Vec<Step>,
    pub(super) uploads: Vec<ID3D12Resource>,
    /// Copy sources from [`HostList::upload`]'s pool: the buffer, its size
    /// class, whether it is a shared buffer. Given back to the pool when the
    /// list is reset.
    pub(super) pooled: Vec<(Chunk, u64, bool)>,
    /// Standalone upload footprints kept through this list's fence (movie planes).
    pub(super) plane_uploads: Vec<(Chunk, u64)>,
    /// Title textures whose upload the list's prelude records if the check at
    /// submission finds it due (`crate::texture::prelude_uploads`).
    pub(super) prelude_uploads: Vec<crate::texture::PreludeUpload>,
    /// Title textures whose staging buffer the list's prelude detiles on the
    /// card before the list copies from it (`crate::gpudetile`).
    pub(super) detiles: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// The bytes of `uploads` (counted in [`ALIVE`] while they are held).
    pub(super) upload_bytes: u64,
    /// Host objects the list's commands name (pipelines, root signatures,
    /// descriptor heaps): the title may release its objects before it
    /// submits the list.
    pub(super) kept: Vec<windows::core::IUnknown>,
    /// Frame generation snapshots cannot be reused while this list can write them.
    #[allow(dead_code)] // DLSS-only path
    pub(super) fg_snapshots: Vec<std::sync::Arc<crate::streamline::FgSnapshot>>,
    /// The pipelines and root signatures [`HostList::bind_pipeline`] kept, by address.
    pub(super) bound: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// Buffer ranges refreshed since the last title copy (host copy,
    /// address, bytes): refreshing them again would find the same bytes.
    pub(super) refreshed: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    /// Ranges declared written by shaders since the list last wrote title
    /// memory (host copy, address, bytes): declaring them again would
    /// change nothing.
    pub(super) gpu_written: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    /// Ranges declared written by shaders since the open batched clamp
    /// ([`HostList::batch_opened`]).
    pub(super) batch_writes: Option<crate::indirect::batch::WriteLog>,
    /// Scratch memory [`HostList::fill_scratch`] fills since the list last
    /// wrote title memory (source, bytes): its host address.
    pub(super) filled: std::collections::HashMap<(usize, usize), u64, std::hash::BuildHasherDefault<AddressHash>>,
    /// Scratch memory of constant views since the list last wrote title
    /// memory, with `VICTORY_CBV_ONCE=1` (source, bytes): the buffer, its
    /// GPU address, the CPU address of its fill, and whether more than one
    /// slot shows it ([`HostList::constants_held`]).
    pub(super) constants: std::collections::HashMap<(usize, usize), (ID3D12Resource, u64, usize, bool), std::hash::BuildHasherDefault<AddressHash>>,
    /// Textures whose contents the list brings up to date.
    pub(super) textures: std::collections::HashSet<usize>,
    /// Bottom-of-pipe writes, done once the list has run: address, what,
    /// bytes.
    pub(super) writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Textures read back (texture to buffer copies), done once the list
    /// has run: the host buffer the list copies the texels into, the title
    /// memory they go to, the bytes of a row, the rows, the title's row
    /// pitch.
    pub(super) backs: Vec<(crate::texback::ReadBack, usize, crate::resource::ReadbackRows)>,
    /// Title textures of the kinds copied back ([`crate::texback`]) that
    /// the list's shaders write, copied when the list closes.
    pub(super) back_wanted: Vec<crate::texback::Target>,
    /// Those copies, whose texels go to title memory once the list has run.
    pub(super) texture_backs: Vec<crate::texback::Back>,
    #[cfg(feature = "diagnostics")]
    pub(super) dlss_capture: Vec<crate::capture::dlss::Pair>,
    #[cfg(feature = "diagnostics")]
    pub(super) material_probes: Vec<crate::capture::material::Probe>,
    #[cfg(feature = "diagnostics")]
    pub(super) gbuffer_capture: Vec<crate::capture::dlss::GBufferSample>,
    #[cfg(feature = "diagnostics")]
    pub(super) gbuffer_depth: Option<crate::capture::dlss::DepthSample>,
    #[cfg(feature = "diagnostics")]
    pub(super) gbuffer_pre_resolve: Option<crate::capture::dlss::PreResolveSample>,
    #[cfg(feature = "diagnostics")]
    pub(super) gbuffer_pre_resolve_attempted: bool,
    #[cfg(feature = "diagnostics")]
    pub(super) gbuffer_cbv: Vec<crate::capture::dlss::CbvSample>,
    #[cfg(feature = "diagnostics")]
    pub(super) gbuffer_early_alias: bool,
    #[cfg(feature = "diagnostics")]
    pub(super) gbuffer_native_mesh_calls: u32,
    #[cfg(feature = "diagnostics")]
    pub(super) gbuffer_third_draw: Option<Box<crate::capture::dlss::ThirdDrawSample>>,
    /// Whether the indirect-work budget is zeroed for this recording (a
    /// step on the CPU, or in the list for the card's copy).
    pub(super) budget_zeroed: bool,
    /// The indirect scratch buffer (`HostList::indirect_args`, by its
    /// interface pointer) that a clamp in this recording left readable as
    /// indirect arguments; 0 if none. It stays readable until the next
    /// clamp into it ([`HostList::indirect_state`]).
    pub(super) indirect_readable: usize,
    /// Ranges `[dst, dst + len)` written on the GPU by `Step::Placed` in
    /// this recording, in order, with the destination host copy.
    pub(super) placed_written: Vec<(usize, usize, std::sync::Arc<crate::shadow::Shadow>)>,
    /// Current per-recording GPU buffer `(buffer, capacity, used)` for
    /// inline placed constant snapshots ([`place`]).
    pub(super) placed_cbv: Option<(ID3D12Resource, u64, u64)>,
    /// Device-local buffers of `HostList::between` left in `COPY_SOURCE` until
    /// `HostList::close` returns them to `COMMON`.
    pub(super) between_uavs: Vec<(ID3D12Resource, u64)>,
    /// Device-local scratch buffers already in `COMMON`, recycled on drop.
    pub(super) retired_uavs: Vec<(ID3D12Resource, u64)>,
    /// What of ours the list's commands use and that may be used again only
    /// once the list has run its last time: let go when it is reset
    /// ([`HostList::hold`]).
    pub(super) held: Vec<Box<dyn Send>>,
}

pub(crate) struct FlaggedSpan {
    pub(super) copy: usize,
    pub(super) id: u64,
    pub(super) first: u32,
    pub(super) pieces: u32,
    pub(super) at: u32,
    pub(super) compared: bool,
}

/// What [`Host::submit`] hands back for a submission it sent and did not
/// wait for.
pub(crate) struct Sent {
    /// Its number among the submissions started.
    pub(super) number: u64,
    pub(super) card: Option<CardPlan>,
    pub(super) back: Vec<Declared>,
    /// What was taken off it to be done on the card.
    pub(super) own: Option<card_steps::Taken>,
    /// Title-memory ranges written when its shader textures are copied back.
    pub(super) texture_back_ranges: Vec<(usize, usize)>,
    /// Its bottom-of-pipe writes.
    pub(super) writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Published ([`split_send`]): what the thread that sends it does.
    pub(super) handoff: Option<Box<Handoff>>,
}

/// What [`Host::submit`] took for copies in the card's memory, for
/// [`Host::card_record`].
pub(crate) struct CardTake<'a> {
    pub(super) declared: CardDeclared<'a>,
    pub(super) looked: CardLooked<'a>,
    pub(super) sent_as: u64,
    pub(super) dirty: Vec<(std::sync::Arc<crate::shadow::Shadow>, std::sync::Arc<Vec<(usize, usize)>>)>,
    pub(super) whole: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    pub(super) own: Option<send::Own>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CardBatchKey {
    pub(super) buf_gpu: u64,
    pub(super) before_gpu: u64,
    pub(super) skew: u32,
    pub(super) size: u32,
    pub(super) mode: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardBatchGroup {
    pub(super) key: CardBatchKey,
    pub(super) pieces: u64,
    pub(super) count: usize,
    pub(super) head: u32,
    pub(super) tail: u32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CardBatchNode {
    pub(super) idx: usize,
    pub(super) next: u32,
}

/// Groups compare-list range indices by [`CardBatchKey`] in O(N) amortized
/// time without per-group `Vec` allocations, preserving first-seen group order
/// and insertion order within each group.
#[derive(Default)]
pub(crate) struct CardBatcher {
    pub(super) groups: Vec<CardBatchGroup>,
    pub(super) nodes: Vec<CardBatchNode>,
    pub(super) index: std::collections::HashMap<CardBatchKey, usize, std::hash::BuildHasherDefault<AddressHash>>,
}

pub(crate) struct CardBatchIter<'a> {
    pub(super) nodes: &'a [CardBatchNode],
    pub(super) cur: u32,
}

#[derive(Default)]
pub(crate) struct CardRecordScratch {
    pub(super) ranges: Vec<(usize, usize)>,
    pub(super) prepared: Vec<PreparedCardRange>,
    pub(super) batcher: CardBatcher,
}

pub(crate) struct CardRecordScratchGuard(pub(super) CardRecordScratch);

impl CardRecordScratchGuard {
    pub(super) fn take() -> Self {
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
    pub(super) number: u64,
    pub(super) fence: u64,
    pub(super) lists: Vec<Option<ID3D12CommandList>>,
    pub(super) mappings: Option<crate::tilepool::Mappings>,
    /// Where each run's lists begin in `lists`, and the runs at which
    /// another part begins.
    pub(super) firsts: Vec<usize>,
    pub(super) parts: Vec<usize>,
    pub(super) take: Option<CardTake<'static>>,
    pub(super) flown: bool,
    pub(super) heaps: crate::descriptor::SyncedHeaps,
    /// The slots its steps on the card fill ([`off_line`]).
    pub(super) slots: Option<card_steps::Slots>,
}

/// A submission on the card that has not been waited for ([`late`]): its
/// host lists, taken from the title's (which it may reset meanwhile), and
/// what is to be done once it has run.
pub(crate) struct Flight {
    pub(super) number: u64,
    /// The value signalled on the host's fence behind it.
    pub(super) fence: u64,
    pub(super) lists: Vec<crate::list::Detached>,
    pub(super) order: Vec<usize>,
    pub(super) card: Option<CardPlan>,
    pub(super) back: Vec<Declared>,
    /// The list of ours that ran ahead of them ([`card_steps`]).
    pub(super) own: Option<card_steps::Taken>,
    pub(super) texture_back_ranges: Vec<(usize, usize)>,
}

pub(crate) struct Line {
    pub(super) line: Vec<Late>,
    /// The title memory the flights' shaders and texture readbacks may write
    /// (address, end), in order and joined.
    pub(super) written: Vec<(usize, usize)>,
    /// `written`, with big card copies' parts only where written lately
    /// ([`lazy::narrow`]; empty when that is off): what steps wait for.
    pub(super) narrow: Vec<(usize, usize)>,
    /// Host lists in the flights.
    pub(super) lists: usize,
    /// The value signalled on the host's fence behind the last flight.
    pub(super) target: u64,
    /// A settle has taken the line and is not done: a signal still goes
    /// behind it.
    pub(super) settling: bool,
    /// Something was settled away from a queue's own calls: the helper
    /// thread looks at what queues hold.
    pub(super) poke: bool,
    /// Host lists of settled flights, reset and given back outside the
    /// submission lock ([`land`]: a settle may run under a caller's own
    /// locks).
    pub(super) landed: Vec<(Vec<crate::list::Detached>, Vec<usize>)>,
    /// With [`relay`]: the bottom-of-pipe writes of the flights being
    /// landed (taken out of `line`, not done yet), for [`late_met`].
    pub(super) in_hand: Vec<(usize, crate::queue::Written, usize)>,
    /// With [`card_steps`]: what the flights being landed write.
    pub(super) landing: Vec<card_steps::Writer>,
    /// With [`relay`]: things of the line landed so far, and how many the
    /// landing under way took ([`settle_unlocked`]).
    pub(super) landed_items: u64,
    pub(super) taking: u64,
}

/// What the thread that lands flights fetches card copies' pieces with
/// ([`relay`]): a list, a fence and an event of its own (the host's are
/// behind the submission lock), and the memory the pieces come down to.
pub(crate) struct RelayFetch {
    pub(super) list: Prelude,
    /// With [`relay_copy`]: the card's copy queue, which `list` is for.
    pub(super) queue: Option<ID3D12CommandQueue>,
    pub(super) fence: ID3D12Fence,
    pub(super) event: HANDLE,
    /// The last value signalled on `fence`.
    pub(super) sent: u64,
    /// Buffer, mapping, bytes.
    pub(super) buffer: Option<(ID3D12Resource, usize, u64)>,
    /// Last time this capacity was needed, not merely read from.
    pub(super) buffer_large_at: u64,
    /// Pieces caught while a later flight was writing them.
    pub(super) suspects: torn::Suspects,
    /// What earlier fetches brought of flights not landed yet.
    pub(super) had: crate::land::Had,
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
    pub(super) work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    pub(super) found: Option<Vec<Vec<(usize, usize)>>>,
}

#[derive(Default)]
pub(crate) struct DeclaredScratch {
    pub(super) places: ByCopy<usize>,
    pub(super) seen: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
}

/// A hash for addresses of ours: the bits that tell them apart, spread. The
/// tables it serves are asked 40,000 times a frame, and hold no one's keys
/// but our own.
#[derive(Default)]
pub(crate) struct AddressHash(pub(super) u64);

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

/// Wall times in microseconds for the existing submission phases. Keep
/// only phases of at least 1 ms and report submissions of at least 10 ms.
pub(crate) struct SubmissionTiming {
    pub(super) start: Instant,
    pub(super) phase_start: Instant,
    pub(super) phase: &'static str,
    pub(super) lists: usize,
    pub(super) parts: usize,
    pub(super) phases: Vec<(&'static str, u64)>,
}

/// Counts into [`SPLIT`], or [`SEND_SPLIT`].
pub(crate) struct Split(pub(super) std::cell::Cell<std::time::Instant>, pub(super) &'static [std::sync::atomic::AtomicU64; 16]);

impl Split {

}

/// A submission's refreshes not done yet, merged per buffer copy into the
/// range that covers them: done before a step that writes title memory or
/// gives a range to shaders, and before the lists run.
///
/// Also the textures brought up to date in the submission so far: most
/// lists of a world submission sample the same textures, and a texture in
/// physical-page memory is hashed whole each time it is checked. Checked
/// once, it is checked again only after a step that writes title memory.
#[derive(Default)]
pub(crate) struct Batch {
    pub(super) refreshes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Where each copy (by address) is in `refreshes`: the list that makes
    /// the heap's buffers ready adds some 4,100 copies, and searching them
    /// for every refresh of a submission was tens of millions of
    /// comparisons a frame.
    pub(super) index: ByCopy<usize>,
    /// Staging buffers (by address) refreshed since the last title write,
    /// or due to be.
    pub(super) textures: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// Those due ([`Batch::refresh_textures`]).
    pub(super) due: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// What copies at their place in the submission's lists put into title
    /// memory ([`place`]): the host copy, the title address, the bytes.
    pub(super) placed: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>,
    /// Fills not done yet (destination, source, bytes): [`wide_fills`].
    pub(super) fills: Vec<(usize, usize, usize)>,
    /// One CPU copy waiting for the next step, so adjacent copies in this
    /// and the next list can be made by one `copy_mapped` call.
    pub(super) copy: Option<(usize, usize, usize)>,
    /// Fills that take a copy's bytes ([`place::forwards`]), and the bytes
    /// of those copies, by their place.
    pub(super) forwards: Vec<place::Forward>,
    pub(super) kept: Vec<((usize, usize), Vec<u8>)>,
    /// Copies (by address) brought up to date ahead of the steps, and the
    /// range (from, to) ([`Batch::refresh_ahead`]).
    pub(super) ahead: ByCopy<(usize, usize)>,
    /// Reusable snapshot of `watch`'s `ahead` ranges across flushes (zero alloc).
    pub(super) ahead_snap: Vec<(usize, usize)>,
    /// `ahead` holds everything the submission refreshes
    /// ([`Batch::refresh_front`]).
    pub(super) front: bool,
    /// Per copy the submission refreshes, the span of all its refreshes, in
    /// the order the copies first come ([`Batch::copy_spans`]); where each
    /// copy (by address) is in it.
    pub(super) spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    pub(super) spans_at: ByCopy<usize>,
    /// Room for the submission's one asking's ranges, and for
    /// [`Batch::refresh_front`]'s walk over the steps.
    pub(super) ranges: Vec<(usize, usize)>,
    pub(super) touches: Vec<Touch>,
    pub(super) front_at: ByCopy<usize>,
    pub(super) front_spans: Vec<(usize, usize, usize)>,
    /// Reusable `(span_idx, from, to)` work list for [`Batch::refresh_front`]
    /// (indexes [`Batch::spans`] so no `Arc<Shadow>` is cloned or dropped).
    pub(super) front_dirty: Vec<(usize, usize, usize)>,
    pub(super) front_given: Vec<u32>,
    pub(super) gpu_writes_seen: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    pub(super) declared: Vec<Declared>,
    pub(super) declared_at: ByCopy<usize>,
}

/// The swap chain and whether making or resizing it may be tried now: a
/// desktop can become presentable again, and DXGI calls during an outage
/// are throttled to one a second.
#[derive(Default)]
pub(crate) struct Presentation {
    pub(super) presenter: Option<Presenter>,
    pub(super) retry: SwapChainRetry,
}

#[derive(Default)]
pub(crate) struct SwapChainRetry {
    pub(super) next_attempt: Option<Instant>,
}

pub(crate) struct Presenter {
    pub(super) swap_chain: IDXGISwapChain3,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) format: DXGI_FORMAT,
    pub(super) copy: HostList,
    /// With presents sent ahead ([`late_free_present`]): a list for each
    /// present in the air, and the submission it last flew as (it is used
    /// again once that one has finished).
    pub(super) ahead: Vec<(HostList, u64)>,
    pub(super) hwnd: HWND,
    pub(super) meter: Meter,
    pub(super) composer: Option<crate::compose::Composer>,
    /// Draws a single packed-float plane into the FP16 swap chain
    /// (R11G11B10_FLOAT, R9G9B9E5); made at the first such present.
    pub(super) single: Option<crate::compose::Composer>,
    /// The numbers panel (F3), in every build.
    pub(super) panel: panel::Panel,
    pub(super) mods: victory_mods_hud::ModLayer,
    /// What the card does for frame generation, for the first seconds.
    pub(super) notice: panel::Notice,
    pub(super) advisor: panel::Advisor,
    /// The F1 settings menu.
    pub(super) menu: menu::Menu,
    /// The swap chain lets a frame be shown at once ([`tearing`]): its flags, kept for
    /// ResizeBuffers, which may not change them.
    pub(super) tearing: bool,
    /// Presents ask for that; off for the rest of the run once one such present is refused.
    pub(super) presents_tearing: bool,
    /// A refused present was logged.
    pub(super) present_refused: bool,
    /// The swap chain's own queue (`VICTORY_PRESENT_QUEUE=1`), if it was made on one.
    pub(super) own: Option<present_aside::Own>,
}

pub(crate) struct Meter {
    pub(super) frame_log: Option<frame_log::FrameLog>,
    pub(super) since: std::time::Instant,
    pub(super) frames: u32,
    #[cfg(feature = "diagnostics")]
    pub(super) copy_stats_frames: u64,
    /// Every presented frame's length since the last long `frame times` line (diagnostics: for
    /// the percentiles of `scripts\bench.ps1`), taken from [`Meter::intervals`].
    #[cfg(feature = "diagnostics")]
    pub(super) each: FrameTimes,
    pub(super) drawn: u64,
    pub(super) logged: std::time::Instant,
    /// Presents counted over the same reporting window as failed table binds.
    pub(super) table_slot_frames: u64,
    /// The last present counted, and the intervals between presents since
    /// the last frame-rate line, in ms: what the average hides (stutter).
    pub(super) last: std::time::Instant,
    pub(super) seen_present: bool,
    pub(super) trace_cursor: victory_trace::FrameCursor,
    pub(super) window: u64,
    pub(super) budget: pacing::Window,
    pub(super) samples: Option<Vec<u128>>,
    pub(super) intervals: Vec<f32>,
    /// The caption the window had, once read.
    pub(super) caption: Option<Vec<u16>>,
}

/// The length of each presented frame, in tenths of a millisecond (diagnostics builds):
/// the 5-second line has one second's average, the percentiles need every frame. Frames
/// the title presents, so with frame generation these are the rendered ones. Filled from the
/// intervals the meter measures for [`frame_times_line`], not by a clock of its own.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
pub(crate) struct FrameTimes {
    pub(super) since: Option<std::time::Instant>,
    pub(super) each: Vec<u32>,
    /// Frames past [`FrameTimes::MAX`], not kept.
    pub(super) lost: u64,
}

/// A visible top-level window of this process, as [`title_window`] finds it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Candidate {
    pub(super) hwnd: usize,
    /// Carries [`TITLE_HOOK`]: a window the title made.
    pub(super) hooked: bool,
    /// Its client area is not empty.
    pub(super) sized: bool,
}

pub(crate) struct DefragCounter {
    pub(super) gpu: ID3D12Resource,
    pub(super) upload: ID3D12Resource,
    pub(super) readback: ID3D12Resource,
    pub(super) va: u64,
    /// The zeroing copy has been recorded on some list.
    pub(super) armed: bool,
}


/// A retired object, dropped on whatever thread finishes the submission.
#[allow(dead_code)]
pub(crate) enum Retired {
    Any(Box<dyn std::any::Any>),
    /// What a descriptor slot showed: 20,000 a frame, without a box each.
    Resource(ID3D12Resource),
}

/// A host list's indirect-work budget in memory the CPU maps: a buffer of
/// its own (as without [`budget_pack`]), or a slot of a shared one.
pub(crate) enum Budget {
    Own(ID3D12Resource, usize),
    Packed(BudgetSlot),
}

/// One piece of submission-time work, in recorded order.
pub(crate) enum Step {
    /// A copy into title memory (destination, source, bytes): the title's
    /// buffer copies, which later refreshes must see.
    Copy(usize, usize, usize),
    /// A copy of title memory into the list's own upload memory, and how
    /// the card could bring the bytes instead.
    Fill(usize, usize, usize, Option<card_steps::FillTo>),
    /// Brings a range (address, bytes) of a buffer's host copy up to date:
    /// once per submission, whichever lists ask, until a `Copy` or `Run`
    /// intervenes.
    Refresh(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Work that may write title memory.
    Run(Box<dyn Fn() + Send>),
    /// Work that writes host memory only, and the title memory it reads
    /// (from, to; empty for none).
    Host(Box<dyn Fn() + Send>, (usize, usize)),
    /// Shaders write a range (address, bytes) of a buffer's host copy.
    GpuWrite(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Brings a texture's staging buffer up to date: once per submission,
    /// whichever lists sample it, until a `Copy` or `Run` intervenes.
    Texture(std::sync::Arc<crate::texture::Staging>),
    /// Reads a CPU-written linear movie plane into a per-list upload buffer.
    Plane((usize, usize), Box<dyn Fn() + Send>),
    /// A title buffer copy that the list does on the card ([`place`]): what
    /// is done on the CPU for it.
    Placed(place::Placed),
}

/// Declared ranges passed from [`Host::card_take`] to [`Host::card_record`].
/// When recording synchronously on the same thread ([`Host::card_before`]) and
/// no picked writes need merging, borrows directly from the caller's slice so
/// each submission avoids cloning every `(Arc<Shadow>, Vec<(usize, usize)>)`.
pub(crate) enum CardDeclared<'a> {
    Borrowed(&'a [Declared]),
    Owned(Vec<Declared>),
}

/// Look-only picked ranges passed from [`Host::card_take`] to
/// [`Host::card_record`].
pub(crate) enum CardLooked<'a> {
    Borrowed(&'a [crate::picked::Range]),
    Owned(Vec<crate::picked::Range>),
}

/// One thing in the line of what waits for the card, in order.
// A flight is far larger than the other variants; boxing it would add an
// allocation per flight on the submission path, so it stays inline.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Late {
    Run(Flight),
    /// A bottom-of-pipe write of the flight before it: address, what, bytes.
    Write(usize, crate::queue::Written, usize),
    /// A fence signalled behind the flights before it. The line holds a
    /// reference to the fence: the title may release it before the signal.
    Signal(crate::fence::FenceRef, u64),
}

/// What a step is to the copies' refreshes, for [`written_spans`].
pub(crate) enum Touch {
    /// A refresh of a copy (by address), from, to.
    Refresh(usize, usize, usize),
    /// The copy is given to shaders.
    Write(usize),
    /// Title memory is written. The callers stop their walk there instead
    /// (`refresh_ahead`); the tests of [`written_spans`] use it.
    #[cfg_attr(not(test), allow(dead_code))]
    Title,
    Nothing,
    /// Another part of the submission begins.
    Part,
}


/// A list's prelude: an allocator and a closed list.
pub(crate) type Prelude = (ID3D12CommandAllocator, ID3D12GraphicsCommandList);

/// A marker's text and the host range its command reads (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) type Note = (String, Option<(u64, u64)>);

pub(crate) type States = std::collections::HashMap<
    usize,
    (u32, u32, std::sync::Arc<crate::resource::HostTexture>),
>;

/// The pass's root signature and pipeline for one kind of twin and one
/// depth format.
pub(crate) type PlanePipeline = (ID3D12RootSignature, ID3D12PipelineState);

/// Per host copy, the ranges a submission's shaders may write, as declared
/// (address, end).
pub(crate) type Declared = (std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>);

pub(crate) type PreparedCardRange =
    (std::sync::Arc<crate::shadow::Shadow>, usize, usize, crate::shadow::CardSpan, bool, bool, bool);

/// Diagnostics: the waits for flights, by what waited, why it was not done
/// on the card ([`card_steps`]), its bytes, and the declared write it lies
/// in (start, bytes).
#[cfg(feature = "diagnostics")]
pub(crate) type Blamed = (&'static str, &'static str, usize, usize, usize);

/// Lists and the order they run in.
pub(crate) type Run<T> = (Vec<T>, Vec<usize>);

/// A table by a copy's address.
pub(crate) type ByCopy<T> = std::collections::HashMap<usize, T, std::hash::BuildHasherDefault<AddressHash>>;


/// Render target views live only until their command is recorded, so a
/// ring of host descriptors is enough.
pub(crate) const RTV_RING: u32 = 1024;

/// Host objects the title let go of while a submission may still use them
/// (a texture its descriptors name, a descriptor slot's old resource), by
/// the submission count they wait for. The title's descriptor writes and
/// releases reach the host at once, from its own threads, while the host
/// runs a submission: freeing there is a GPU page fault on the freed
/// texture (a device hang).
pub(crate) const RETIRED_SHARDS: usize = 16;

/// The entries kept.
pub(crate) const TRAIL_MOST: usize = 96;

/// How many of them are kept (64 KiB each; the system counts 256 KiB).
pub(crate) const BATCH_SPARES_KEPT: usize = 512;

/// The batches of clamped records in one scratch buffer
/// ([`HostList::batch_place`]).
pub(crate) const BATCHES: u32 = 8;

/// The most preludes [`PRELUDES`] keeps.
pub(crate) const PRELUDES_KEPT: usize = 256;

/// Timestamps per list (diagnostics); commands past them are not timed.
#[cfg(feature = "diagnostics")]
pub(crate) const STAMPS: u32 = 4096;

/// The pass that draws the twin of a depth plane into the plane: one
/// triangle over each mip of each slice, its pixel shader writing the
/// twin's texel as the depth, with the depth test "always" and no stencil
/// (the stencil plane is copied through a buffer and not touched here).
///
/// A 16-bit twin holds whole steps of 1/65535, and the depth written is
/// the step times the float nearest 1/65535 (0x37800080). That is how
/// The title's tiled lighting computes the depth of the
/// rectangles it then draws with the test "equal", one class of materials
/// a draw (all six of its vertex shaders multiply the class number by that
/// constant), so the pass and the draw give the host the same float, and
/// the host turns the same float into the same 24 bits. The step divided
/// by 65535 is another float for 512 of the 65,536 steps (none under 257),
/// and lands in another 24-bit step for 127 of them (none under 385).
pub(crate) const PLANE_CORNERS: &str = r#"
float4 corner(uint i : SV_VertexID) : SV_Position {
    return float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, 0.0, 1.0);
}
"#;

pub(crate) const PLANE_STEPS: &str = r#"
#define RS "DescriptorTable(SRV(t0), visibility = SHADER_VISIBILITY_PIXEL)"
Texture2DArray<uint> twin : register(t0);
[RootSignature(RS)]
float plane(float4 p : SV_Position) : SV_Depth {
    return float(twin.Load(int4(int2(p.xy), 0, 0))) * asfloat(0x37800080);
}
"#;

pub(crate) const PLANE_FLOATS: &str = r#"
#define RS "DescriptorTable(SRV(t0), visibility = SHADER_VISIBILITY_PIXEL)"
Texture2DArray<float> twin : register(t0);
[RootSignature(RS)]
float plane(float4 p : SV_Position) : SV_Depth {
    return twin.Load(int4(int2(p.xy), 0, 0));
}
"#;

/// The bytes of one budget, and of one buffer of [`BUDGET_SLABS`].
pub(crate) const BUDGET_SLOT: u64 = 256;

pub(crate) const BUDGET_SLAB: u64 = 64 << 10;

pub(crate) const SCRATCH_CHUNK: u64 = 4 << 20;

/// A list's first chunk when the chunks are shared ([`scratch_pool`]): most
/// lists put a few constants or a rectangle's corners there, and every
/// list that did took 4 MiB of the PC's memory for it.
pub(crate) const SCRATCH_FIRST: u64 = 256 << 10;

/// The most bytes of chunks kept while no list holds them.
pub(crate) const SPARE_MOST: u64 = 128 << 20;

/// The few bytes of chunks kept even when the PC's memory is short
/// ([`spare_trim_to`]).
pub(crate) const SPARE_FLOOR: u64 = 16 << 20;

/// The same with [`keep_freed`].
pub(crate) const SPARE_KEPT: u64 = 1 << 30;

/// The bytes of a slot of the capture: as `SLOT` in [`CARD_COMPARE`].
pub(crate) const CAPTURE_SLOT: u64 = 65600;

/// The plans' counters past the results in [`CardWork::slots`]: one each,
/// taken in turn (far more than plans are ever out at once).
pub(crate) const CAPTURE_COUNTERS: u32 = 4096;

/// The compare of a declared range of a copy in the card's memory with
/// its bytes from before, one group per 64 KiB piece (cut at multiples of
/// 64 KiB of title memory, as `Shadow::card_piece` cuts them): `differs`
/// gets a dword per piece, odd where a byte differs. The offsets are widened
/// to 16 bytes; buffers are multiples of 64 KiB, and a piece flagged for a
/// byte just outside the range costs a fetch that finds nothing.
///
/// A piece's 64 threads walk it side by side, each every 64th 16 bytes, and
/// one of them hashes their 64 hashes: 64 steps after one another. One thread
/// walked the piece before, 4,096 steps; the passes took 24.8 ms of a frame's
/// 82 on the card (capture replay1, 405 of them), most of it waiting for
/// those steps.
pub(crate) const CARD_COMPARE: &str = r#"
#define RS "RootConstants(num32BitConstants=9, b0), SRV(t0), UAV(u0), UAV(u1), UAV(u2), UAV(u3)"
// The bytes of a slot of `capture`: a piece as hashed, 64 KiB widened to 16 bytes at both ends.
#define SLOT 65600u
cbuffer Span : register(b0) {
    uint first;    // the first piece
    uint skew;     // where the copy starts in its piece 0
    uint size;     // the copy's buffer, in bytes (a multiple of 64 KiB)
    uint pieces;
    uint out_at;   // the first piece's dword in `differs`, in bytes
    uint compare;  // 0: the hashes are stored; else compared with those stored (2: and then stored;
                   // 4: and a piece found differing is captured)
    // With 4: the plan's counter in `slots` (bytes), its first slot of `capture`, and how many it has.
    uint cap_counter;
    uint cap_base;
    uint cap_limit;
};
ByteAddressBuffer now : register(t0);
// 16 bytes per piece of the copy: the hash of its bytes when they were
// last sent up (or hashed whole, the first time).
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
// With 4: beside each piece's dword of `differs`, the slot of `capture` it went to, plus one (0: none);
// past the results, the plans' counters.
RWByteAddressBuffer slots : register(u2);
// With 4: the pieces found differing, a slot each, from where the compare hashes them.
RWByteAddressBuffer capture : register(u3);
groupshared uint4 parts[64];
groupshared uint taken;
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint piece = first + id.x;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    // Eight loads at once: one after the other, each waits for memory.
    [loop]
    for (; at + 7168u < hi; at += 8192u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 1024u);
        uint4 v2 = now.Load4(at + 2048u);
        uint4 v3 = now.Load4(at + 3072u);
        uint4 v4 = now.Load4(at + 4096u);
        uint4 v5 = now.Load4(at + 5120u);
        uint4 v6 = now.Load4(at + 6144u);
        uint4 v7 = now.Load4(at + 7168u);
        h = (h ^ v0) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v1) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v2) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v3) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v4) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v5) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v6) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v7) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    [loop]
    for (; at < hi; at += 1024u) {
        h = (h ^ now.Load4(at)) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    parts[thread] = h;
    GroupMemoryBarrierWithGroupSync();
    if (thread == 0u) {
        h = parts[0];
        [loop]
        for (uint i = 1u; i < 64u; ++i) {
            h = (h ^ parts[i]) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
            h = h.yzwx ^ (h >> 15);
        }
        uint slot = 0u;
        if (compare != 0u) {
            // The flag, and above it 31 bits of the hash (`torn`).
            uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
            bool differ = any(h != hashes.Load4(piece * 16u));
            differs.Store(out_at + id.x * 4u, (folded << 1u) | (differ ? 1u : 0u));
            // With the copy-back on its own thread: the next compare of the
            // piece finds what is written from here on.
            if ((compare & 2u) != 0u) hashes.Store4(piece * 16u, h);
            // Captured: a slot of the plan's, while it has one.
            if ((compare & 4u) != 0u) {
                if (differ) {
                    uint n;
                    slots.InterlockedAdd(cap_counter, 1u, n);
                    if (n < cap_limit) slot = cap_base + n + 1u;
                }
                slots.Store(out_at + id.x * 4u, slot);
            }
        } else {
            hashes.Store4(piece * 16u, h);
        }
        taken = slot;
    }
    // (The same for the whole group: a constant.)
    if ((compare & 4u) == 0u) return;
    GroupMemoryBarrierWithGroupSync();
    uint slot = taken;
    if (slot == 0u) return;
    // The piece's bytes as hashed, each thread every 64th 16 bytes.
    uint to = (slot - 1u) * SLOT;
    [loop]
    for (uint a = lo + thread * 16u; a < hi; a += 1024u) {
        capture.Store4(to + (a - lo), now.Load4(a));
    }
}
"#;

/// Batched piece-table variant of [`CARD_COMPARE`]: instead of one `Dispatch`
/// per contiguous piece span, one dispatch processes an arbitrary list of
/// `(piece, out_at_bytes)` jobs for a `(copy, hashes, mode)` group. Produces
/// bit-identical hashes and `differs` dwords to [`CARD_COMPARE`].
pub(crate) const CARD_COMPARE_BATCH: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1)"
cbuffer Batch : register(b0) {
    uint skew;     // where the copy starts in its piece 0
    uint size;     // the copy's buffer, in bytes (a multiple of 64 KiB)
    uint job_base; // byte offset of the first uint2(piece, out_at_bytes) job in `jobs`
    uint compare;  // 0: store hashes; 1: compare; 2: compare and store
};
ByteAddressBuffer now : register(t0);
ByteAddressBuffer jobs : register(t1);
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[64];
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint2 job = jobs.Load2(job_base + id.x * 8u);
    uint piece = job.x;
    uint out_at = job.y;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    [loop]
    for (; at + 7168u < hi; at += 8192u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 1024u);
        uint4 v2 = now.Load4(at + 2048u);
        uint4 v3 = now.Load4(at + 3072u);
        uint4 v4 = now.Load4(at + 4096u);
        uint4 v5 = now.Load4(at + 5120u);
        uint4 v6 = now.Load4(at + 6144u);
        uint4 v7 = now.Load4(at + 7168u);
        h = (h ^ v0) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v1) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v2) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v3) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v4) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v5) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v6) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v7) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    [loop]
    for (; at < hi; at += 1024u) {
        h = (h ^ now.Load4(at)) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    parts[thread] = h;
    GroupMemoryBarrierWithGroupSync();
    if (thread != 0u) return;
    h = parts[0];
    [loop]
    for (uint i = 1u; i < 64u; ++i) {
        h = (h ^ parts[i]) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    if (compare != 0u) {
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        differs.Store(out_at, (folded << 1u) | (any(h != hashes.Load4(piece * 16u)) ? 1u : 0u));
        if (compare == 2u) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
"#;

pub(crate) const CARD_BATCH_NO_NEXT: u32 = u32::MAX;

pub(crate) const CARD_BATCH_LINEAR_LIMIT: usize = 8;

pub(crate) const CARD_RECORD_SCRATCH_CAP: usize = 4096;

/// Why flights were settled ([`LATE_STATS`]' places from 2 on).
pub(crate) const WHY_SYNC: usize = 2;

pub(crate) const WHY_CARD_DONE: usize = 3;

pub(crate) const WHY_VALUE: usize = 4;

pub(crate) const WHY_STALE: usize = 5;

pub(crate) const WHY_READ: usize = 6;

pub(crate) const WHY_RUN: usize = 7;

pub(crate) const WHY_MOST: usize = 8;

pub(crate) const WHY_WRITES: usize = 9;

pub(crate) const WHY_FENCE: usize = 10;

/// The kinds of read that make a submission wait for the card ([`READ_WAITED`]): the places
/// a `WHY_READ` settle can come from, in the order [`late_blocked`] tries them.
pub(crate) const READ_BUFFER_COPY: usize = 0;

pub(crate) const READ_COPY_PLACED: usize = 1;

pub(crate) const READ_FILL: usize = 2;

pub(crate) const READ_TEXTURE: usize = 3;

pub(crate) const READ_PLANE: usize = 4;

pub(crate) const READ_KINDS: [&str; 5] = [
    "a buffer copy's memory",
    "a buffer copy at its place",
    "a fill of upload memory",
    "a texture's memory",
    "a movie plane",
];

/// The number of back buffers in the swap chain.
///
/// 8 buffers prevent buffer starvation in DXGI flip-discard mode when
/// multi-frame generation (up to 6X) presents multiple synthesized frames per
/// engine frame.
pub const BUFFERS: u32 = 8;

/// The property our hook of the title's window procedure puts on the
/// windows the title makes (`TITLE_PROC` in `victory_hle::modules::lifecycle`).
pub(crate) const TITLE_HOOK: PCWSTR = w!("victory.wndproc");


pub(crate) static RETIRED: [Mutex<std::collections::VecDeque<(u64, Retired)>>; RETIRED_SHARDS] =
    [const { Mutex::new(std::collections::VecDeque::new()) }; RETIRED_SHARDS];

/// Submissions started and finished (waited for).
pub(crate) static STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) static FINISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// For tests (the memory bench, `membench`): the free physical RAM that
/// [`available_physical_ram`] and the pressure of [`crate::residency`] tell,
/// plus one; 0 (the default): the system's. What is kept by free RAM
/// (`ram_idle_ms`) is looked at with it.
#[cfg(test)]
pub(crate) static FREE_RAM_SAID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub(crate) static ASIDE: MappedBarrier<Option<Aside>> = MappedBarrier::new(None);

/// Times, microseconds, longest, and coalesced waiters of [`mapped`].
pub(crate) static MAPPED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Allocations [`hot`] gave the highest priority, and those the system refused.
pub(crate) static HOT: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The fence [`resident_soon`] asks with, and the device that asks.
pub(crate) static LATER: OnceLock<Option<(ID3D12Device3, ID3D12Fence)>> = OnceLock::new();

/// The last value asked for, and the last one [`settle`] waited for.
pub(crate) static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) static SETTLED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Asked, microseconds asking, settles that waited, microseconds of them
/// (with [`mapped`]), the longest, queue waits.
pub(crate) static LATER_STATS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Times, microseconds and the longest of [`resident`].
pub(crate) static RESIDENT: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Objects [`retire`] dropped at once (no submission was running) and
/// kept until a running submission finished, since the start.
pub(crate) static RETIREMENTS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// What the layer did to the host's objects lately, newest last (sweeps
/// that let host copies go, pipeline library calls, saves and trims): said
/// once when the host device is removed ([`log_removal_context`]), with
/// what the submitting thread and the pipeline workers were doing at that
/// moment. A device the driver removes "internally" names no command, and
/// the pass that happens to notice first names only the view it was at:
/// the three such losses of runs 72, 73 and 82 each came within 5 ms of a
/// pipeline library call that no line of the log tied to them.
/// `VICTORY_TRAIL=0`: nothing is kept and nothing is said.
pub(crate) static TRAIL: Mutex<std::collections::VecDeque<(u64, u32, String)>> = Mutex::new(std::collections::VecDeque::new());

/// What the submitting thread is doing (0 nothing: between submissions,
/// 1 preparing one, 2 waiting for the card to run it, 3 copying back what
/// it wrote), the lists of that submission, and since when ([`now_us`]).
pub(crate) static SUBMITTING: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Time spent in submissions since the last frame-rate line, in
/// microseconds: preparing them on the CPU (title memory copies, texture
/// detiling), then waiting for the GPU.
pub(crate) static SUBMISSION_US: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// After submissions: shader-written ranges compared and copied back into
/// title memory (microseconds, bytes that differed), since the last
/// frame-rate line.
pub(crate) static COPY_BACK: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// The card's clock, for the frame line of every run, in microseconds since
/// the last one: how long the card had nothing of ours queued; how much of
/// that while the thread that holds the submission lock was working (the
/// card idle behind us: preparing and copying back are done with the card
/// standing); and how long that thread stood waiting for the card.
///
/// Every send of lists to the queue is followed by a signal on a fence of
/// the clock's own ([`Host::card_sent`]). A thread of the clock waits for
/// the newest signal and notes the moment the card reached it with nothing
/// newer sent; the next send ends that idle stretch.
pub(crate) static CARD_CLOCK_US: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Of the thread that holds the submission lock: the microseconds it has
/// worked so far (preparing, copying back; not its waits for the card), and
/// since when it works now ([`now_us`] plus one; 0: it does not).
pub(crate) static WORKING: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Of the preparing: title memory copies (microseconds, bytes) and texture
/// refreshes (microseconds, bytes hashed), since the last frame-rate line.
pub(crate) static PREPARING: [std::sync::atomic::AtomicU64; 4] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Host buffers made since the start, as (count, bytes): in the upload heap
/// (staging, list scratch), shared with the processor (host copies of title
/// memory) and the graphics card's own (indirect arguments, twins' copies).
/// For the memory line: against what is alive, they show what was let go.
pub(crate) static MADE: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// What of that is alive now, for the memory line (`MADE` counts what was
/// ever made: 42,607 upload buffers, 77.9 GB, in five minutes of run 60,
/// and nothing said how many were alive): host lists; the lists' scratch
/// chunks and their bytes; of those, the chunks no list holds (kept for the
/// next list, [`Spare`]) and their bytes; chunks taken from those kept
/// instead of made, since the start; and the lists' other upload buffers
/// (texture data copied from buffers, scratch too big for a chunk) and
/// their bytes.
pub(crate) static ALIVE: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// About host lists, for the memory line: lists made by the host since the
/// start; preludes made (a list's second allocator and list, made when it
/// first needs one, [`lazy_prelude`]); and, in diagnostics builds, the
/// bytes the process's private memory grew by while lists were being made
/// (what a list costs: host objects with the driver's command memory; 631
/// lists were alive in run 65, each with a prelude it may never use).
/// Then the lists alive that were never reset since they were made: the
/// host sides of title lists the title made and has not used (a host list
/// cost 0.68 MB of private memory in run 69: 431 MB for the 632 the title
/// makes at its start).
pub(crate) static LISTS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the runtime does when the host GPU fails for good: report it like a
/// crash and end the run. The console has no such state, and carrying on
/// draws nothing at seconds per frame.
pub(crate) static ON_FAILURE: OnceLock<fn(&str) -> !> = OnceLock::new();

pub(crate) static HOST: OnceLock<Option<Host>> = OnceLock::new();

/// Scratch buffers of batched clamps that lists which have run gave back
/// ([`HostList::reset`]), in the common state, for the next list to batch.
pub(crate) static BATCH_SPARES: Mutex<Vec<ID3D12Resource>> = Mutex::new(Vec::new());

/// Preludes no list holds. Each host list kept its own from its first
/// submission that needed one until the list went: 1,140 alive in a
/// 25-minute run (leak3), beside 1,526 lists, each pair of an allocator and
/// a list costing the driver about 2.9 MB of the PC's memory at creation. A
/// prelude is used only while its list's submission runs, so a list takes
/// one then and gives it back at its reset; the lists in the air hold
/// theirs. `VICTORY_PRELUDE_POOL=0`: each list keeps its own, as before.
/// (Each with when its allocator was made, for [`allocator_trim`].)
pub(crate) static PRELUDES: Mutex<Vec<(Prelude, u64)>> = Mutex::new(Vec::new());

/// Preludes alive (held by a list or kept), for the memory line.
pub(crate) static PRELUDES_ALIVE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Since the last frame line: host lists left open ([`fresh_open`]), the
/// title's resets that found one so and did nothing to it, and those closed
/// after all (submitted again without a reset, or recorded into before it).
pub(crate) static FRESH_OPEN: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Since the start: host list allocators and prelude allocators taken anew
/// ([`allocator_trim`]).
pub(crate) static ALLOCATOR_TRIMS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The lists alive while device-removed data is on, by the number their name
/// ends in, with their marker texts and the pipelines they bind: a report made
/// on another thread than the one that submits has no lists of its own.
#[cfg(feature = "diagnostics")]
#[allow(clippy::type_complexity)]
pub(crate) static LIST_NOTES: Mutex<
    std::collections::BTreeMap<
        u32,
        (
            std::sync::Weak<Mutex<Vec<Note>>>,
            std::sync::Weak<Mutex<std::collections::BTreeSet<String>>>,
            std::sync::Weak<Mutex<indirects::Indirects>>,
        ),
    >,
> = Mutex::new(std::collections::BTreeMap::new());

/// Indirect mesh dispatches since the last frame line: the largest group
/// count a record asked for, and the groups asked in all (from the lists'
/// budget buffers, a run late).
pub(crate) static MESH_GROUPS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Indirect records that ran empty for want of their list's budget, and the
/// largest cost of one (told from 2^22 on), likewise.
pub(crate) static BUDGET_NOTES: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The packed budgets' buffers (buffer, mapping), and the free slots
/// (buffer by its place, offset), taken from the end.
#[allow(clippy::type_complexity)]
pub(crate) static BUDGET_SLABS: Mutex<(Vec<(ID3D12Resource, usize)>, Vec<(usize, u64)>)> = Mutex::new((Vec::new(), Vec::new()));

/// Scratch chunks no list holds: upload memory, then shared memory.
pub(crate) static SPARE: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());

pub(crate) static SPARE_SHARED: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());

/// Bytes of spare scratch chunks freed by the trim ([`allocator_trim`])
/// since the start.
pub(crate) static SPARE_TRIMMED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Copy sources of [`HostList::upload`] no list holds: upload buffers,
/// then shared buffers, by size class.
pub(crate) static UPLOAD_SPARE: [Mutex<Spare<Chunk>>; 2] = [const { Mutex::new(Spare::new()) }; 2];

/// Upload buffers made on the second try ([`make_or_free_and_retry`]).
pub(crate) static UPLOAD_RETRIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) static CARD_SHARED: OnceLock<CardShared> = OnceLock::new();

/// Since the last frame-rate line ([`land_capture`]): pieces merged from
/// the capture and their bytes; pieces found differing that a plan with
/// slots fetched instead (its slots ran out, or the range was not compared).
pub(crate) static CAPTURE_STATS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

pub(crate) static CARD_WORK: Mutex<Option<CardWork>> = Mutex::new(None);

/// Since the last frame-rate line, of our own passes over copies in the
/// card's memory: hash passes after ranges were sent up, the pieces they
/// hashed, and compare passes after the lists.
pub(crate) static CARD_PASSES: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Told when something joins [`LINE`], for the thread that lands flights
/// ([`relay`]); [`LINE_MOVED`] stays the word for the thread that looks at
/// what queues hold.
pub(crate) static RELAY_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// Told when flights have landed ([`relay`]): who waits for that looks
/// again.
pub(crate) static LINE_LANDED: std::sync::Condvar = std::sync::Condvar::new();

/// With [`relay`], the order of what we put on the queue: the number of
/// sends of changed ranges to copies in the card's memory so far
/// (`Host::card_before`). Held from the taking of the ranges until their
/// list is on the queue, and while a fetch of pieces goes to the queue: a
/// fetch sent with the count at N ran behind sends 1..N and ahead of every
/// later one.
pub(crate) static QUEUE_ORDER: Mutex<u64> = Mutex::new(0);

/// Since the last frame-rate line, of the thread that lands flights
/// ([`relay`]): landings, flights landed, microseconds it waited for the
/// card with nothing to land, microseconds it waited for fetches of card
/// copies' pieces, microseconds of landing in all.
pub(crate) static RELAY_STATS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Waits for landings given up with the line empty ([`relay_wait`]), since
/// the start.
pub(crate) static RELAY_IDLE_WAITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// With [`split_send`]: the submissions published and not taken by [`sender`]
/// yet, oldest first; how many were published, and how many sent.
pub(crate) static SENDS: Mutex<(std::collections::VecDeque<Box<Handoff>>, u64, u64)> =
    Mutex::new((std::collections::VecDeque::new(), 0, 0));

pub(crate) static SENDS_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// Since the last frame-rate line, of [`sender`]: submissions sent,
/// microseconds it worked, of them waiting for landings; microseconds other
/// submissions waited for it ([`wait_sent`]).
pub(crate) static SEND_STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Whether anything was ever published ([`publish`]); until then
/// [`wait_sent`] has nothing to wait for and does not take [`SENDS`], so a run
/// without `VICTORY_SUBMIT_SPLIT` never touches it.
pub(crate) static EVER_PUBLISHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) static LINE: Mutex<Line> = Mutex::new(Line {
    line: Vec::new(),
    written: Vec::new(),
    narrow: Vec::new(),
    lists: 0,
    target: 0,
    settling: false,
    poke: false,
    landed: Vec::new(),
    in_hand: Vec::new(),
    landing: Vec::new(),
    landed_items: 0,
    taking: 0,
});

/// Told when a flight joins [`LINE`] or it is poked.
pub(crate) static LINE_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// Since the last frame-rate line: submissions sent without a wait;
/// settles; settles by reason ([`WHY_SYNC`]..); flights settled;
/// microseconds settles waited for the card; value waits met by a flight's
/// bottom-of-pipe write; fence signals set behind flights.
/// Then: the settles for title memory read, by what read it (a buffer
/// copy, a fill of upload memory, a texture); page remaps that waited for
/// flights which may write the pages ([`land_before_remap`]); joined
/// submissions cut before a part that waits for flights ([`cut_waiting`]).
pub(crate) static LATE_STATS: [std::sync::atomic::AtomicU64; 20] = [const { std::sync::atomic::AtomicU64::new(0) }; 20];

/// Since the last frame-rate line: the microseconds settles waited for the
/// card, by why they settled (the `WHY_` places).
pub(crate) static LATE_WAITED: [std::sync::atomic::AtomicU64; 11] = [const { std::sync::atomic::AtomicU64::new(0) }; 11];

/// Since the last frame-rate line: microseconds of `title memory read` waits, by what was read.
///
/// `LATE_STATS[13..]` counts how often each kind blocks a submission —about once a frame —while the wait they cause
/// is 226-249 ms a frame, so the count says nothing about which kind owns the time. This does.
pub(crate) static READ_WAITED: [std::sync::atomic::AtomicU64; READ_KINDS.len()] =
    [const { std::sync::atomic::AtomicU64::new(0) }; READ_KINDS.len()];

/// How often and how long, and the address the last one read.
#[cfg(feature = "diagnostics")]
pub(crate) static BLAME: Mutex<Option<std::collections::HashMap<Blamed, (u64, u64, usize)>>> = Mutex::new(None);

/// Diagnostics: shader writes declared over a megabyte or more: the range
/// (from, to) and what declares it ([`wide_write`]): how often, and its
/// shaders.
#[cfg(feature = "diagnostics")]
pub(crate) static WIDE_WRITES: Mutex<Option<std::collections::HashMap<(usize, usize, usize), (u64, String)>>> = Mutex::new(None);

/// Since the last frame-rate line ([`send_free_first`]): submissions cut,
/// the lists sent in front, and all the lists of those submissions.
pub(crate) static FREE_FIRST: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Since the last frame-rate line: title buffer copies recorded, and those
/// that continue the one before ([`join_copies`]).
pub(crate) static COPIES_JOINED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the last frame-rate line, of the flushes among the steps with more
/// than a few refreshes ([`flush_sift`]): nanoseconds sifting out those
/// known to copy nothing, asking the write watch ahead, and the threads'
/// copies; and the ranges asked ahead.
pub(crate) static AMONG: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last frame-rate line, nanoseconds of the submitting thread's
/// preparing: the write-watch asking for a submission; the title's bytes put
/// in under flights' writes; the lists' steps, the refreshes among them; the
/// snapshots; what goes to copies in the card's memory; the lists sent; and
/// of the steps: the refreshes, and the copies and fills (those with the
/// refreshes a copy of title memory flushes). Of the asking, which ranges it
/// is of. Of the refreshes, those before ranges are given to shaders, one
/// copy at a time: nanoseconds, and how many. Ahead of all that: the wait for
/// the submission lock, the steps done on the card planned ([`card_steps`]),
/// the flights waited for, the heaps' records and what is swept; and, at the
/// end, the wait for the heaps' records. In every build: some forty clock
/// reads a submission, for the frame line's split of the submitting thread
/// ([`submit_split_line`]).
pub(crate) static SPLIT: [std::sync::atomic::AtomicU64; 16] = [const { std::sync::atomic::AtomicU64::new(0) }; 16];

/// [`SPLIT`]'s parts of a published submission done by the thread that sends
/// it ([`Host::send_published`]), apart from the submitting thread's: what
/// goes up to copies in the card's memory recorded (4), the wait for the
/// heaps' records with the slots after it (15), the lists sent (5).
pub(crate) static SEND_SPLIT: [std::sync::atomic::AtomicU64; 16] = [const { std::sync::atomic::AtomicU64::new(0) }; 16];

/// Since the last frame-rate line: flushes of refreshes, their refreshes,
/// those known to copy nothing, and those done on several threads.
pub(crate) static FLUSHES: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last frame-rate line, of the refreshes in front of submissions
/// ([`refresh_front`]): nanoseconds sifting out those known to copy nothing
/// (with few, or [`front_sift`]), asking the write watch ahead, and the
/// threads' copies; and the ranges asked ahead.
pub(crate) static FRONT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last frame-rate line, nanoseconds of the submitting thread
/// around its submissions ([`Host::send_late`]): after one is sent, its
/// flight noted in the line, what settled meanwhile and the landed lists
/// reset and given back.
pub(crate) static AFTER_SEND: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Since the last frame line, with [`heap_sync_first`]: submissions whose
/// round of the heaps' records was begun first, and those that began
/// another after a wait for flights.
pub(crate) static HEAP_SYNC_FIRST: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the last frame line, with `VICTORY_ASK_FIRST` (`crate::watch::first`):
/// submissions whose asking was begun beside their first steps; those that
/// made it again after flights were waited for or settled; and those that
/// asked for more where it was made before.
pub(crate) static ASKED_FIRST: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// The frame rate, shown in the window's caption every second and logged
/// every few seconds.
/// The frame rate the meter last counted, in tenths of a frame a second (0: none yet): for the
/// line at the top of the picture (`menu.rs`).
pub(crate) static METER_FPS_TENTHS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(crate) static DEFRAG_COUNTER: Mutex<Option<DefragCounter>> = Mutex::new(None);
