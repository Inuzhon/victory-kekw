use super::*;

/// A set of a heap's slots, a bit for each: no lock (a pass that went through
/// a set of 70,000 under its lock kept everyone who writes slots waiting for
/// 5 ms of a frame, timeline thin-6).
pub(crate) struct Slots(pub(super) Vec<std::sync::atomic::AtomicU64>);

impl Slots {

}

/// The record each slot of a heap was last made from, and a lock for every
/// few hundredth of the slots: whoever makes a slot holds its lock, and no
/// other.
///
/// One lock for the heap was what everything of a frame waited for once the
/// lists were translated by threads of ours: half of what those did, two
/// thirds of the heaps' records and half of the pass over the buffer views
/// (profile thin-2).
pub(crate) struct Made {
    pub(super) keys: Vec<std::sync::atomic::AtomicU64>,
    pub(super) locks: [Mutex<()>; Self::LOCKS],
}

/// Slots that show a placed texture from another level than the title's view
/// in them says now, and are made from that view when the upload it needs
/// has run ([`HostHeap::texture_slot_flip`]).
pub(crate) struct Flip {
    /// The submission to wait for.
    pub(super) after: u64,
    /// The heap (its address), the slot, where its record is and which
    /// record it was.
    pub(super) heap: usize,
    pub(super) index: u32,
    pub(super) handle: u64,
    pub(super) key: u64,
    /// The frame it was asked in, of a slot that shows nothing of the
    /// texture until then ([`HostHeap::texture_slot_show_after`]).
    pub(super) late: Option<u64>,
}

/// Deferred slot flips recorded into an open or not-yet-submitted command
/// list (`HostHeap::flip`), tracked so a one-shot decoration bake draw can
/// promote them out of the `neutral()` gray stand-in before sampling them.
pub(crate) struct PendingListFlip {
    pub(super) id: u64,
    pub(crate) origin: (usize, u64),
    pub(super) flip: Flip,
}

/// Title memory by the placed texture views that describe it: per span of
/// memory (its start, its end at full size) the title slots holding a
/// view of a texture that takes exactly that span. A console title need
/// not clear a descriptor when it streams a texture out, so a newer view
/// that cannot be there together with an older one is all that says the
/// older one is stale ([`Rule`] says when that is). Views of one span with
/// different descriptions (the formats of one family, say) are one
/// texture's.
///
/// Spans may overlap: a texture's smallest levels lie at the start of its
/// memory, and a title that holds only those puts the next texture where
/// the larger ones would be (the title: three 512x256 textures
/// of 0x2c000 bytes each whose starts are 0x2000 and 0x4000 apart, all
/// three read by the same frame's draws, run 188). What is there of a
/// texture ends where the next one starts.
/// No host heap is needed, so it is tested without one.
#[derive(Default)]
pub(crate) struct Spans {
    /// When a newer view makes an older one stale.
    pub(super) rule: Rule,
    pub(super) by_start: std::collections::BTreeMap<u64, (u64, std::collections::BTreeSet<u32>)>,
    pub(super) by_slot: std::collections::HashMap<u32, u64>,
    /// The level each slot's view starts at, and where what it is read from
    /// ends ([`Spans::shows`]).
    pub(super) first: std::collections::HashMap<u32, (u32, u64)>,
    /// The bytes a placed texture takes, by resource description: worked
    /// out once for each (a title writes the views of a few thousand
    /// descriptions, thousands of times a frame).
    pub(super) sizes: std::collections::HashMap<[u32; 14], Option<u64>>,
}

pub(crate) struct RemapQueue {
    pub(super) ranges: VecDeque<(u64, (u64, u64))>,
    pub(super) latest: u64,
    pub(super) evicted: u64,
    pub(super) published: u64,
    /// Earliest `latest` sequence at which full-queue unpublished compaction may
    /// run again after a non-shrinking or overflowing pass, bounding worst-case
    /// disjoint-write storms to amortized O(log N) under the global mutex.
    pub(super) compact_after: u64,
    #[cfg(test)]
    pub(super) compactions: usize,
}

/// Hot per-slot record in [`TextureQueue::entries`]: packed to 32 bytes so
/// scanning the queue for due slots touches half as many cache lines, with
/// cold recheck/partial-mapped fields split into side maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The frame from which the slot is due.
    pub(super) due: u64,
    /// The frame it was written in.
    pub(super) written: u64,
    /// Which write of the queue put it here: the pass hands it back with
    /// what it did, so a slot written again meanwhile stays as written.
    pub(super) write: u64,
    /// The title descriptor slot index.
    pub(super) index: u32,
    /// Looks in a row that found nothing to upload (its memory not mapped,
    /// or no more of it than at the last upload).
    pub(super) looks: u8,
    /// Bitmask of [`FLAG_CHECKED`], [`FLAG_MAPPED`] and [`FLAG_SOON`].
    pub(super) flags: u8,
}

#[derive(Default)]
pub(crate) struct QueueMarks {
    pub(super) slots: Box<[std::sync::atomic::AtomicU64]>,
    pub(super) writes: std::sync::atomic::AtomicU64,
    pub(super) has_held: std::sync::atomic::AtomicBool,
}

/// Per-`due`-frame bucketed storage for [`TextureQueue`] when
/// `VICTORY_DUE_INDEX=1`. Keeps 32-byte [`Entry`] values contiguous inside
/// each `due` frame bucket, with O(1) slot lookup and swap-remove via
/// `by_slot` and O(1)-maintained global census counters `[c[2], c[3], c[5]]`.
#[derive(Default)]
pub(crate) struct DueBuckets {
    pub(super) by_due: std::collections::BTreeMap<u64, Vec<Entry>>,
    pub(super) by_slot: FastMap<u32, (u64, u32)>,
    pub(super) len: usize,
    pub(super) counts: [u64; 3],
    /// Recycled empty bucket buffer so steady-state frame buckets do not
    /// re-allocate on every frame advance.
    pub(super) spare: Option<Vec<Entry>>,
}

/// The queue of title slots whose texture view waits to be brought up to
/// date for shaders that pick textures by index: which are due, and in
/// which order (no host heap needed, so it is tested without one).
///
/// Dense `entries` + `by_slot` index keeps full-queue scans contiguous in
/// cache and slot updates O(1); cold recheck and partial-mapped metadata live
/// in side maps keyed by slot and guarded by entry flags. When
/// `VICTORY_DUE_INDEX=1`, entries instead live in `due_buckets` grouped by
/// their `due` frame so `collect_due_and_census` visits only `due <= frame`.
#[derive(Default)]
pub(crate) struct TextureQueue {
    /// Dense 32-byte hot entries; `by_slot[index] == pos` iff
    /// `entries[pos].index == index` (used when `due_buckets` is `None`).
    pub(super) entries: Vec<Entry>,
    pub(super) by_slot: FastMap<u32, u32>,
    /// Opt-in per-`due`-frame indexed storage (`VICTORY_DUE_INDEX=1`).
    pub(super) due_buckets: Option<DueBuckets>,
    /// Cold metadata for slots uploaded whole and waiting for a look again;
    /// contains `index` iff the entry's [`FLAG_CHECKED`] bit is set (`c.2 != 0`).
    pub(super) checked: FastMap<u32, Checked>,
    /// Cold metadata for slots uploaded in part (`>= 1` mapped bytes);
    /// contains `index` iff the entry's [`FLAG_MAPPED`] bit is set.
    pub(super) mapped: FastMap<u32, u64>,
    /// Slots held back because the card had no room for the host copy
    /// they need ([`TextureQueue::hold`]), each with the write it was
    /// held as.
    pub(super) held: FastMap<u32, u64>,
    pub(super) writes: u64,
    /// What the queue holds, for reading without the lock (the host heap
    /// keeps the same; none in tests made without a heap).
    pub(super) marks: std::sync::Arc<QueueMarks>,
}

/// A speculative recheck owns the slot until its result is told to the queue.
pub(crate) struct TextureRecheck<'a> {
    pub(super) checking: &'a Mutex<std::collections::HashSet<u32>>,
    pub(super) index: u32,
}

/// The slots due, taken from the queue ([`TextureQueue::collect_due_and_census`]):
/// `(slot, write, checked_pos_or_NO_CHECKED)` of those looked at before,
/// `(slot, write)` of the others, and the side table of [`Checked`] records.
#[derive(Default)]
pub(crate) struct Due {
    pub(super) again: Vec<(u32, u64, u32)>,
    pub(super) fresh: Vec<(u32, u64)>,
    pub(super) checked: Vec<Checked>,
}

/// Per-loop buffer of [`TextureQueue`] `WRITE` operations flushed under a
/// single lock acquisition once [`QueueBatch::LIMIT`] ops accumulate or when
/// flushed explicitly (prefer [`QueueFlusher`] so early returns always flush).
#[derive(Default)]
pub(crate) struct QueueBatch {
    pub(super) ops: Vec<QueueOp>,
    /// 64-bit bloom filter of `1u64 << (index & 63)` for buffered ops: zero
    /// false positives for sequential ranges up to [`Self::LIMIT`].
    pub(super) seen_bits: u64,
}

/// Scoped guard pairing a [`QueueBatch`] with its [`HostHeap`], flushing any
/// buffered queue ops automatically on drop.
pub(crate) struct QueueFlusher<'a> {
    pub(super) host: &'a HostHeap,
    pub(super) batch: QueueBatch,
}

/// FirstElement is a 64-bit dword index. Only NumElements can be shortened.
#[derive(Clone, Copy)]
pub(crate) struct RawRange {
    pub(super) first: u64,
    pub(super) elements: u32,
}

/// The queue of textures picked by index, locked by place `site`
/// (`super::super::queue_site`): for the places that hold it for many slots at a
/// time, how long it was held is counted when it is let go.
pub(crate) struct QueueGuard<'a> {
    pub(super) queue: std::sync::MutexGuard<'a, TextureQueue>,
    pub(super) held: Option<(usize, std::time::Instant)>,
}

/// Earlier stages of the same delayed rewrite saw both CPU prefixes and
/// confirmed the digest of the resource in this slot. Store its address
/// solely as an identity. The normal slot retains the real COM reference.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct VisibleMipEvidence {
    pub(super) keys: [u64; 2],
    pub(super) handle: u64,
    pub(super) state: u32,
    pub(super) resource: usize,
    pub(super) present: u64,
    pub(super) checked_at: u64,
    pub(super) held: HeldMipMatch,
    pub(super) first_mip: u32,
    pub(super) prefix_bytes: usize,
    pub(super) visible_bytes: usize,
    pub(super) old_address: usize,
    pub(super) new_address: usize,
}

#[derive(Default)]
pub(crate) struct VisibleMipKeepSlot {
    /// Title slot index plus one, or zero. Skip the lock for other slots.
    pub(super) index: std::sync::atomic::AtomicU32,
    pub(super) evidence: Mutex<Option<VisibleMipEvidence>>,
}

/// Direct mapped and allocated only when visible-mips has a proof. A
/// collision loses a proof, so the caller rechecks the texture as usual.
#[derive(Default)]
pub(crate) struct VisibleMipKeeps {
    pub(super) slots: std::sync::OnceLock<Box<[VisibleMipKeepSlot; VISIBLE_MIP_KEEP_SLOTS]>>,
}

pub(crate) struct MovedMips<'a> {
    pub(super) resource: &'a [u32; 14],
    pub(super) layout: victory_formats::texture::Layout,
    pub(super) first_mip: u32,
    pub(super) layout_from: u32,
    pub(super) prefix_bytes: usize,
    pub(super) visible_bytes: usize,
    pub(super) old_address: usize,
    pub(super) new_address: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct HeldMipMatch {
    pub(super) serial: u64,
    pub(super) base: u32,
    pub(super) first: u32,
    pub(super) bytes: usize,
}

pub(crate) struct MipPrefixRead {
    pub(super) bytes: Vec<u8>,
    pub(super) amount: usize,
}

/// The records last seen of a heap, held ([`HostHeap::copied_begin`]).
pub(crate) struct Copied<'a> {
    pub(super) at: *mut u8,
    pub(super) len: usize,
    pub(super) step: usize,
    pub(super) _held: std::sync::MutexGuard<'a, Vec<u8>>,
}

/// What is known of a record a list's tables hold, in that recording of the
/// list ([`HostHeap::make_listed`]).
#[derive(Clone, Copy)]
pub(crate) struct Listed {
    pub(crate) kind: Option<victory_shader::native::ResourceType>,
    pub(crate) texture: bool,
    /// Read at this epoch of the list ([`crate::host::HostList::epoch`]) with
    /// this depth target tested: up to date; and whether it is that target's.
    pub(crate) ready: (u64, usize, bool),
    /// The title's slot last noted for it, and whether the draw read it.
    pub(crate) tabled: Option<(u32, bool)>,
}

pub(crate) struct ListView {
    pub(super) view: View,
    /// Its descriptor's slot in [`ListViews`]; its raw twin's is the next.
    pub(super) at: u32,
    pub(super) twin: bool,
    pub(super) stride_word: u32,
    pub(super) kept: Kept,
    pub(super) listed: Listed,
}

/// The descriptors a thread made for one recording of a list, by the record
/// they were made from, in a heap the card does not see.
///
/// The title's culling and lighting dispatches each bind a table of their own
/// that differs in one constant buffer, and the same thirty views beside it:
/// each was found, checked, made and brought up to date anew for every
/// dispatch, some 2,500 indirect dispatches in the one recording job the
/// frame waits for last (timeline waits-2: 24 of 65 ms). Here a list makes a
/// view once, as it makes a table once (`crate::draw::State::tables`), and
/// copies its descriptor.
pub(crate) struct ListViews {
    pub(super) recording: u64,
    pub(super) heap: ID3D12DescriptorHeap,
    pub(super) step: usize,
    pub(super) start: usize,
    pub(super) made: std::collections::HashMap<[u32; 3], ListView, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
}


/// The kinds of texture a gray stand-in is made for, in the place of one
/// that is not there yet ([`neutral_of`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Neutral {
    /// 1x1, for 2D views and arrays.
    Flat,
    /// 1 texel wide, for 1D views and arrays.
    Line,
    /// 1x1x1, for 3D views.
    Volume,
    /// 1x1 with six faces, for cube views and cube arrays.
    Cube,
}

/// When a view the title writes makes an older view of other memory stale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Rule {
    /// When it starts where the older one starts: at the same address
    /// with another length, or within the older one's first [`HEAD`]
    /// bytes (or the older within its own). No two textures share the
    /// block of their smallest levels. A view that only reaches into the
    /// address range of an older texture's larger levels says nothing.
    /// A texture shorter than [`HEAD`] has no head past its end
    /// ([`heads_meet`]): the next one may start right after it. A view
    /// at address 0 describes no memory and is not looked at.
    #[default]
    Start,
    /// Whenever their spans at full size overlap (the rule until run
    /// 188, where it made null the slots of textures packed as above:
    /// each view written took its neighbours out of the queue and off the
    /// card, for good). `VICTORY_STALE_TEXTURES=overlap`.
    Overlap,
    /// Never; a view that would be stale under [`Rule::Overlap`] is left
    /// out of the spans instead. `VICTORY_STALE_TEXTURES=0`, as before.
    Never,
}

/// What the pass over textures picked by index found of a slot it took, as
/// told to the queue ([`HostHeap::texture_slots_told`]).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Told {
    /// Up to date ([`HostHeap::texture_slot_done`]): due again from frame
    /// `.0` with `.1` bytes of its memory there, or not until written.
    Done(Option<(u64, u64)>),
    /// Uploaded whole, looked at again ([`HostHeap::texture_slot_recheck`]):
    /// from frame, memory (address, bytes), fingerprint, looks, upload frame.
    Recheck(u64, (u64, u64), u64, u8, u64),
    /// Nothing to upload now ([`HostHeap::texture_slot_later`]): frame, most.
    Later(u64, u64),
    /// No room on the card ([`HostHeap::texture_slot_held`]): until frame.
    Held(u64),
}

/// Deferred [`TextureQueue`] update buffered by [`QueueBatch`] to amortize
/// `WRITE` lock acquisitions across bulk descriptor mirroring loops.
#[derive(Clone, Copy, Debug)]
pub(crate) enum QueueOp {
    Write { index: u32, state: u32, frame: u64, due: u64, seen: bool },
    /// Conditional removal guarded by the `write` number and per-slot `state`
    /// observed under the slot's [`Made`] lock so a concurrent newer write is
    /// never clobbered.
    RemoveIf { index: u32, state: u32, write: u64, frame: u64 },
}

/// Why a request lost part of its range, for the counters below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cut {
    /// The start is at a position with no complete dword left.
    Past,
    /// The buffer width or the 32-bit element count shortened the view.
    Length,
    /// The title named less than a dword: one element, as before this guard.
    Short,
    /// The start is not on the 16 bytes a raw view needs.
    Unaligned,
}

/// What the texture view a slot is written with has to do with the one it
/// shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kin {
    /// A view of the same placed texture ([`same_placed_texture`]).
    Same,
    /// A texture of the same description placed elsewhere (moved, or one of
    /// its kind).
    Moved,
    /// One of the same format and shape in another size: the same texture
    /// with more or fewer levels, as a title streams it.
    Sized,
    /// A view of the same dimension, of another texture.
    Other,
    /// A view no shader that reads the one can read.
    None,
}

#[derive(Clone, Copy)]
pub(crate) enum MipKeepStage {
    Mirror,
    Ahead(u32),
    After(u32),
    OlderSubmissions { state: u32, after: u64 },
}


pub(crate) type FastMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<crate::host::AddressHash>>;

/// What [`TextureQueue::recheck`] noted of a slot uploaded whole: where its
/// memory is (address, bytes), its fingerprint, the looks that found it
/// unchanged, the frame of the upload.
pub(crate) type Checked = (u64, u64, u64, u8, u64);

/// The host resource a slot made by [`make`] views, if any.
pub(crate) type Kept = Option<ID3D12Resource>;


/// Shader-generated place lookups start right after the stride words.
pub(crate) const VIEW_PLACES_OFFSET: u64 = victory_shader::emit::SLOT_STRIDES_COUNT as u64 * 4;

/// Fillings in a row of one texture that got less than was mapped, after
/// which its slots wait for the next notice of its memory.
pub(crate) const SHORT_IN_A_ROW: u32 = 8;

/// The first bytes of a placed texture that are its own under
/// [`Rule::Start`]: the 4 KiB block its smallest levels share. (Of 129
/// pairs of overlapping neighbours in the listings of runs 188 and 189,
/// none starts closer than 0x2000 to the one before it.)
pub(crate) const HEAD: u64 = 4096;

/// Frames from the pass that takes a written range to the look at its
/// slots: the levels of one texture arrive in a few requests, and a look
/// two frames on takes those of the next frame with it.
pub(crate) const PAGE_WRITE_AFTER: u64 = 2;

pub(crate) const REMAP_LIMIT: usize = 1 << 15;

/// Frames for which a slot a draw read through a table counts as a table's
/// slot ([`HostHeap::tabled`]).
pub(crate) const TABLED_FRAMES: u64 = 240;

/// Frames a write of a table's slot waits in the queue for the draw that
/// reads it, before the slot is taken for one shaders pick by index.
/// Frames as `crate::frame::current` counts them: in its opening cutscene
/// The title begins two or three of them per frame it presents
/// (435 begun in the 353 s of run 52's, for some 140 presented).
pub(crate) const TABLED_GRACE: u64 = 8;

/// Frames for which a record copied into a slot a draw read through a
/// table is left to such a draw ([`HostHeap::copied_tabled`]).
pub(crate) const COPIED_FRAMES: u32 = 8;

/// Frames a record copied into any other slot waits for one, before it is
/// taken for one shaders pick by index ([`HostHeap::copied_wait`]).
pub(crate) const COPIED_GRACE: u64 = 4;

/// In [`HostHeap::tabled`]: a draw read the slot in that frame.
pub(crate) const TABLED_READ: u32 = 1 << 31;

/// Entry flag: the slot was uploaded whole and has a fingerprint in
/// [`TextureQueue::checked`] (`checked.2 != 0`).
pub(crate) const FLAG_CHECKED: u8 = 1 << 0;

/// Entry flag: the slot was uploaded in part and has a mapped-bytes count
/// (`>= 1`) in [`TextureQueue::mapped`].
pub(crate) const FLAG_MAPPED: u8 = 1 << 1;

/// Entry flag: a slot given up as streamed out whose memory came back
/// ([`TextureQueue::changed_soon`]): taken with the slots looked at before,
/// the first of a pass.
pub(crate) const FLAG_SOON: u8 = 1 << 2;

/// Sentinel index in [`Due::again`] meaning the slot has no [`Checked`] entry.
pub(crate) const NO_CHECKED: u32 = u32::MAX;

const _: () = assert!(std::mem::size_of::<Entry>() == 32);

const _: () = assert!(std::mem::size_of::<(u32, u64, u32)>() == 16);

const _: () = assert!(std::mem::size_of::<(u32, u64)>() == 16);

/// The host's limit for shader-visible view heaps on resource binding
/// tiers 1 and 2; tier 3 hardware may take more.
pub(crate) const PORTABLE_VIEWS: u32 = 1_000_000;

/// The size of every host view heap on a host that takes more than
/// [`PORTABLE_VIEWS`] (AMD): the title's heap (a little over 1,000,000
/// views in the retail game) plus [`DYNAMIC`] fits with room to spare, and
/// the last slot is the null slot every view index at or past it reads.
pub(crate) const UNCAPPED_VIEWS: u32 = 1 << 21;

/// Where the raw twins of the title's slots start in a heap that has them
/// ([`raw_twins`]): past every slot a title's heap and the dynamic ones take.
pub(crate) const RAW_TWINS: u32 = 1 << 21;

/// Slots past the title's in a view heap, for tables a draw needs made
/// afresh (constant buffers copied per draw). A list holds the slots it
/// took until it is reset (its submissions have run) or released.
/// 2^16 ran out in the world ("no free dynamic descriptor slots", run 11;
/// upstream PR #336 takes 2^18). On a host heap capped at 1,000,000 views
/// (NVIDIA) these come out of the title's slots, whose highest seen is
/// about 720,000: 2^17 left 868,000 of them, and ran out in the opening
/// cutscene (a frame asks for up to 16,000 tables while the frame before
/// still holds its own; a draw refused its table read slots never made
/// for it, and the card stopped within frames). 2^18 leaves 737,000; a
/// table past them is made afresh in these slots like any other.
pub(crate) const DYNAMIC: u32 = 1 << 18;

/// Maximum dynamic slots permitted on a host view heap capped at
/// [`PORTABLE_VIEWS`] (`1_000_000`, e.g. NVIDIA where `null == 999_999`):
/// `524_288`, leaving at least `475_711` title descriptor slots and ensuring
/// `null - extra` can never underflow.
pub(crate) const PORTABLE_DYNAMIC_CAP: u32 = DYNAMIC << 1;

/// The dynamic slots of a capped host heap without `VICTORY_DYNAMIC_SLOTS`:
/// 393,216, leaving the title 606,783. [`DYNAMIC`] ran out as a new area
/// streamed in (up to 1,900 draws dropped in five seconds: see-through
/// patches on the character and a ghosted picture); with these no draw was
/// dropped on the same walk, and no title slot past 475,711 was asked for.
pub(crate) const PORTABLE_DYNAMIC_DEFAULT: u32 = DYNAMIC + (DYNAMIC >> 1);

pub(crate) const VISIBLE_MIP_KEEP_SLOTS: usize = 64;

pub(crate) const MOVED_MIP_PREFIX_LIMIT: usize = 256 << 10;


pub(crate) static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Since the last frame line: writes that left `placed` alone
/// ([`spans_quick`]), writes that took its lock.
pub(crate) static SPANS_QUICK: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The spans of every view heap made ([`HostHeap::placed`]), for the
/// texture code, which has no heap at hand ([`next_start`],
/// [`first_viewed`]).
pub(crate) static PLACED_SPANS: Mutex<Vec<std::sync::Weak<Mutex<Spans>>>> = Mutex::new(Vec::new());

/// Levels on demand (`crate::tiles`): where the placed textures start
/// whose first level with memory changed since a texture pass last took
/// them ([`HostHeap::texture_views_remade`]).
pub(crate) static RESHOWN: Mutex<Vec<u64>> = Mutex::new(Vec::new());

pub(crate) static RESHOWN_AFTER: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Slots [`show_new_later`] holds back now: heap, slot, record. (A slot
/// held back is held once, not again at each draw that reads it.)
pub(crate) static NEW_PENDING: std::sync::LazyLock<Mutex<std::collections::HashSet<(usize, u32, u64)>>> =
    std::sync::LazyLock::new(Default::default);

/// Slots held back by [`show_new_later`] since the start.
pub(crate) static NEW_LATER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Slots shown late ([`show_after`]), the frames they waited, the longest;
/// those that were given the neutral texture meanwhile; those not shown any
/// more when their time came.
pub(crate) static LATE: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

pub(crate) static NEUTRAL_TEXTURES: [std::sync::OnceLock<Option<ID3D12Resource>>; 4] = [const { std::sync::OnceLock::new() }; 4];

/// Since the start: slots shown a gray stand-in by [`neutral_for`], by
/// kind ([`Neutral`]: 2D, 1D, 3D, cube). With `VICTORY_NEUTRAL_ALL_KINDS=0`
/// the last three stay 0 (those slots get a null view, as before).
pub(crate) static NEUTRAL_KINDS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(crate) static FLIPS: Mutex<Vec<Flip>> = Mutex::new(Vec::new());

pub(crate) static NEXT_PENDING_FLIP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) static PENDING_LIST_FLIPS: Mutex<Vec<PendingListFlip>> = Mutex::new(Vec::new());

pub(crate) static PENDING_LIST_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Since the start: slots made from their new view after its upload had run,
/// and those the title had written again by then.
pub(crate) static FLIPPED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Levels on demand (`crate::tiles`): where the placed textures start
/// whose last upload left a held level without tiles (the card had no
/// room, or no heap could be had), and when (`crate::host::moment`). A
/// texture pass makes their slots due again once the card has room
/// ([`HostHeap::texture_slots_waiting`]).
pub(crate) static WAITING: Mutex<std::collections::BTreeMap<u64, u64>> = Mutex::new(std::collections::BTreeMap::new());

/// Placed textures (by the start of their memory) filled while the runtime
/// was remapping with less than was mapped of them
/// (`crate::texture::fill_unlocked`), whose slots the next texture pass
/// makes due again; and how often in a row that was, which ends it: memory
/// that is shown and cannot be read would be uploaded again every frame.
pub(crate) static SHORT: Mutex<(std::collections::BTreeSet<u64>, std::collections::BTreeMap<u64, u32>)> =
    Mutex::new((std::collections::BTreeSet::new(), std::collections::BTreeMap::new()));

/// Title memory written behind the guards' back whose bytes are there
/// (DirectStorage's reads into physical pages, at the addresses the title
/// has them mapped; `crate::watch::title_memory_written`), since a texture
/// pass last took the ranges ([`page_written`]). Kept apart from
/// [`REMAPPED`] so that what such writes do is counted by itself.
pub(crate) static PAGE_WRITTEN: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Physical-page writes retained specifically for one-shot decoration/ped
/// texture bakes when `VICTORY_PAGE_WRITES` bit 2 is off (the default): normal
/// frames stay free of queue flooding while every bake still sees freshly
/// DirectStorage-streamed texture bytes immediately instead of waiting on
/// `RECHECK_FRAMES`.
pub(crate) static BAKE_PAGE_WRITTEN: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Since the start: such ranges kept for a pass; ranges dropped because no
/// pass took them; slots of placed textures that held bytes of them when a
/// pass took them; of those, the slots whose texture had been uploaded
/// before the write (out of the queue, or in it after an upload): they are
/// the ones that kept the bytes from before, and the ones made due when
/// `VICTORY_PAGE_WRITES` asks for it.
pub(crate) static PAGE_WRITES: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Recent title memory mappings, unmaps and writes, shared by all view heaps.
pub(crate) static REMAPPED: Mutex<RemapQueue> = Mutex::new(RemapQueue::new());

/// The lowest start and the highest end of any span of [`Spans`] so far
/// (the start is `u64::MAX` until there is one): what the runtime does to
/// memory outside is none of the texture pass's business.
pub(crate) static SPANNED: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(u64::MAX),
    std::sync::atomic::AtomicU64::new(0),
];

/// Since the start: slots whose view a newer view of other memory there
/// made stale; ranges of memory noted as mapped, unmapped or written;
/// ranges dropped because no pass took them; slots made due by such
/// ranges; and made slots whose memory was found unmapped (made null).
pub(crate) static STALE: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Since the start: slots given up as streamed out that were shown the
/// neutral texture instead of a null view ([`HostHeap::texture_slot_gone`]),
/// and of them those put first in the queue when their memory was noted as
/// mapped again ([`HostHeap::texture_slots_remapped`]).
pub(crate) static GONE_NEUTRAL: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the start: writes of texture views into slots that count as a
/// table's (due later), and slots that left the queue because a draw read
/// them through a table; of the latter, those a draw read again in the
/// frame of their first read ([`tabled_reread`]).
pub(crate) static TABLED_WRITES: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Which title slots the queue of textures picked by index holds, readable
/// without its lock: for each slot the write number of its entry (0: none),
/// plus the queue's monotonic write counter and whether any slots are held
/// back for lack of card room. Changed only by the queue itself, under its
/// lock; read without it by the places that would change nothing if they took
/// it: a slot's record noted that takes out a slot the queue does not hold,
/// or keeps one it holds (`seen`); a table read or a stale view that takes
/// out a slot it does not hold. Whoever reads a mark while the queue changes
/// it sees the slot as it was just before or just after: as if it had taken
/// the lock a moment earlier or later, which it may always have done.
///
/// The recording threads, the heaps' records thread and the draws note
/// every slot record they make here: the line split by place (18ff932) says
/// how many of the lock's takings changed nothing, and how long everyone
/// waited for it (33-44 s of other threads in a run of 150 s before, against
/// 3.8-5.2 s of the pass: coolfox-20261126-232343, -233017).
/// `VICTORY_QUEUE_MARKS=0`: the lock is taken every time, as before.
/// Number of descriptor heaps that currently hold texture slots back for lack
/// of card room, tracked lock-free so sampled-mark readback can accelerate while
/// visible textures are waiting to wake.
pub(crate) static HELD_HEAPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Records of textures the host writes left out of the queue
/// ([`queue_host_textures`]) since the start, counted by each thread in
/// batches.
pub(crate) static HOST_TEXTURES_LEFT_OUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Slots of textures picked by index the pass served for the first time,
/// since the last 5-second line: at their first look, with the frames they
/// had been due before the pass took them (in all, and the most); after
/// looks that found their memory not there, with the frames since their
/// write (in all, and the most). ([`TextureQueue::note_served`].)
pub(crate) static SERVED: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

// Since launch, in Cut order: past the end, shortened, sub-dword, unaligned.
pub(crate) static RAW_SRV_CUTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(crate) static RAW_UAV_CUTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Buffer views left null because the host would refuse them
/// ([`buffer_view_ok`]), since the start.
pub(crate) static REFUSED_VIEWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Writes of title view-heap slots with a placed texture view and with a
/// view of a texture object, since the start (diagnostic counts).
pub(crate) static PLACED_TEXTURE_SLOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) static OBJECT_TEXTURE_SLOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Host heaps' GPU ranges (start, bytes, bytes per slot, sampler), for
/// device-removed reports: a shader indexing a heap past its end faults.
pub(crate) static GPU_RANGES: Mutex<Vec<(u64, u64, u64, bool)>> = Mutex::new(Vec::new());

/// Raw twins ([`raw_twins`]) made since the last frame line, and those of them that
/// do not begin on 16 bytes, as a raw view must ([`move_raw`]), and those of
/// these that could not be moved there (null).
pub(crate) static TWINS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Writes of a slot with another view of the placed texture it showed,
/// since the start: the slot kept showing the old view.
pub(crate) static KEPT_VIEWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) static VISIBLE_MIPS_KEPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Since the start, under `VICTORY_KEEP_SHOWN=checked`: `[0]` moved slots
/// whose memories began and ended alike (kept), `[1]` moved slots whose
/// memories differed or were unreadable (shown neutral).
pub(crate) static CHECKED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Slots that showed a texture and were written with a view of another,
/// since the start, by [`Kin`] (moved, sized, other, none), and those of
/// them that kept what they showed.
pub(crate) static REWRITTEN: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];
