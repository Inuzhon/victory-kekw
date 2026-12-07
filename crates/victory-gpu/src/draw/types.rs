use super::*;

/// Shader interface metadata shared by every pipeline variant and draw.
pub(crate) struct TablePlan {
    pub(super) groups: Vec<TableGroup>,
    // Direct entries can interleave slots. Preserve their declaration order
    // when recording resource reads, writes, and transitions.
    pub(super) direct: Vec<(usize, usize)>,
}

pub(crate) struct TableGroup {
    pub(super) slot: u8,
    pub(super) has_cbv: bool,
    pub(super) has_uav: bool,
    pub(super) max_dword: u32,
    pub(super) entries: Vec<UsedResource>,
    pub(super) indexed: Vec<RootIndexedView>,
    // Descriptor number -> first declaration, matching the bind-time search.
    pub(super) by_descriptor: Vec<(u32, usize)>,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct VertexView {
    pub(super) address: u64,
    pub(super) size: u32,
    pub(super) stride: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct IndexView {
    pub(super) address: u64,
    pub(super) size: u32,
    pub(super) format: u32,
}

/// Free-threaded wrapper around a reusable upload-only [`HostList`] protected
/// by [`BAKE_UPLOAD`]. D3D12 command allocators, lists, and retained COM
/// resources are free-threaded when externally synchronized.
pub(crate) struct BakeList(pub(super) HostList);
// SAFETY: accessed exclusively under `BAKE_UPLOAD`'s mutex.
unsafe impl Send for BakeList {}

/// Pending descriptor publications for a synchronous bake upload pass: slots
/// stay on `neutral()` (or their previous compatible view) until the dedicated
/// upload list has finished executing on the host GPU.
pub(crate) struct BakeSync {
    pub(super) publish: Vec<(u32, u64, u64)>,
    pub(super) keep: Vec<std::sync::Arc<crate::resource::HostTexture>>,
}

/// A run of indirect records clamped in one pass ([`windows`]): the host
/// copy they came from (its number), their kind and stride, the offset of
/// the first in that copy, how many, and the list's scratch buffer that
/// holds them clamped, record `i` at `i * step`.
#[derive(Clone)]
pub(crate) struct Window {
    pub(super) copy: u64,
    pub(super) kind: u32,
    pub(super) stride: u32,
    /// How far apart the records are in the copy, and in the scratch
    /// buffer: what the title walks them by ([`windows`]).
    pub(super) step: u32,
    pub(super) base: u64,
    pub(super) records: u32,
    pub(super) scratch: ID3D12Resource,
}

/// The records clamped by the pass opened last ([`batches`]).
pub(crate) struct Batch {
    pub(super) table: crate::indirect::batch::Table,
    pub(super) scratch: ID3D12Resource,
    /// Dispatches since, which may have written arguments
    /// (`VICTORY_INDIRECT_BATCH=2`).
    pub(super) wrote: bool,
    /// A shader since that stores by address (`VICTORY_INDIRECT_BATCH=3`).
    pub(super) anywhere: bool,
}

/// The host copy and range the buffer view of each of a heap's slots reads
/// ([`State::heap_buffers`]), by slot.
pub(crate) struct HeapRanges<T> {
    /// Index into `dense` per slot (`u32::MAX` = empty).
    pub(super) index: Vec<u32>,
    /// Tightly packed `(slot, (T, from, to))` for active slots only.
    pub(super) dense: Vec<(u32, (T, u64, u64))>,
}

/// Descriptor-derived references belong to the heap that produced them.
#[derive(Default)]
pub(crate) struct BufferSweep {
    pub(super) passes: u64,
    pub(super) ranges: HeapRanges<std::sync::Arc<crate::shadow::Shadow>>,
    // Last refresh frame and covered interval for throttled, unwatched copies.
    pub(super) unwatched: std::collections::HashMap<u64, (u64, u64, u64)>,
    pub(super) last_spans: usize,
}

/// What the pass over textures picked by index found of its slots, told to
/// the queue [`Tells::BATCH`] slots at a time and when the pass ends
/// (`HostHeap::texture_slots_told`): a take of the queue's lock for a batch,
/// where each slot took it once or twice (90,000-250,000 slots in 5 s of a
/// cutscene, coolfox-20261126-233017, while the recording threads took it for
/// every record they made). A slot's entry is told of after a few more slots'
/// work, as it would be if the pass's thread had been held up for that long;
/// the queue drops what is told of a write that is not the one it holds
/// (`TextureQueue::same`), as before. With [`queue_batch`] off, each at once.
pub(crate) struct Tells<'a> {
    pub(super) host: &'a crate::descriptor::host::HostHeap,
    pub(super) told: Vec<(u32, u64, u64, crate::descriptor::host::Told)>,
    pub(super) rechecks: Vec<crate::descriptor::host::TextureRecheck<'a>>,
}

pub(crate) struct BoundTargets {
    pub(super) keys: (Vec<TargetKey>, Option<TargetKey>),
    pub(super) colour: Vec<(Option<ID3D12Resource>, Option<D3D12_RENDER_TARGET_VIEW_DESC>)>,
    pub(super) depth: Option<(ID3D12Resource, Option<D3D12_DEPTH_STENCIL_VIEW_DESC>)>,
}

/// A few things, up to `N` of them without memory of the heap: what a draw's
/// tables are gone through with, some six lists a stage.
pub(crate) struct Few<T, const N: usize> {
    pub(super) few: [T; N],
    pub(super) len: usize,
    /// All of them, if they are more.
    pub(super) many: Vec<T>,
}

/// A reader whose entries of a [`FreshTable`] were brought up to date at the
/// table's epoch, plus whether those entries read the tested depth target.
#[derive(Clone, Copy, Default)]
pub(crate) struct ReadyReader {
    pub(super) plan: usize,
    pub(super) tested_depth: usize,
    pub(super) direct_len: u32,
    pub(super) stores: bool,
    pub(super) depth: bool,
}

/// A table made afresh in dynamic slots, in a list ([`State::tables`]).
pub(crate) struct FreshTable {
    pub(super) first: u32,
    /// The list's epoch ([`HostList::epoch`]) at which all its entries that
    /// these readers (a stage's list of what it reads, whether it stores, the
    /// tested depth target) read were brought up to date, and whether that read the
    /// tested depth target.
    pub(super) epoch: u64,
    pub(super) ready: Vec<ReadyReader>,
}

/// Tables made afresh this frame that other lists use as they are
/// ([`shared_tables`]). A run of dynamic slots is given back once the last
/// list using it has run, or with [`park_tables`] kept until the next frame
/// or until a table finds no room.
#[derive(Default)]
pub(crate) struct SharedTables {
    pub(super) frame: u64,
    /// Key and host heap id: first dynamic slot, made this frame.
    pub(super) made: std::collections::HashMap<(FreshKey, u64), u32>,
    /// (title heap, host heap id, first dynamic slot): slot count, lists
    /// using it (0: parked), key.
    pub(super) held: std::collections::HashMap<(usize, u64, u32), (u32, u32, (u64, u32, u64))>,
    /// (title heap, host heap id, slot count, contents): the run of `made`
    /// last made from them, at whichever table ([`same_tables`]).
    pub(super) same: std::collections::HashMap<(usize, u64, u32, u64), u32>,
    /// Runs parked.
    pub(super) parked: u32,
    /// Parked runs of past frames, to go back once the lock is let go:
    /// (title heap, host heap id, first dynamic slot, slot count).
    pub(super) gone: Vec<(usize, u64, u32, u32)>,
}

/// A hash of records' words: 64 bits, two multiplications a record. (The
/// standard library's took 3 % of the recording threads' time.)
#[derive(Default)]
pub(crate) struct RecordHash(pub(super) u64);

impl RecordHash {
    pub(super) fn add(&mut self, [a, b, c]: [u32; 3]) {
        let fold = |x: u64, y: u64| {
            let p = u128::from(x) * u128::from(y);
            p as u64 ^ (p >> 64) as u64
        };
        let words = u64::from(a) << 32 | u64::from(b);
        let first = fold(self.0 ^ words ^ 0x2d35_8dcc_aa6c_78a5, 0x8bb8_4b93_962e_acc9 ^ u64::from(c));
        self.0 = fold(first ^ 0x4b33_a62e_d433_d4a3, 0x4d5a_2da5_1de1_aa47 ^ self.0.rotate_left(23)) ^ first;
    }
}


/// A root argument as the title set it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum Root {
    #[default]
    None,
    /// A descriptor table's first descriptor (an address in a heap).
    Table(u64),
    Constants(Vec<u32>),
    /// A root view's GPU address.
    View(u64),
}

/// First-upload window admission; a commit deferral stops the pass for retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowAdmission {
    Admitted,
    Full,
    CommitDeferred,
}


/// A table entry as [`SAME_ENTRIES`] knows it: its handle, the heap, read as
/// what, the record, the depth target the draw only tests.
pub(crate) type SameEntry = (u64, usize, ResourceType, [u64; 4], usize);

/// A root SRV's dynamic slot in a list, and the host copy it shows.
pub(crate) type RootSlot = (u32, Option<std::sync::Arc<crate::shadow::Shadow>>);

/// What a render target or depth view of the host is made from: the host
/// texture, and [`crate::descriptor::RtvRecord::key`].
pub(crate) type TargetKey = (usize, (usize, [u32; 7]));

pub(crate) type ViewAddresses = Few<((u8, u32), u64), 8>;

/// Title heap, then the table, its slot count and a hash of its records.
pub(crate) type FreshKey = (usize, (u64, u32, u64));


pub(crate) const DEFRAG_HASH: &str = "02384a60fda6f2d0";

/// Host states of a depth target, and of a texture shaders read.
pub(crate) const DEPTH_WRITE: u32 = 0x10;

pub(crate) const DEPTH_READ: u32 = 0x20;

pub(crate) const SHADER_RESOURCE: u32 = 0x40 | 0x80;

/// Frames ahead the pass before a bake takes slots from that are due only
/// then ([`bake_exact`]): those of notices (1 and 2), and the first looks
/// again ([`RECHECK_FRAMES`]), these at the frame's first bake alone (a
/// look reads 48 KiB, and a frame bakes up to sixteen times).
pub(crate) const BAKE_AHEAD: [u64; 2] = [12, 2];

/// The counts [`State::bring_bake_sources`] keeps, since the start: bake
/// draws; sources found; of them, already what title memory holds; slots
/// that showed another view; textures without a host copy yet; host
/// written textures published; sources whose memory is not mapped; host
/// copies that held other bytes; uploads that could not be made.
pub(crate) const BAKE_SOURCE_COUNTS: usize = 9;

/// The pixel shaders of the title's decoration bake (the title:
/// `PS_BakeDecorations_*`), by the first 16 hex digits of their hash as the
/// frame listings print it. They draw into a 256x256 corner of 2048x2048
/// targets and name no texture in a table.
pub(crate) const BAKE_PIXEL_SHADERS: [&str; 7] = [
    "c0a7fe77b1862e10",
    "0d1575a396dfe513",
    "b7cfd8dda91ebb6b",
    "280967ad158cee0b",
    "fa455c8a3c32577b",
    "d126bcae5d5d8d26",
    "fcee612943c008e0",
];

/// Geometry stages shared by every ped texture compositor / decoration bake
/// permutation (`vertex 089d6271be6650ef` fullscreen-triangle ped baker and
/// `mesh d4111a6e6ea49d91` decoration projection mesh), catching pixel-shader
/// permutations beyond `BAKE_PIXEL_SHADERS`.
pub(crate) const BAKE_GEOMETRY_SHADERS: [&str; 2] = ["089d6271be6650ef", "d4111a6e6ea49d91"];

/// The most records clamped in one pass ([`windows`]).
pub(crate) const WINDOW_MOST: u64 = 64;

/// Passes after which every buffer slot of the heap was looked at again.
pub(crate) const HEAP_ROUND: u64 = 16;

/// Textures a pass makes from their small levels for want of room at most
/// (`crate::resource::make_small`; 256 KiB each at most by default).
pub(crate) const SMALL_PER_PASS: u32 = 512;

/// Bytes (whole console layouts) of textures made small that a pass with room
/// lets grow to their levels at most (`crate::resource::grow_small`).
pub(crate) const GROW_PER_PASS: u64 = 64 << 20;

/// Free bytes of the texture pool kept when copies made small grow there with
/// the card short of room (`grow_small`).
pub(crate) const GROW_KEEP_FREE: u64 = 512 << 20;

/// Frames after a whole upload of a texture picked by index at which its
/// memory is looked at again, each counted from the look before.
pub(crate) const RECHECK_FRAMES: [u64; 5] = [4, 12, 40, 120, 400];

/// The look count of a slot a look found changed with nothing told of it
/// ([`painted_every`]): looked at again every so many frames for good,
/// not by [`RECHECK_FRAMES`].
pub(crate) const PAINTED: u8 = u8::MAX;

pub(crate) const PAINTED_AT_MOST: usize = 4096;

/// [`State::rebinds`]'s counts: of root constants, of the rest.
pub(crate) const CONSTANTS: usize = 0;

pub(crate) const OTHERS: usize = 1;

/// `DispatchX`: the counts are threads (the console's dispatch initiator bit
/// "use thread dimensions"; DexNom/VIctory bc3cd4b0). Taken for groups, a
/// rehydration stage of the structure builder ran up to 64 times its threads
/// and stored over the structures after its own (runs light-1 to light-9).
pub(crate) const THREAD_DIMENSIONS: u32 = 0x20;

/// The console's own primitive topologies.
pub(crate) const TRIANGLE_FAN: u32 = 6;

pub(crate) const RECTANGLES: u32 = 17;

pub(crate) const LINE_LOOP: u32 = 18;

pub(crate) const QUADS: u32 = 19;

pub(crate) const QUAD_STRIP: u32 = 20;


/// 人脸重定位计算 CS_DefragHeap_ComputeRelocations 的调度统计。
/// Direct dispatches of CS_DefragHeap_ComputeRelocations, the groups they named,
/// and indirect dispatches whose group count is not known here.
pub(crate) static DEFRAG_DISPATCHES: AtomicU64 = AtomicU64::new(0);

pub(crate) static DEFRAG_GROUPS: AtomicU64 = AtomicU64::new(0);

pub(crate) static DEFRAG_INDIRECT: AtomicU64 = AtomicU64::new(0);

/// What [`crate::descriptor::host::HostHeap::texture_news`] said when the
/// pass before a bake last served all there was, plus one (0: it did not):
/// until something is new, the next bakes of the frame need no pass.
pub(crate) static BAKE_SERVED: AtomicU64 = AtomicU64::new(0);

pub(crate) static BAKE_SOURCES: [AtomicU64; BAKE_SOURCE_COUNTS] = [const { AtomicU64::new(0) }; BAKE_SOURCE_COUNTS];

/// Serializes synchronous one-shot ped/decoration bake uploads across
/// concurrent `VICTORY_THIN=1` recording threads and owns the reusable
/// upload-only host command list.
pub(crate) static BAKE_UPLOAD: std::sync::Mutex<Option<BakeList>> = std::sync::Mutex::new(None);

/// Since the start: early runs of the texture pass, and those of them
/// made for a bake draw.
pub(crate) static EARLY_TEXTURE_PASSES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// The host copies arguments were read from last: what a batch opens with,
/// as the executions after the first may read theirs from another one.
pub(crate) static ARGUMENT_COPIES: std::sync::Mutex<Vec<std::sync::Weak<crate::shadow::Shadow>>> = std::sync::Mutex::new(Vec::new());

/// Draws recorded on the host GPU since the last frame line.
pub(crate) static DRAWN: AtomicU64 = AtomicU64::new(0);

/// The draws traced since the last present (diagnostics builds, with
/// debug logging for this module): logged when the frame comes out black.
#[cfg(feature = "diagnostics")]
pub(crate) static FRAME: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Buffer views of the heap whose slot showed another host buffer than
/// the copy the pass brought up to date for them, since the start
/// (diagnostics; for the memory line). It stays 0 while the pass and the
/// slots agree; with `VICTORY_VIEW_EXTENT=0` it counts the views that were
/// read stale. With growing windows (`crate::shadow::grow`) the pass then
/// makes the slot again; what is counted is what it found before that.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_VIEWS_ELSEWHERE: AtomicU64 = AtomicU64::new(0);

// The counters below are kept with growing windows only (diagnostics, for
// the memory line "heap slots elsewhere").
/// Of [`HEAP_VIEWS_ELSEWHERE`], the ones whose slot made again still showed
/// another copy: `make` and `buffer_copy` look the copy up differently.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_VIEWS_STILL_ELSEWHERE: AtomicU64 = AtomicU64::new(0);

/// The heap pass's slots that showed another copy, by (kind of the copy
/// shown) * 5 + (kind of the copy found), `crate::shadow::copy_kind`.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_ELSEWHERE_WHY: [AtomicU64; 25] = [const { AtomicU64::new(0) }; 25];

/// Of them, the views that begin outside their buffer.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_ELSEWHERE_OUTSIDE: AtomicU64 = AtomicU64::new(0);

/// Slots made again on the longer window that show nothing since.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_MADE_AGAIN_NULL: AtomicU64 = AtomicU64::new(0);

/// The distinct slots that showed another copy.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_ELSEWHERE_SLOTS: std::sync::Mutex<std::collections::BTreeSet<u32>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Slots looked at, and passes, since the start.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_LOOKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Passes over the view heap's buffer views for shaders that pick them by
/// index ([`State::heap_buffers`]), and the microseconds they took.
pub(crate) static HEAP_BUFFER_PASSES: AtomicU64 = AtomicU64::new(0);

pub(crate) static HEAP_BUFFER_MICROS: AtomicU64 = AtomicU64::new(0);

/// Of the passes, nanoseconds since the last frame line: looking at slots,
/// the spans and refreshes of their copies, the texture side.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_SPLIT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Textures brought up to date for shaders that pick them by index
/// ([`State::heap_textures`]), the bytes of their memory, and the slots
/// still waiting.
pub(crate) static HEAP_TEXTURES: AtomicU64 = AtomicU64::new(0);

pub(crate) static HEAP_TEXTURE_BYTES: AtomicU64 = AtomicU64::new(0);

pub(crate) static HEAP_TEXTURES_WAITING: AtomicU64 = AtomicU64::new(0);

/// Passes that made no texture because the card had no room
/// (`crate::resource::room`), for the memory line.
pub(crate) static HEAP_TEXTURES_FULL: AtomicU64 = AtomicU64::new(0);

/// The last time an exhausted texture queue asked for idle reclamation.
pub(crate) static LAST_IDLE_RECLAIM: AtomicU64 = AtomicU64::new(0);

pub(crate) static IDLE_RECLAIM_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Slots with no host texture at all admitted just over the 72% room line.
pub(crate) static HEAP_TEXTURES_FIRST_FULL: AtomicU64 = AtomicU64::new(0);

pub(crate) static FIRST_UPLOAD_WINDOW: std::sync::Mutex<(u64, u64)> = std::sync::Mutex::new((0, 0));

/// The memory (start addresses) of textures a look found painted, with
/// [`painted_every`]: one uploaded there again starts at that pace, under
/// whatever slot, and not by [`RECHECK_FRAMES`]. The mark is a slot's, and a
/// slot written again lost it: in a run on an RTX 3080 Ti such textures were
/// found changed for the first time 56 and 176 frames after their upload,
/// at the schedule's second and third looks, shown as they were before for
/// up to that long. At most [`PAINTED_AT_MOST`] addresses; memory used again
/// for another texture costs that one a look a frame.
pub(crate) static PAINTED_AT: std::sync::Mutex<Option<std::collections::HashSet<u64>>> = std::sync::Mutex::new(None);

/// Looks at uploaded textures picked by index that found the memory as it
/// was, and that found it changed (uploaded again), since the start.
pub(crate) static HEAP_TEXTURES_RECHECKED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Uploads of textures already on the card made while it had no room for
/// new ones, since the start.
pub(crate) static HEAP_TEXTURES_REUPLOADED_FULL: AtomicU64 = AtomicU64::new(0);

/// Times a placed texture's slot was passed over because its memory is not
/// mapped.
pub(crate) static HEAP_TEXTURES_SAME: AtomicU64 = AtomicU64::new(0);

pub(crate) static HEAP_TEXTURES_AWAY: AtomicU64 = AtomicU64::new(0);

/// Slots the pass found up to date already: their texture is uploaded by
/// the draws that read it through a table (it has a staging buffer).
pub(crate) static HEAP_TEXTURES_TABLED: AtomicU64 = AtomicU64::new(0);

/// The queue of textures picked by index at the last pass
/// (`TextureQueue::census`): slots in it, due, waiting for their memory,
/// uploaded in part, the frames the oldest due one has waited, and those
/// uploaded whole that wait for a look again.
pub(crate) static HEAP_TEXTURES_QUEUE: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Since the start: looks at a slot uploaded in part that found no more of
/// its memory mapped; uploads of textures not all mapped; and of those,
/// the ones whose first page was not there (asked by the first page alone,
/// as before, they counted as not there at all).
pub(crate) static HEAP_TEXTURES_PARTLY: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Microseconds the pass over textures picked by index spent, since the
/// last 5-second line, on: looks again at slots uploaded whole (a
/// fingerprint of 48 KiB), asking how much of a texture's memory is mapped,
/// asking whether a host copy holds what memory holds (a digest of all of
/// it), staging uploads (`readable`); the passes in all; making host copies
/// (`resource::host_resource`: creation, residency); and making the slots'
/// views (`mirror`, the placed texture's resource). In the first runs with
/// the line (2026-11-26 16:52) the first four were a third of the passes'
/// time. The pass stops at `VICTORY_TEXTURE_STAGE_MS` (16 in
/// the launcher), and in play it ran 18-20 ms a frame for about 20
/// textures: these say what took the time.
/// In nanoseconds: in microseconds each call lost what it took below the
/// next whole one, and a slot asks five or six such short questions.
pub(crate) static HEAP_TEXTURE_NANOS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Nanoseconds of the pass over textures picked by index outside the parts
/// of [`HEAP_TEXTURE_NANOS`], since the last 5-second line (2026-11-26 in a
/// cutscene: 846 of 1,408 ms were none of those): telling the queue what
/// came of each slot (`TextureQueue`, its lock included); reading the slots'
/// records (the view a slot holds, what its host slot was made from);
/// fingerprints made after an upload or a look that found the host copy
/// the same (for the looks again, `RECHECK_FRAMES`); handing first uploads
/// to the copy queue ahead (`texture::ahead`: the staging buffer is made
/// here); slots shown after their upload, flipped, or made at once; asking
/// whether a staged texture's memory is all there (`texture::staged`); the
/// other checks of an upload (the device, the staging map, the commit
/// reserve); and the pass's work before its loop over the slots (not in
/// [`HEAP_TEXTURE_NANOS`]' place 4: what was due made due, the slots due
/// found and ordered, the flips and remade views of earlier uploads).
pub(crate) static HEAP_TEXTURE_REST: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// Slots the pass took up since the last 5-second line, and what came of
/// them: looked at again after an upload and found unchanged; memory not
/// mapped; no more of it mapped than at its upload in part; nothing to
/// bring up to date (a texture the host writes, no texture); held back for
/// want of room on the card; the host copy held those bytes; uploaded by
/// the copy queue ahead; uploaded in the pass's list; read through tables
/// (the draws upload it). Places: [`slot_outcome`].
pub(crate) static HEAP_TEXTURE_SLOTS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// Of [`HEAP_TEXTURE_REST`]' place 4 (slots shown after their upload,
/// flipped or made at once), since the last 5-second line: nanoseconds and
/// calls of slots made at once (`HostHeap::mirror` by the pass), of slots
/// shown after their upload (`texture_slot_show_after`), and of slots
/// flipped (`texture_slot_flip`, or made at once as they show an earlier
/// view of the same texture): [ns made, ns after, ns flipped, made, after,
/// flipped].
pub(crate) static HEAP_TEXTURE_SHOWN: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Of the slots the pass found nothing to bring up to date for
/// ([`slot_outcome::NOTHING`]), since the last 5-second line: views of a
/// texture object the host renders to or writes (the queue held them for
/// nothing: a host texture is never uploaded); slots with no texture view
/// or no texture the host can make; slots whose host texture is the host's
/// own (a target, depth or unordered access texture placed in title
/// memory); and of all these, the ones the pass made at once.
pub(crate) static HEAP_TEXTURE_NOTHING: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Of [`HEAP_TEXTURE_REST`]' place 7 (the passes' work before their loops),
/// since the last 5-second line, in nanoseconds: slots made due (room on the
/// card again, memory mapped, unmapped or written, levels waiting); views
/// made again and slots flipped after earlier uploads; the slots due taken
/// from the queue and ordered. (The rest of it: budgets, counts, the card
/// accounting line.)
pub(crate) static HEAP_TEXTURE_BEFORE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Passes since the last 5-second line by kind (the frame's, from
/// [`State::heap_buffers`]; the early one at a frame's first draw; before a
/// bake draw), their loops' nanoseconds by kind, and the passes that stopped
/// at their time and at their bytes.
pub(crate) static HEAP_TEXTURE_PASSES: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

pub(crate) static DROPPED: AtomicU64 = AtomicU64::new(0);

/// What [`DROPPED`] was at the last [`take_dropped`].
pub(crate) static DROPPED_TAKEN: AtomicU64 = AtomicU64::new(0);

pub(crate) static TABLE_SLOT_DROPS: AtomicU64 = AtomicU64::new(0);

/// Dispatches run on the host so far.
pub(crate) static DISPATCHED: AtomicU64 = AtomicU64::new(0);

pub(crate) static SHARED_TABLES: std::sync::Mutex<Option<SharedTables>> = std::sync::Mutex::new(None);

/// The frame [`PASS_FRAME_NANOS`] counts for, and the nanoseconds its runs
/// of the pass over textures picked by index took ([`texspk_pass_ms`]).
pub(crate) static PASS_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);

pub(crate) static PASS_FRAME_NANOS: AtomicU64 = AtomicU64::new(0);
