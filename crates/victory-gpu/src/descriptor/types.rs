use super::*;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeapDesc {
    pub(super) kind: u32,
    pub(super) count: u32,
    pub(super) flags: u32,
    pub(super) nodes: u32,
}

/// Newer titles (the title) pass the description followed by
/// memory of their own for the descriptors: an address and its size in
/// bytes, or a null address to have the heap allocate (inferred from the
/// title's call sites; older titles pass the plain description).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Placement {
    pub(super) address: u64,
    pub(super) size: u64,
}

#[repr(C)]
pub(crate) struct Heap {
    pub(super) object: Object,
    pub(super) desc: HeapDesc,
    /// The first descriptor: in `memory`, or in the title's own memory.
    pub(crate) start: u64,
    pub(super) memory: Option<Memory>,
    /// Shader-visible view and sampler heaps get a host heap with the same
    /// descriptor order when a draw first uses them (decision 0007, step
    /// 3); slots written before wait in `pending`.
    #[cfg(windows)]
    pub(super) host: std::sync::OnceLock<Option<host::HostHeap>>,
    #[cfg(windows)]
    pub(super) pending: std::sync::Mutex<Vec<u32>>,
    /// Changed pages of a placed shader-visible heap. Some titles copy
    /// descriptor records into it as bytes, without a descriptor API call.
    #[cfg(windows)]
    pub(super) written: Option<crate::watch::Tracked>,
}

/// [`sync_heaps`], begun; done when it is dropped (with [`sync_aside`]), or
/// when this returns.
#[cfg(windows)]
pub(crate) struct SyncedHeaps(pub(crate) Option<u64>);

#[cfg(windows)]
impl Drop for SyncedHeaps {
    fn drop(&mut self) {
        let Some(mine) = self.0 else {
            return;
        };
        let began = std::time::Instant::now();
        let mut rounds = SYNC_ROUNDS.0.lock().unwrap_or_else(|e| e.into_inner());
        while rounds.1 < mine {
            rounds = SYNC_ROUNDS.1.wait(rounds).unwrap_or_else(|e| e.into_inner());
        }
        drop(rounds);
        SYNCED[6].fetch_add(began.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

/// What a thread found on its pages of a heap, for [`sync_heaps`].
#[cfg(windows)]
#[derive(Default)]
pub(crate) struct SyncPart {
    pub(super) pages: u64,
    pub(super) views: u64,
    pub(super) bytes: u64,
    pub(super) looked: u64,
    pub(super) tabled: u64,
    pub(super) nothing: u64,
    pub(super) make: Vec<u32>,
    pub(super) wait: Vec<u32>,
    pub(super) kinds: [u64; 5],
    /// Pages read in place not all there ([`SYNC_SHORT`]).
    pub(super) short: u64,
}

/// What our render target views hold: the resource and the view
/// description, turned into a host view when a command uses them.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RtvRecord {
    pub(super) tag: u32,
    pub(super) described: u32,
    pub(crate) resource: This,
    pub(super) desc: [u32; 6],
}

/// Every distinct view in use; a descriptor holds a tag, an index into it
/// and the entry's generation, which survive titles copying descriptors as
/// bytes. A view of a resource lives as long as the resource: when the
/// title releases it, its entries are freed for reuse under a new
/// generation, so descriptors (and host slots made from them) naming the
/// old one go stale instead of naming whatever is made at the same address
/// next.
///
/// Views without a resource object have nothing that releases them, and a
/// title copies descriptors as bytes, so nothing says when the last
/// descriptor naming an entry is gone: such entries were kept for the run.
/// The title writes some 14,000 constant buffer views a frame,
/// each at the address its constants have that frame: 2,450,139 entries
/// after four minutes of play, 1,047 MB with the index, and 11,000 more
/// every second (run 65). So the two kinds that carry an address are not
/// entries any more: their records name them whole ([`constant_words`],
/// [`placed_words`]), and the table holds only what is bounded: views of
/// resource objects (freed with the resource), samplers (as many as there
/// are sampler states), and the shapes of placed views (their descriptions
/// without the address: as many as the title has kinds of textures and
/// buffers, however often it moves them).
/// `VICTORY_VIEW_INLINE=0`: every view is an entry, as before.
/// Fast non-cryptographic 64-bit hasher for internal view/shape lookup maps
/// (keeps lock hold times O(1) without extra crate dependencies).
#[derive(Default)]
pub(crate) struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.0;
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            let v = u64::from_ne_bytes(c.try_into().expect("8-byte chunk"));
            h = (h.rotate_left(5) ^ v).wrapping_mul(K);
        }
        for &b in chunks.remainder() {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.0 = h;
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}

pub(crate) struct Views {
    /// Each entry's view and generation.
    pub(super) list: Vec<(View, u32)>,
    pub(super) index: FastMap<View, u32>,
    /// Entries naming each resource.
    pub(super) by_resource: FastMap<usize, Vec<u32>>,
    pub(super) free: Vec<u32>,
    /// Entries of views that no resource releases (constant buffer views
    /// and views of placed memory that did not fit a record), oldest first,
    /// with the generation each was made at: past [`ownerless_cap`] the
    /// oldest is freed, so they cannot grow for the whole run.
    pub(super) ownerless: std::collections::VecDeque<(u32, u32)>,
}

/// Append-only table of placed-view shapes, kept under its own `RwLock` so
/// frequent `PLACED` lookups across recording threads never stall behind
/// `VIEWS` resource-creation or `forget` writes.
pub(crate) struct ViewShapes {
    /// The shapes of views of placed memory, and where each is.
    pub(super) shapes: Vec<Shape>,
    pub(super) shape_index: FastMap<Shape, u32>,
}

/// A host descriptor observed by the eviction scan.
#[cfg(windows)]
pub(crate) struct EvictionSlot {
    pub(crate) heap: usize,
    pub(crate) heap_id: u64,
    pub(crate) index: u32,
    pub(crate) indexed: bool,
    pub(crate) key: u64,
}


/// A shader view or sampler as the title described it (descriptions in the
/// host's layout, kept as words), for the host to build its own from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum View {
    /// Constant buffer: GPU address and size.
    Constant(u64, u32),
    /// Shader resource: resource, description (none: the resource's own).
    Shader(usize, Option<[u32; 10]>),
    /// Unordered access: resource, counter resource, description.
    Unordered(usize, usize, Option<[u32; 10]>),
    Sampler([u32; 13]),
    /// The console's own sampler description: flags, filters per axis,
    /// addressing, LOD and anisotropy settings, border color, then
    /// console-only tuning words.
    ConsoleSampler([u32; 27]),
    /// A view of memory without a resource object: whether it is unordered
    /// access, the resource description, then the view's (the plain one
    /// followed by the memory address and console fields).
    Placed(bool, [u32; 14], [u32; 16]),
}


pub(crate) type FastMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<FxHasher>>;

/// A view of placed memory without its address: whether it is unordered
/// access, the resource description, and the view's words but the two that
/// hold the address (10 and 11).
pub(crate) type Shape = (bool, [u32; 14], [u32; 14]);


pub(crate) const HEAP_IIDS: [Iid; 4] = [
    guid(
        0x8efb471d,
        0x616c,
        0x4f49,
        [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

pub(crate) const VIEWS_KIND: u32 = 0;

pub(crate) const SAMPLERS: u32 = 1;

pub(crate) const SHADER_VISIBLE: u32 = 1;

/// Pages [`sync_heaps`] gives a thread at a time.
#[cfg(windows)]
pub(crate) const SYNC_PAGES: usize = 8;

/// Records [`sync_heaps`] gives a thread at a time.
#[cfg(windows)]
pub(crate) const SYNC_AT_A_TIME: usize = 256;

/// With `VICTORY_SYNC_FINE=1`: pages and records [`sync_heaps`] gives a thread
/// at a time.
#[cfg(windows)]
pub(crate) const SYNC_PAGES_FINE: usize = 2;

#[cfg(windows)]
pub(crate) const SYNC_AT_A_TIME_FINE: usize = 64;

pub(crate) const RTV_TAG: u32 = u32::from_le_bytes(*b"vRTV");

const _: () = assert!(size_of::<RtvRecord>() <= 112);

pub(crate) const DSV_TAG: u32 = u32::from_le_bytes(*b"vDSV");

pub(crate) const VIEW_TAG: u32 = u32::from_le_bytes(*b"vVIE");

/// A record is the tag and two words, `i` and `generation` (the host keeps
/// them as one 64-bit key per slot). The top two bits of `generation` say
/// what the other 62 bits are: 0, entry `i` of the table at that
/// generation; [`CONSTANT`], a constant buffer view, whole; [`PLACED`], a
/// view of placed memory: its address and the number of its shape.
pub(crate) const KIND_SHIFT: u32 = 30;

/// Table generations stay below the kind bits (and above 0).
pub(crate) const GENERATIONS: u32 = (1 << KIND_SHIFT) - 1;

pub(crate) const CONSTANT: u32 = 1;

pub(crate) const PLACED: u32 = 2;

/// Bits of a constant buffer view's address in its record: any address a
/// program can have. The 15 bits above them are its size.
pub(crate) const CONSTANT_ADDRESS_BITS: u32 = 47;

/// Bits of a placed view's address in its record: placed memory is title
/// memory, which lies below 1 TiB. The 22 bits above them number its shape.
pub(crate) const PLACED_ADDRESS_BITS: u32 = 40;

pub(crate) const SHAPES: usize = 1 << (62 - PLACED_ADDRESS_BITS);

#[cfg(windows)]
pub(super) const SHAPE_ADDR_UNSET: u64 = 0;

#[cfg(windows)]
pub(super) const SHAPE_ADDR_NONE: u64 = 1;

#[cfg(windows)]
pub(super) const SHAPE_ADDR_FALLBACK: u64 = 2;

#[cfg(windows)]
pub(crate) const SHAPE_ADDR_CHUNK: usize = 1024;

#[cfg(windows)]
pub(crate) const SHAPE_ADDR_CHUNKS: usize = SHAPES / SHAPE_ADDR_CHUNK;

/// Shapes each thread keeps of [`ViewShapes`], by number and by shape: a
/// slot each, taken over by whichever comes to it next.
pub(crate) const CACHED: usize = 1024;

const _: () = assert!(object::slots(&FUNCTIONS) >= object::console_slots::DESCRIPTOR_HEAP);


/// Nanoseconds threads waited for a lock another thread held, since the
/// last 5-second line: the queue of textures picked by index's
/// (`host::TextureQueue`) by the texture pass's thread and by the others
/// (the threads that note slot writes in it), then the table of views'
/// ([`VIEWS`]) likewise. Only waits are counted: a lock taken at once costs
/// nothing here (`try_lock` first).
pub(crate) static LOCK_WAITS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last 5-second line, by [`queue_site`]: the times the texture
/// queue's lock was taken; the nanoseconds threads waited for it; the
/// nanoseconds it was held by the places that hold it for many slots at a
/// time (the slots due, slots made due, stale views); and the times it was
/// not taken because what was asked would have changed nothing
/// (`host::QueueMarks`).
pub(crate) static QUEUE_LOCK: [[std::sync::atomic::AtomicU64; queue_site::COUNT]; 4] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; queue_site::COUNT] }; 4];

/// Shader-visible heaps by address range, for mirroring descriptor writes:
/// start, end, heap.
#[cfg(windows)]
///
/// Held shared while a heap found here is used (by every thread that writes
/// descriptors, and by [`sync_heaps`]), alone only where heaps come and go.
pub(crate) static SHADER_HEAPS: std::sync::RwLock<Vec<(u64, u64, usize)>> = std::sync::RwLock::new(Vec::new());

/// The thread's work: rounds asked for, rounds done.
#[cfg(windows)]
pub(crate) static SYNC_ROUNDS: (std::sync::Mutex<(u64, u64)>, std::sync::Condvar) = (std::sync::Mutex::new((0, 0)), std::sync::Condvar::new());

/// Pages [`sync_heaps`] read in place of which a part could not be read
/// ([`sync_in_place`]), since the last frame line.
#[cfg(windows)]
pub(crate) static SYNC_SHORT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Of those mirrored, since the last frame line: no view, a view of an object,
/// another, a sampler; waited and no draw came.
#[cfg(windows)]
pub(crate) static SYNCED_KINDS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Since the last frame line, of [`sync_heaps`]: changed pages of placed
/// shader-visible heaps looked at, slots on them, slots whose record was
/// not the one last seen and was mirrored, the microseconds it took; then
/// new records left to the draws that read them through a table, and new
/// records that waited for one ([`host::HostHeap::copied_wait`]); and the
/// microseconds submissions waited for it ([`sync_aside`]).
#[cfg(windows)]
pub(crate) static SYNCED: [std::sync::atomic::AtomicU64; 7] = [const { std::sync::atomic::AtomicU64::new(0) }; 7];

/// The same, of [`SYNCED`]'s pages: those in view memory that was guarded;
/// bytes read; nanoseconds asking what was written, reading it and comparing
/// it with what was last seen, making views.
#[cfg(windows)]
pub(crate) static SYNC_SPLIT: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Read far more often than written: every slot a draw reads through a
/// table is looked up here, on several recording threads at once in the
/// world. Readers share it; only a view not seen before (a new table entry)
/// and a released resource take it alone.
pub(crate) static VIEWS: std::sync::OnceLock<std::sync::RwLock<Views>> = std::sync::OnceLock::new();

pub(crate) static VIEW_SHAPES: std::sync::OnceLock<std::sync::RwLock<ViewShapes>> = std::sync::OnceLock::new();

/// Views named whole in their records since the start: constant buffer
/// views, views of placed memory (for the memory line).
pub(crate) static NAMED_WHOLE: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

// Append-only lock-free side table mapping placed shape index to its address rule.
#[cfg(windows)]
pub(crate) static SHAPE_ADDR_CACHE: [std::sync::OnceLock<Box<[std::sync::atomic::AtomicU64; SHAPE_ADDR_CHUNK]>>; SHAPE_ADDR_CHUNKS] =
    [const { std::sync::OnceLock::new() }; SHAPE_ADDR_CHUNKS];

/// Title slots (their handles) written with a view of a texture object
/// that had no host copy then, by texture. A title texture gets its host
/// copy on first use (`resource.rs` `Hosted`), and the title
/// writes each texture's views into its view heap when it creates the
/// texture: making those host slots would make every host copy at once.
/// They are made when the texture is: translated shaders index the heap
/// directly, so a slot is not always made again by the draw that reads it.
#[cfg(windows)]
pub(crate) static WAITING: std::sync::Mutex<std::collections::BTreeMap<usize, Vec<u64>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Textures given their host copy since [`make_waiting`] last ran.
#[cfg(windows)]
pub(crate) static MADE_LATE: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// Lock-free mirror of `!MADE_LATE.is_empty()` so [`make_waiting`] skips
/// locking on submissions with no newly-made textures.
#[cfg(windows)]
pub(crate) static HAS_MADE_LATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// IUnknown 3, object 4, device child 1, heap 3.
pub(crate) static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<DESCRIPTOR_HEAP, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = desc as *const (); // 0x40
    f[9] = start as *const (); // 0x48 CPU
    f[10] = start as *const (); // 0x50 GPU
    Table(f)
};
