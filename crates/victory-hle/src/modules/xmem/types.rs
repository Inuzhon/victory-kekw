use super::*;

/// `MEMORY_BASIC_INFORMATION` (the console's first 0x30 bytes are the
/// same), then the XMem flags and tag.
#[repr(C)]
pub struct BasicInformation {
    pub(super) host: MEMORY_BASIC_INFORMATION,
    pub(super) flags: u64,
    pub(super) tag_code: u32,
    pub(super) tag: [u8; 4],
}

/// The layout and the base to release, just below the pointer handed out.
/// A null reservation marks a block from the host heap.
pub(crate) struct AllocHeader {
    pub(super) layout: Layout,
    pub(super) reservation: *mut c_void,
}

pub(crate) struct Section {
    pub(super) handle: HANDLE,
    pub(super) pages: usize,
    /// Kept until the final page token or view owner goes. Dropping it
    /// requests deletion only after the section handle and views are gone.
    pub(super) backing: Option<File>,
    /// Pagefile sections made with `SEC_RESERVE` need each mapped view
    /// committed. File sections and Wine's `SEC_COMMIT` sections do not.
    pub(super) reserved: bool,
    /// A view of the whole section, kept ([`Section::window`]); 0 if the
    /// host gave none.
    pub(super) window: OnceLock<usize>,
    /// A bit per page: committed, as far as [`Section::window`] asked.
    pub(super) committed: Box<[std::sync::atomic::AtomicU64]>,
}

/// Where a page lives, or what a view starts with: a section and a page
/// index in it.
#[derive(Clone)]
pub(crate) struct Slice {
    pub(super) section: Arc<Section>,
    pub(super) index: usize,
}

#[derive(Default)]
pub(crate) struct Physical {
    /// Mapped views by address: their length and what they show.
    pub(super) views: BTreeMap<usize, (usize, Slice)>,
    /// Placeholders that are some view's own, left by its unmapping: address
    /// and length. The title may have joined one with others since.
    pub(super) holes: HashMap<usize, usize>,
}

/// The title's pages by number.
pub(crate) struct Pages {
    pub(super) next_page: usize,
    pub(super) pages: HashMap<usize, Slice>,
}

/// Where the title sees its pages: [`Physical::views`] the other way.
/// Locked apart from them, and only for a moment ([`PAGES`]).
#[derive(Default)]
pub(crate) struct Shown {
    /// The addresses that show a page, by the page's section and index.
    /// Views of more than [`SHORT`] pages are in `long`.
    pub(super) pages: HashMap<(usize, usize), Vec<usize>>,
    /// Address, bytes, section, first page.
    pub(super) long: Vec<(usize, usize, usize, usize)>,
}

/// [`PHYSICAL`] held, and [`HOLDING`] said while it is.
pub(crate) struct Held(pub(crate) MutexGuard<'static, Physical>);

impl std::ops::Deref for Held {
    type Target = Physical;
    fn deref(&self) -> &Physical {
        &self.0
    }
}

/// A view of our own on consecutive slices of one section, committed and
/// writable, unmapped when dropped.
pub(crate) struct View {
    pub(super) at: MEMORY_MAPPED_VIEW_ADDRESS,
    pub(super) len: usize,
    /// Keeps the section and its delete-on-close file alive for the view.
    #[expect(dead_code, reason = "held for the mapped view")]
    pub(super) owner: Arc<Section>,
}

/// Bytes `[offset, offset + len)` of physical pages, writable in place
/// until dropped: DirectStorage decodes into it instead of a buffer it
/// would then copy.
pub(crate) struct PageWindow {
    pub(super) view: Window,
    pub(super) within: usize,
    pub(super) len: usize,
}

/// Counts a mapping call when dropped.
pub(crate) struct Costed {
    pub(super) started: std::time::Instant,
    /// `None`: a copy of mappings.
    pub(super) pages: Option<usize>,
    pub(super) waited: u64,
}

/// A range of a page-mapping copy for [`alias_all`]: `len` bytes at `to`
/// to show what `from` shows (0: unmapped); `constant`: every page of it
/// shows the one page at `from` (the copy's pages mapped from one pool
/// page, which come a page a range).
pub(crate) struct Alias {
    pub(super) to: usize,
    pub(super) from: usize,
    pub(super) len: usize,
    pub(super) constant: bool,
}

/// Counts the time a mapping call of the title's takes, as long as it lives.
/// More than a quarter of a window, and the calls are what loading waits for
/// (one thread of the title's makes them); less than a twentieth, they are
/// not any more.
pub(crate) struct Busy(pub(crate) std::time::Instant);

impl Busy {
    pub(crate) fn begin() -> Busy {
        Busy(std::time::Instant::now())
    }
}

/// A page of address space to unmap and, with a slice, map anew.
pub(crate) struct Op {
    pub(super) at: usize,
    pub(super) slice: Option<Slice>,
    /// A view of this page alone is there, to be unmapped.
    pub(super) had: bool,
    /// The placeholder is the page's own (or will be, after the unmapping).
    pub(super) own: bool,
}

/// The oldest layout we know; newer titles pass other flag values (Minecraft
/// 0x20000001) and read the same leading fields. Newer titles' has more
/// after it ([`WorkingSetTail`]).
#[repr(C)]
#[derive(Debug, Default)]
pub struct WorkingSet {
    pub title_limit: usize,
    pub title_used: usize,
    pub tools_limit: usize,
    pub tools_used: usize,
    pub stack_used: u32,
    pub physical_pages: u32,
    pub gpu_optimal_limit: usize,
    pub gpu_optimal_used: usize,
    pub tools_gpu_optimal_limit: usize,
    pub tools_gpu_optimal_used: usize,
    pub kernel_pool_used: u32,
    pub kernel_pool_limit: u32,
}

/// The fields newer statistics have after `KernelPoolLimit`
/// (0x78 bytes in all): DirectStorage and preserved frame-buffer memory,
/// the peak of what the title used, page-table sizes, two reserved words.
/// The structure has no size field, so these are written only for a title
/// whose runtime stub is at least [`WORKING_SET_TAIL_BUILD`]; one built
/// with an older stub may pass only the first 0x50 bytes.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct WorkingSetTail {
    pub direct_storage_used: u32,
    pub frame_preserve_bytes: u32,
    pub title_used_peak: usize,
    pub gpu_page_table_bytes: u32,
    pub cpu_page_table_bytes: u32,
    pub reserved: [usize; 2],
}

/// `XMEM_OPTION`: an option and its value.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MemOption {
    pub option: u32,
    pub value: u64,
}


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GpuProtection {
    ReadOnly,
    Clear,
    Keep,
}

pub(crate) enum Window {
    /// In the section's own view, which the section holds.
    Kept(usize, #[expect(dead_code, reason = "held for the view")] Arc<Section>),
    Own(View),
}

/// The system calls that change a mapping, as [`MAPPING`] counts them.
#[derive(Clone, Copy)]
pub(crate) enum Call {
    Unmap = 7,
    Split = 9,
    Map = 11,
    Commit = 13,
}

/// What is counted of the views in our books alone, since the start: the
/// fields of the streaming log's M line after the mapping costs, in this
/// order (there since the last line), then how many there are now.
#[derive(Clone, Copy)]
pub(crate) enum Soft {
    /// Views noted with no view of the host's.
    Noted = 0,
    /// Let go before anything touched them: no map, no unmap.
    Gone = 1,
    /// Made views of the host's.
    Real = 2,
    /// Of the noted: by the title's own mapping calls.
    NotedPool = 3,
    /// By the GPU's page-mapping copies.
    NotedCopies = 4,
    /// Of those made real: by a fault of code in the title's main image.
    FaultTitle = 5,
    /// By a fault of other code (ours, a library's, the system's).
    FaultOther = 6,
    /// Asked for by the GPU side ahead of a touch through the kernel.
    Asked = 7,
    /// By a call of the title's about the memory.
    TitleCall = 8,
    /// Reads of the GPU side served from the pages.
    Reads = 9,
    /// Their bytes.
    ReadBytes = 10,
}

/// What made a view in our books alone a view of the host's.
#[derive(Clone, Copy)]
pub(crate) enum Touch {
    /// An access that faulted, of the code at this address.
    Fault(usize),
    /// The GPU side, ahead of a touch through the kernel.
    Asked,
    /// A call of the title's about the memory.
    TitleCall,
}


pub(crate) type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;

pub(crate) type FreeRoutine = extern "system" fn(*mut c_void, u64);


pub(crate) const MIB: usize = 1 << 20;

// Console additions to the host's flags.
/// 2 MiB pages; the host reads this bit as large pages, which need a
/// privilege.
pub(crate) const PAGES_2M: u32 = 0x2000_0000;

/// With `PAGES_2M`: 64 KiB pages; the host reads it as AWE memory.
pub(crate) const PAGES_64K_BIT: u32 = 0x40_0000;

pub(crate) const PAGES_64K: u32 = PAGES_2M | PAGES_64K_BIT;

/// The host's protection constants and `PAGE_GUARD`. Above them the console
/// adds GPU access bits (0x800-0x40000). Write-combining and uncached are
/// dropped too: our GPU side reads this memory through the CPU.
pub(crate) const HOST_PROTECTION: u32 = 0x1ff;

/// Official `winnt.h` / Xbox GDK GPU page-protection bits in `XMemVirtualAlloc`'s
/// `protect` argument. Any region carrying a read-only GPU protection bit
/// (`READONLY`, `EXECUTE`, `EXECUTE_READ`) and neither writable bit
/// (`READWRITE`, `EXECUTE_READWRITE`) cannot be written by shaders on console
/// hardware. (`PAGE_GRAPHICS_NOACCESS`, 0x800, is intentionally excluded
/// because titles pass `PAGE_NOACCESS | PAGE_GRAPHICS_NOACCESS` on empty
/// `MEM_RESERVE_PLACEHOLDER` reservations before replacing sub-ranges.)
pub(crate) const PAGE_GRAPHICS_NOACCESS: u32 = 0x0000_0800;

pub(crate) const PAGE_GRAPHICS_READONLY: u32 = 0x0000_1000;

pub(crate) const PAGE_GRAPHICS_READWRITE: u32 = 0x0000_2000;

pub(crate) const PAGE_GRAPHICS_EXECUTE: u32 = 0x0000_4000;

pub(crate) const PAGE_GRAPHICS_EXECUTE_READ: u32 = 0x0000_8000;

pub(crate) const PAGE_GRAPHICS_EXECUTE_READWRITE: u32 = 0x0001_0000;

pub(crate) const PAGE_GRAPHICS_RO_MASK: u32 =
    PAGE_GRAPHICS_READONLY | PAGE_GRAPHICS_EXECUTE | PAGE_GRAPHICS_EXECUTE_READ;

pub(crate) const PAGE_GRAPHICS_RW_MASK: u32 = PAGE_GRAPHICS_READWRITE | PAGE_GRAPHICS_EXECUTE_READWRITE;

pub(crate) const HOST_PAGE: usize = 4096;

/// XMem flags of memory both processors reach: all of ours.
pub(crate) const GRAPHICS: u64 = 3;

/// XMem flag bit of 32-bit graphics memory.
pub(crate) const ADDRESS_32BIT: u64 = 4;

/// `XMEM_2MB_ALIGN`: a 2 MiB-aligned address, whatever the page size.
pub(crate) const ALIGN_2M: u64 = 0x40;

/// The host's write watching (not in windows-sys' memory module).
pub(crate) const MEM_WRITE_WATCH: u32 = 0x20_0000;

/// The last address bit the GPU's by-address directory reaches
/// (`victory_shader::emit::MEMORY_PAGES` = 2^21 pages of 64 KiB = 128 GiB).
/// Title memory above it is read as 0 by shaders that reach it by address
/// (page 0x1fffff, "pages that had no copy"); placed there it loses vehicle
/// panels and faces (#218). Kept here: this crate does not depend on the shader crate.
pub(crate) const TITLE_TOP_BITS: u32 = 37;

// `XMemAlloc` attributes: alignment as log2 (5 bits at 24, 4 bytes and up
// from 2), then the memory type, then bit 33: a 32-bit address.
pub(crate) const ALIGNMENT_SHIFT: u64 = 24;

pub(crate) const ALLOC_32BIT: u64 = 1 << 33;

/// Round the header up so the prefix can also serve as a block alignment.
pub(crate) const HEADER: usize = size_of::<AllocHeader>().next_power_of_two();

/// `XALLOC_ATTRIBUTES.MemoryType` (4 bits at 29): 0 is
/// `XALLOC_MEMTYPE_HEAP_CACHEABLE`, every other type graphics or physical
/// memory.
pub(crate) const MEMORY_TYPE_SHIFT: u64 = 29;

/// `XALLOC_ATTRIBUTES.PageSize` (2 bits at 14): `XALLOC_PAGESIZE_2MB`.
pub(crate) const PAGE_SIZE_SHIFT: u64 = 14;

pub(crate) const PAGE_SIZE_2MB: u64 = 2;

pub(crate) const PAGE: usize = 64 << 10;

/// The first page number given out; 0 stays unused.
pub(crate) const FIRST_PAGE: usize = 0x10_0000;

/// Numbers from here on do not survive the title's 21-bit `number >> 4`
/// ([`FRAMES`]).
pub(crate) const PAGE_LIMIT: usize = 1 << 25;

/// Pages of a view noted page by page in [`Shown::pages`].
pub(crate) const SHORT: usize = 64;

/// Page numbers count 4 KiB frames, so a 64 KiB page's is a multiple of
/// 16: the title keeps them as 21-bit `number >> 4` and rebuilds
/// them with `<< 4` (128 GiB of pages at most).
pub(crate) const FRAMES: usize = PAGE >> 12;

/// Pages changed under the locks at once.
pub(crate) const GROUP: usize = 64;

/// Threads while the title streams fast: they stand in the host's queue side
/// by side, each for a millisecond or two a page in the world's first seconds.
pub(crate) const WIDE: usize = 16;

/// The title's own mapping calls keep their views in our books alone
/// ([`soft_views`]).
pub(crate) const SOFT_POOL: u8 = 1;

/// The GPU's page-mapping copies do.
pub(crate) const SOFT_COPIES: u8 = 2;

/// The pieces of [`LAZY_AT`], as a shift of the address.
pub(crate) const LAZY_PIECE: u32 = 28;

pub(crate) const SOFT_FIELDS: usize = 11;

/// A runtime stub build (26100.9661) whose titles read the
/// longer statistics. Between the title's build (26100.7901) and this one
/// the length is not known.
pub const WORKING_SET_TAIL_BUILD: u64 = (26100 << 32) | 9661;


/// Standard memory the title has handed to the system.
pub(crate) static TRANSFERRED: AtomicUsize = AtomicUsize::new(0);

/// Address space kept free for the title in [4 GiB, 2^37) from the start
/// (`VICTORY_TITLE_SPARE_MB`, 8,192 by default, 0: none). On some PCs the
/// window is full by the time the title asks for its 6.5 GB heap
/// (`XMemVirtualAlloc refused size=6538919936 ... os error 8`, then the
/// crash at +0x1e6c284): reservations made after ours take it. The spare
/// is given back and the title's request is tried again.
pub(crate) static TITLE_SPARE: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

/// Address space below 4 GiB kept for the title's 32-bit reservations
/// (`VICTORY_LOW_SPARE_MB`, 512 by default, 0: none), as [`TITLE_SPARE`] is
/// above. With frame generation on, Streamline, NGX and the driver load and
/// allocate before the title's first reservations, and on one PC (#4043,
/// Series S, RTX 4080) they left 81 free runs below 4 GiB, the largest 9 MB:
/// the title's 185 MB 32-bit reservation was refused and it stopped at its
/// breakpoint (+0x19f4f58) before its window opened. Taken from the top
/// (MEM_TOP_DOWN): the title's own walk fills from the bottom. Given back on a
/// refusal.
pub(crate) static LOW_SPARE: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

/// Blocks [`XMemAllocDefault`] took from [`XMemVirtualAlloc`], each a whole
/// reservation: [`XMemFreeDefault`] releases these and gives the others
/// back to the heap.
pub(crate) static VIRTUAL_BLOCKS: LazyLock<Mutex<std::collections::HashSet<usize>>> =
    LazyLock::new(Default::default);

/// An explicitly configured directory for Wine's sparse physical-page
/// section files. Set before title code starts.
pub(crate) static PAGE_FILES: OnceLock<PathBuf> = OnceLock::new();

/// Taken after [`PHYSICAL`] where both are.
pub(crate) static SHOWN: LazyLock<RwLock<Shown>> = LazyLock::new(Default::default);

/// The views, changed by the title's mapping calls; held for as long as
/// those take (the host maps, commits and unmaps under it).
pub(crate) static PHYSICAL: LazyLock<Mutex<Physical>> = LazyLock::new(Default::default);

/// The title's pages. Apart from the views: DirectStorage looks pages up at
/// every request, from 24 workers, and used to wait there for the title's
/// mapping calls (12,000 waits of 1 to 170 ms in a load of 90 s). Written
/// only where the title allocates or frees pages. Taken after [`PHYSICAL`]
/// where both are.
pub(crate) static PAGES: LazyLock<RwLock<Pages>> = LazyLock::new(|| {
    RwLock::new(Pages {
        // Page numbers are opaque to titles.
        next_page: FIRST_PAGE,
        pages: HashMap::new(),
    })
});

/// What the title's mapping calls cost since the last asking, for the
/// streaming log, counted only while that log is on: calls, pages,
/// milliseconds in all, the longest one's and waiting for the lock; the same
/// of the GPU's page-mapping copies ([`map_aliases`], or [`map_alias`]
/// called alone; calls and milliseconds); by system call (unmap, split, map,
/// commit) how many and their milliseconds; and of the pages those copies
/// map, how many, and how many of them show the section page after the one
/// the page before them shows (what one view could show with it:
/// [`alias_runs`]).
///
/// (A copy of mappings was counted twice, once as the batch and once per
/// range, when one thread maps: the streaming log's copies' calls and
/// milliseconds were up to twice what they were.)
pub(crate) static MAPPING: [std::sync::atomic::AtomicU64; 17] = [const { std::sync::atomic::AtomicU64::new(0) }; 17];

/// The title's reservations of 64 KiB pages for 32-bit graphics memory:
/// base and bytes (one, of 185 MB, in the game).
pub(crate) static LOW_RESERVATIONS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// Pages given another place in their section so far by [`arrange`], and
/// the times it found a page that was not fresh.
pub(crate) static ARRANGED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Page mappings left alone ([`remap_same`]): calls and pages, since the start.
pub(crate) static REMAP_SAVED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Of the window under way: when it began, the nanoseconds spent mapping in
/// it; and whether the last one was busy.
pub(crate) static BUSY: (Mutex<Option<std::time::Instant>>, AtomicU64, std::sync::atomic::AtomicBool) =
    (Mutex::new(None), AtomicU64::new(0), std::sync::atomic::AtomicBool::new(false));

/// The views in our books that are no host mapping yet: address, bytes and
/// what they show. Written with [`PHYSICAL`] held (after it); read without
/// it, so that the many questions and reads of the GPU side about title
/// memory cost no wait behind a mapping call.
pub(crate) static LAZY: LazyLock<RwLock<BTreeMap<usize, (usize, Slice)>>> = LazyLock::new(Default::default);

/// How many views [`LAZY`] holds: none, and nothing is asked of it.
pub(crate) static LAZY_N: AtomicUsize = AtomicUsize::new(0);

/// How many views in [`LAZY`] touch each 256 MiB of the first 2^40 bytes
/// (where the title's memory is): what lies in a piece with none (the
/// title's heaps, which the GPU side reads far more often than its views)
/// is no question to [`LAZY`], which costs a lock and a search.
pub(crate) static LAZY_AT: [std::sync::atomic::AtomicU32; 1 << 12] = [const { std::sync::atomic::AtomicU32::new(0) }; 1 << 12];

pub(crate) static SOFT_N: [AtomicU64; SOFT_FIELDS] = [const { AtomicU64::new(0) }; SOFT_FIELDS];

/// The last access that made a view real by a fault: its address and the
/// code's, for a fault of the title's main image and for one of other code
/// (0: none yet). Said in the log's line, not from the fault handler.
pub(crate) static LAST_FAULT: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];

/// Hysteresis set per memory type and heap size, as the title set it.
pub(crate) static HYSTERESIS: Mutex<BTreeMap<(u32, bool), usize>> = Mutex::new(BTreeMap::new());

/// Heap names the title set, by heap.
pub(crate) static HEAP_NAMES: Mutex<BTreeMap<usize, String>> = Mutex::new(BTreeMap::new());
