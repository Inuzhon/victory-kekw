use super::*;

/// What a copy in the card's memory ([`cards`]) has beside the buffer
/// shaders see.
pub(crate) struct Card {
    /// The CPU mirror owns the storage that `data` points into. Title memory
    /// is copied into it as into any copy, and what changed in it goes to
    /// the card's side before the next submission.
    pub(super) staging: CardCpu,
    /// What the card's side held when the submission's shaders started, as
    /// a hash of each 64 KiB piece ([`card_hash_bytes`]: 16 bytes a piece,
    /// not the bytes themselves), in the card's memory too, with its cached
    /// GPU virtual address: set once when shader writes are first declared
    /// for the copy, and compared with hashes of the card's side, on the card,
    /// after each submission that declares some.
    pub(super) before: std::sync::OnceLock<(ID3D12Resource, u64)>,
    /// Serializes one-time creation of `before` in [`Shadow::card_make_before`].
    pub(super) before_lock: Mutex<()>,
    /// Offsets of the copy whose bytes changed on the CPU's side and have
    /// not gone to the card's side yet.
    pub(super) dirty: Mutex<Vec<(usize, usize)>>,
    /// With [`relay`]: the offsets that went from `dirty` to the card's
    /// side, each with the number of the send that took it
    /// ([`card_dirty`]), kept until a fetch sent after it has been merged.
    /// Locked inside `dirty`'s lock.
    pub(super) sent: Mutex<SentRuns>,
    /// Whether something was put into `dirty` since it was last taken.
    pub(super) touched: std::sync::atomic::AtomicBool,
    /// The copy itself, set once it is in an `Arc` ([`carded`]): put on
    /// [`TOUCHED`] when `touched` is set.
    pub(super) me: std::sync::OnceLock<std::sync::Weak<Shadow>>,
    /// The buffers' bytes (the title buffer's, rounded up to 64 KiB).
    pub(super) size: u64,
    /// The ledger charged by the allocator for this GPU-visible side.
    pub(super) counted: Option<&'static AtomicU64>,
}

/// A declared range of a copy in the card's memory, as the compare on the
/// card takes it: its offsets in the copy, its first 64 KiB piece (pieces
/// are cut at multiples of 64 KiB of title memory; piece 0 holds offset
/// 0), how many pieces hold it, and where the copy starts in piece 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardSpan {
    pub(crate) from: u32,
    pub(crate) to: u32,
    pub(crate) first: u32,
    pub(crate) pieces: u32,
    pub(crate) skew: u32,
}

/// With [`relay`]: how many submissions that are not copied back yet
/// declared each range shaders may be writing (range, count, the last
/// submission that declared it).
///
/// Without it a range declared by two flights was one entry, and the end
/// of the first flight's copy-back removed it while the second was still
/// writing: the next refresh would have put title bytes over what the
/// second flight's shaders were writing.
#[derive(Default)]
pub(crate) struct Flights(pub(super) std::collections::HashMap<(usize, usize), (u32, u64)>);

impl Flights {

}

pub(crate) struct IdleSnapshot {
    pub(super) bytes: Vec<u8>,
    pub(super) returned_ms: u64,
}

pub(crate) struct SnapshotPool {
    pub(super) idle: Vec<IdleSnapshot>,
    pub(super) critical: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct ScopedWork(pub(super) *const (dyn Fn(usize, usize) + Sync));

// SAFETY: `wide_each_scoped` keeps the borrowed closure alive until every
// helper has left `help_scoped` (`running == 0`) and `work` is `None`.
unsafe impl Send for ScopedWork {}

pub(crate) struct ScopedTask {
    pub(super) work: ScopedWork,
    pub(super) len: usize,
    pub(super) grain: usize,
    pub(super) chunks: usize,
    pub(super) panicked: bool,
}

pub(crate) struct WorkQueue {
    pub(super) jobs: std::collections::VecDeque<Job>,
    pub(super) scoped: Option<ScopedTask>,
    pub(super) scoped_waiting: bool,
}

/// Threads kept for [`wide`]: what they are to do, and the word that there
/// is something.
pub(crate) struct Workers {
    pub(super) queue: Mutex<WorkQueue>,
    pub(super) more: std::sync::Condvar,
    pub(super) idle: std::sync::Condvar,
    /// How many queued `Job`s there are, for [`spin`].
    pub(super) there: std::sync::atomic::AtomicUsize,
    /// Unclaimed chunks of the active scoped task (> 0 while work remains).
    pub(super) scoped_rem: std::sync::atomic::AtomicIsize,
    /// Helpers currently executing the active scoped task.
    pub(super) scoped_running: AtomicUsize,
    /// How many [`Hot`] stand: while one does, an idle helper waits awake
    /// ([`passes_hot_us`]).
    pub(super) hot: AtomicUsize,
    /// [`now_us`] of the last job begun or ended, or of the last [`hot`].
    pub(super) busy_at: AtomicU64,
}

/// While held, the helpers of [`wide`] are kept awake ([`passes_hot_us`]).
pub(crate) struct Hot(pub(super) bool);

impl Drop for Hot {
    fn drop(&mut self) {
        if self.0 {
            workers().hot.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Copies going on on the kept threads while this one does other work.
/// Dropping it waits for them, this thread taking jobs off the queue
/// meanwhile.
pub(crate) struct Beside(pub(super) Option<Left>);

impl Beside {
}

pub(crate) struct Entry {
    pub(super) end: u64,
    pub(super) shadow: Option<Arc<Shadow>>,
}

/// A split XMem reservation for the title's 32-bit graphics heap, and the
/// device-local copy of the largest registered buffer inside it. Smaller
/// buffers share this copy at their original offsets. Inspired by LARP's
/// `heap_buffer` and `fed_for` (gamingwithhomie/larp cf5e530, GPL-3.0-or-later).
pub(crate) struct GraphicsHeap {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) attempted: bool,
    pub(super) shadow: Option<Arc<Shadow>>,
}

pub(crate) struct Buffers {
    pub(super) map: BTreeMap<(u64, usize), Entry>,
    /// Live registration count per buffer size, keeping `max_size()` exact
    /// in O(log n) across inserts, in-place replacements, and removals.
    pub(super) sizes: BTreeMap<u64, usize>,
    pub(super) graphics: Option<GraphicsHeap>,
}

/// An evicted buffer waiting for both frame lag and GPU submission retirement
/// before re-entering the ready pool.
pub(crate) struct Quarantined<B> {
    pub(super) evicted_frame: u64,
    pub(super) retired_sub: u64,
    pub(super) bucket: u64,
    pub(super) item: B,
}

/// Quarantined and ready-to-reuse buffers for [`exact`], bounded by a byte
/// budget across both stages.
pub(crate) struct ExactPool<B> {
    pub(super) quarantine: std::collections::VecDeque<Quarantined<B>>,
    pub(super) ready: BTreeMap<u64, Vec<B>>,
    pub(super) bytes: u64,
}

/// Persistently mapped host buffer held inside [`ExactPool`].
pub(crate) struct RecycledBuffer {
    pub(super) buffer: ID3D12Resource,
    /// Persistent CPU write-back mapping of `buffer`, valid while `buffer` lives.
    pub(super) data: usize,
    /// Upper bound of bytes previously touched in this buffer (`<= bucket`),
    /// zeroed before the buffer is handed out for a new view.
    pub(super) dirty_len: u64,
}

/// Resets `pruning` to `false` even if a sweep unwinds.
pub(crate) struct PruneGuard<'a>(pub(super) &'a std::sync::atomic::AtomicBool);

impl Drop for PruneGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Tuning knobs for an [`ExactStore`] lookup.
#[derive(Clone, Copy)]
pub(crate) struct ExactPolicy {
    pub(super) many: usize,
    pub(super) pool_limit: u64,
    pub(super) count_global: bool,
}

/// Lock-stratified cache and quarantined buffer pool for [`exact`]:
/// - Read hits take only `map.read()` (no serialization across list threads).
/// - `map` and `pool` are never held simultaneously (deadlock-free).
/// - D3D12 buffer creation (`shared_buffer`) and overflow retirement run
///   outside every lock.
/// - GPU retirement watermarks are sampled after evicting entries from `map`,
///   so submissions started before eviction cannot race past quarantine.
pub(crate) struct ExactStore {
    pub(super) map: RwLock<BTreeMap<(u64, u64), (Arc<Shadow>, AtomicU64)>>,
    pub(super) pool: Mutex<ExactPool<RecycledBuffer>>,
    pub(super) count: std::sync::atomic::AtomicUsize,
    pub(super) tick: AtomicU64,
    pub(super) next_prune: AtomicU64,
    pub(super) pruning: std::sync::atomic::AtomicBool,
    /// `[asked, newly_allocated, recycled_from_pool]` since the last frame line.
    pub(super) stats: [AtomicU64; 3],
}


/// From crossducking/RAZDA4A-XEN 76b58130 via vix0e0e/VIctory-LITE e66dcc25
/// and advantyx/VIctyx 7f5497c8. The GPU reads the submission's snapshot, so a two-sided
/// shadow's CPU mirror can use pageable process memory. Single-sided buffers
/// and the upload checker still need a D3D12 resource.
pub(crate) enum CardCpu {
    Shared(ID3D12Resource),
    Private { address: usize, size: u64 },
    File { _storage: crate::fileback::MappedStorage, size: u64 },
}

/// Host backing for a root constant buffer view at a title address.
pub(crate) enum RootCbv {
    /// A host copy (registered title buffer, or an existing loose window for a
    /// 256-byte-aligned loose address) covering the view.
    Shadow(Arc<Shadow>),
    /// An unaligned loose address (outside registered title buffers and not
    /// 256-byte aligned): every loose window starts on a `>= 64 KiB` boundary
    /// with a 64 KiB-aligned GPU VA, so no loose window can yield a
    /// 256-byte-aligned GPU VA. The caller copies the given byte count
    /// (`<= ROOT_CBV_LEN`, matching the remaining length to the end of the
    /// unsized loose window that would otherwise have been allocated, including
    /// when `VICTORY_WINDOW_REACH_KB=0`) directly to scratch without allocating
    /// a loose window.
    Scratch(u64),
}

/// Result of looking up `[address, address + len.max(1))` in [`BUFFERS`] only.
pub(crate) enum BufferHit {
    Found(Option<Arc<Shadow>>),
    Miss,
}


pub(crate) type CardSide = (ID3D12Resource, Option<&'static AtomicU64>);
pub(crate) type CountedMirror = (CardCpu, Option<&'static AtomicU64>);

pub(crate) type DirtyRanges = Arc<Vec<(usize, usize)>>;

pub(crate) type Job = Box<dyn FnOnce() + Send>;

/// Jobs left of those [`queued`] put on the kept threads' queue: under the
/// lock, the count waited on, and the same count read without it.
pub(crate) type Left = (Arc<(Mutex<usize>, std::sync::Condvar)>, Arc<std::sync::atomic::AtomicUsize>);

/// An ask (address, bytes), the count of changes it was answered at, and the
/// registered copy, or `None` when no registered buffer covered the range.
pub(crate) type Found = (u64, u64, u64, Option<std::sync::Weak<Shadow>>);


/// Number of page-stripes for [`Shadow::merging`]. Must be a power of two <= 64.
pub(crate) const MERGE_STRIPES: usize = 64;

/// The card's own budget from which a host that is neither of the small ones
/// puts windows in card memory the CPU maps by itself: 16 GB cards (an RTX
/// 5080 reports 15,209 MB), not 12 or 8 GB ones, whose render targets,
/// texture floor and card copies arrive after the windows and need the room.
pub(crate) const WINDOW_MAPPED_BIG_CARD: u64 = 14 << 30;

/// Most windows [`card_late_windows`] moves at one submission: each is a
/// buffer made on the card, and its window copied again and sent up whole.
pub(crate) const LATE_AT_ONCE: usize = 8;

/// Keep a small warm set even after it ages out. Recently returned buffers
/// get three seconds to be reused between the roughly once-a-second sweeps.
pub(crate) const SNAPSHOT_WARM_BYTES: usize = 64 << 20;

pub(crate) const SNAPSHOT_IDLE_MS: u64 = 3_000;

pub(crate) const NOT_WATCHED: u8 = 2;

/// Watched, not by the kernel but by the guards, when last asked about.
pub(crate) const GUARDED: u8 = 3;

// Fixed-size equality compiles to two SIMD comparisons on Windows x64.
// Only the first or last unequal chunk needs a byte-wise search.
pub(crate) const DIFF_CHUNK: usize = 32;

/// The unit shader writes are looked for and put back in.
pub(crate) const PIECE: usize = 64 << 10;

/// About this many bytes to a piece of work for [`wide`].
pub(crate) const WIDE_JOB: usize = 1 << 20;

/// The kernel's page.
pub(crate) const KERNEL_PAGE: usize = 4096;

/// Slots of a copy's memo ([`range_memo`]): 64 of 24 bytes, some 7 MB for
/// the 4,565 host copies of the drive.
pub(crate) const MEMO_SLOTS: usize = 64;

/// Answers a thread remembers.
pub(crate) const FOUND_MOST: usize = 1024;

/// Maximum bytes bound by a root constant buffer view (D3D12 CBV limit).
pub(crate) const ROOT_CBV_LEN: u64 = 1 << 16;

/// Exposed window cell size (`4 MiB`) for isolated test address layout.
#[cfg(test)]
pub(crate) const TEST_WINDOW: u64 = WINDOW;

/// Titles also use memory outside any buffer object as GPU memory (
/// the title's interface vertices, from its own allocator). Such memory
/// gets copies of the aligned windows it touches.
/// A window nothing names any more is let go ([`let_go_idle`]).
/// shortcut: a window is 4 MiB however little of it is read (the memory
/// line says how much was ever asked for, and how much was ever copied);
/// [`window`] cuts the windows of asks that give a length on a finer grid.
pub(crate) const WINDOW: u64 = 4 << 20;

/// Tails begin on multiples of this. A longer tail is a new host buffer,
/// filled from title memory from its first byte to its last: begun on the
/// 64 KiB page of each ask, a cell whose asks came from the top down made
/// up to 63 of them, one after the other (part of run 71's copies). On
/// this step it is 15 at most, and a tail holds up to 192 KiB it did not
/// need.
pub(crate) const TAIL_STEP: u64 = 256 << 10;

/// The steps a growing window's ends lie on: each step it grows by is a new
/// host buffer filled again, so not the 64 KiB page.
pub(crate) const GROW_STEP: u64 = TAIL_STEP;

/// Minimum bucket size for recycled [`exact`] buffers: D3D12 committed
/// resources already align to 64 KiB in virtual and physical memory, so
/// rounding small views up lets all views up to 64 KiB share one bucket at no
/// extra RAM cost.
pub(crate) const EXACT_MIN_ALLOC: u64 = 64 << 10;

/// Largest view length [`exact`] accepts.
pub(crate) const EXACT_MOST: u64 = 64 << 20;

/// Cached exact views before throttled pruning begins.
pub(crate) const EXACT_MANY: usize = 256;

/// Frames an unreferenced exact view stays cached before moving to quarantine.
pub(crate) const EXACT_IDLE_FRAMES: u64 = 2;

/// Additional frames an evicted exact buffer stays in quarantine before reuse
/// (on top of waiting for all GPU submissions started or queued at eviction).
pub(crate) const EXACT_QUARANTINE_FRAMES: u64 = 2;


pub(crate) static PRIVATE_CPU_BYTES: AtomicU64 = AtomicU64::new(0);

pub(crate) static FILE_CPU_BYTES: AtomicU64 = AtomicU64::new(0);

pub(crate) static CPU_MIRROR_FILES: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Bytes alive of title buffers' card sides, and of the "before" twins.
/// With the legacy quota the first counter includes the second system-memory sides.
pub(crate) static CARD_BYTES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// System-memory sides kept for submission isolation (VICTORY_CARD_ALL).
/// They consume system memory and must not consume the local title buffer quota.
pub(crate) static SYSTEM_CARD_BYTES: AtomicU64 = AtomicU64::new(0);

/// Title buffers big enough for a copy in the card's memory that were
/// turned down for want of room, since the start, and their bytes: their
/// copies stay in the PC's memory for as long as the title keeps the
/// buffers, so no room is kept for them any more.
pub(crate) static CARD_REFUSED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The copies in the card's memory.
pub(crate) static CARDED: Mutex<Vec<std::sync::Weak<Shadow>>> = Mutex::new(Vec::new());

/// The copies in the card's memory whose `touched` was set since
/// [`card_dirty`] last took them (a copy may be on it twice). Before, each
/// submission looked at every copy (some 3,900 in the first gameplay area,
/// about 28 submissions a frame) to find the few dozen with changes.
pub(crate) static TOUCHED: Mutex<Vec<std::sync::Weak<Shadow>>> = Mutex::new(Vec::new());

/// Since the last frame line: bytes copied to card sides and the ranges
/// they were; pieces compared on the card, pieces fetched and their
/// bytes; the waits for the card the fetches added and their microseconds.
pub(crate) static CARD_STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Bytes alive of windows' card sides ([`window_card_most`]).
pub(crate) static WINDOW_CARD_BYTES: AtomicU64 = AtomicU64::new(0);

/// Bytes alive of the card sides of ray-tracing arenas of title memory by address
/// ([`by_address`]), held to their own most, not to [`window_card_most`]: they once were added to
/// [`WINDOW_CARD_BYTES`] and took the windows' room.
pub(crate) static ARENA_CARD_BYTES: AtomicU64 = AtomicU64::new(0);

/// Bytes alive of arenas whose card side is in the PC's memory instead.
pub(crate) static ARENA_SPILLED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Bytes alive of windows in card memory the CPU maps.
pub(crate) static WINDOW_MAPPED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Windows turned away from the card's memory since the start, by its budget
/// or by [`window_card_most`]: copies and bytes.
pub(crate) static WINDOW_ROOM_REFUSED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The submission being prepared (its number among those started): what
/// [`Shadow::writing`] counts a declared range for ([`Flights`]).
pub(crate) static PREPARED: AtomicU64 = AtomicU64::new(0);

/// With [`relay`]: the number of the last send of changed ranges to the
/// card (`crate::host`'s order of the queue) that every fetch still to be
/// merged came after. Notes of sends up to it are of no use any more.
pub(crate) static RELAY_FETCHED: AtomicU64 = AtomicU64::new(0);

/// Snapshot memory kept for reuse (already touched, so no page faults).
pub(crate) static POOL: Mutex<SnapshotPool> = Mutex::new(SnapshotPool {
    idle: Vec::new(),
    critical: false,
});

pub(crate) static HOT_US: AtomicU64 = AtomicU64::new(u64::MAX);

/// With [`wide_back`]: the snapshots noted while a submission is prepared
/// (from, to, bytes), taken by [`take_snapshots`].
pub(crate) static SNAPS: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());

/// Since the last frame-rate line, of the shader-written ranges looked for
/// on the CPU (copies not in the card's memory): bytes snapshotted in
/// windows outside buffers and in title buffers' copies; bytes compared in
/// windows, in buffers' copies, and of those in copies of 1 MiB or more;
/// ranges compared in windows and in buffers' copies.
pub(crate) static BACK_CLASS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Since the last frame-rate line, of [`Shadow::merge_under_writes`]: pages
/// compared, changed runs put in, and their bytes.
pub(crate) static MERGED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Why [`Shadow::merge_under_writes`] last left the caller to wait.
pub(crate) static STALE_WHY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) static TAKE_BLOCKS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Since the last frame-rate line, what the memo saved ([`range_memo`]):
/// refreshes found to copy nothing only by it, their bytes (each would have
/// been read whole), and bytes of refreshes that did copy something that it
/// kept from being read again.
pub(crate) static MEMO_SAVED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Since the last frame-rate line: bytes found to be a landing's alone, and
/// bytes a landing was noted in that were the title's too.
pub(crate) static ECHO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The protection the title last asked for each range of its memory, as
/// non-overlapping `start -> (end, protection)` ([`title_memory_protection`]).
pub(crate) static PROTECTIONS: RwLock<std::collections::BTreeMap<u64, (u64, u32)>> =
    RwLock::new(std::collections::BTreeMap::new());

/// Shader-written bytes per memory class since the last frame-rate line:
/// [0] declared, [1] given to the copy-back, [2] left on the card by
/// [`unified_back`].
pub(crate) static CLASS_BYTES: [[AtomicU64; mem_class::COUNT]; 3] =
    [const { [const { AtomicU64::new(0) }; mem_class::COUNT] }; 3];

/// Bytes declared written that the class rule would have left on the card
/// but another copy holds, so they were copied back ([`unified_pieces`]).
pub(crate) static ALIASED_BACK: AtomicU64 = AtomicU64::new(0);

/// Title memory the title asked for write-combined (the console's 0x400
/// protection bit), as `[start, end)` ([`title_memory_write_combined`]).
pub(crate) static WRITE_COMBINED: RwLock<Vec<(u64, u64)>> = RwLock::new(Vec::new());

/// Title memory the title asked for with read-only GPU page protection
/// (`PAGE_GRAPHICS_READONLY` / `PAGE_GRAPHICS_EXECUTE` /
/// `PAGE_GRAPHICS_EXECUTE_READ`, without `PAGE_GRAPHICS_READWRITE` or
/// `PAGE_GRAPHICS_EXECUTE_READWRITE`). Kept sorted and merged as disjoint
/// `[start, end)` intervals.
///
/// On console hardware the GPU MMU forbids shader stores to these pages.
/// A title may still place one large buffer across adjacent regions of
/// different GPU protections (for example a CPU-written constant ring with
/// `PAGE_GRAPHICS_EXECUTE_READ` followed by GPU-written skinning pools with
/// `PAGE_GRAPHICS_READWRITE`) and bind one raw UAV over the whole buffer.
/// Subtracting these read-only intervals from shader UAV write declarations
/// avoids false read-after-write waits on CPU constant fills and skips
/// hashing/comparing pages shaders cannot write.
pub(crate) static GPU_READONLY: RwLock<Vec<(u64, u64)>> = RwLock::new(Vec::new());

/// Lowest start and highest end across `GPU_READONLY` (both 0 when empty), for
/// a lock-free fast path on hot shader write declarations.
pub(crate) static GPU_READONLY_BOUNDS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Bytes of shader UAV write declarations clipped away as GPU-read-only since
/// the last frame-rate line.
pub(crate) static GPU_RO_LEFT: AtomicU64 = AtomicU64::new(0);

/// Bytes shaders were declared to write in write-combined copies and that
/// were left on the card ([`wc_no_back`]), since the last frame-rate line.
pub(crate) static WC_LEFT: AtomicU64 = AtomicU64::new(0);

/// Since the last frame-rate line, of pages taken into copies in the
/// card's memory ([`send_changed`]): bytes compared, those of pages that
/// held the same, bytes to go up, and the runs they are.
pub(crate) static SEND: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Bytes compared, bytes queued, and changed runs for the shared graphics heap.
pub(crate) static HEAP_FEED_SEND: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Since the last frame-rate line: pieces put back by [`put_changed`], the
/// writes they took, the bytes written, and the pieces whose runs were
/// joined over bytes that had not changed.
pub(crate) static PUT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Host copies alive (also those only a list, a descriptor pass or a
/// snapshot still holds) and the bytes of title memory they copy.
pub(crate) static LIVE: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Bytes of the snapshots kept, and the most that may be.
pub(crate) static KEPT_BYTES: AtomicU64 = AtomicU64::new(0);

/// Copies of windows outside buffers let go since the start, and their
/// bytes.
pub(crate) static LET_GO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Asks of draws on the 4 MiB grid that took a longer window of their cell
/// there was already instead of making the cell's own, since the start, and
/// the bytes of the windows not made ([`find_any`]). Each would have been
/// more of the PC's memory shared with the card while both lived, and the
/// same memory copied twice.
pub(crate) static TAKEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Title buffers by (start address, resource), with their copy once made.
///
/// Read by every view a draw names, on all recording threads at once, and
/// written when a buffer comes, goes or gets its copy: readers share it.
pub(crate) static BUFFERS: std::sync::RwLock<Buffers> = std::sync::RwLock::new(Buffers::new());

/// How often [`BUFFERS`] was taken to be changed.
pub(crate) static BUFFERS_CHANGED: AtomicU64 = AtomicU64::new(1);

/// Title memory `[at, at + len)` is about to show something else or be
/// given up: what is in place there (`crate::inplace`) is taken out of the
/// tables, so that the next ask makes a copy or opens the memory anew, and
/// goes when no list and no slot holds it any more. Returns how many.
/// The copies that are not copies but title memory in place (`crate::inplace`), weakest: the
/// registry does not keep one alive. A mapping change must let go of every placed copy over the
/// range, and the copies' own tables cannot be searched reliably for it: they are keyed by the
/// ask that made the copy, a placed copy can start far below the range (a big title buffer), and
/// any one scan is bounded. This list is short and exact: only placed copies are here.
pub(crate) static PLACED: Mutex<Vec<std::sync::Weak<Shadow>>> = Mutex::new(Vec::new());

/// The windows a longer window took the place of, by their host buffer
/// ([`grow`]), kept here until nothing else holds them ([`let_go_taken_over`]).
/// A descriptor slot holds a window's buffer and not the copy: let go while
/// a slot still showed it, the copy would be brought up to date no more,
/// and the pass over the heap would not know the slot is to be made again.
/// (Read by every slot of a draw's table while any is held: a reader's lock.)
pub(crate) static TAKEN_OVER: RwLock<BTreeMap<usize, Arc<Shadow>>> = RwLock::new(BTreeMap::new());

/// How many there are (asked by every slot the pass over the heap looks at).
pub(crate) static TAKEN_OVER_N: AtomicU64 = AtomicU64::new(0);

/// Windows grown since the start, the slots the pass over the heap moved to
/// the longer window, and the slots of draws' tables the draws moved.
pub(crate) static GROWN: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Copies of title memory outside buffers, by (start, length).
pub(crate) static LOOSE: std::sync::RwLock<BTreeMap<(u64, u64), Arc<Shadow>>> = std::sync::RwLock::new(BTreeMap::new());

/// Copies of single buffer views' own bytes ([`exact`]), with concurrent read
/// lookup and a GPU-quarantined recycling pool.
pub(crate) static EXACT: ExactStore = ExactStore::new();

/// Copies of single views' bytes made since the start.
pub(crate) static OWN_MADE: AtomicU64 = AtomicU64::new(0);
