//! Title memory as the card's own memory: a host heap opened on memory
//! the title already has, and a buffer placed in it, so that shaders read
//! and write the title's bytes themselves and no host copy stands between
//! (the console's one memory). This file holds the two openings Direct3D
//! has, a probe that says what this PC's driver makes of them
//! (`VICTORY_INPLACE_PROBE`), and a census of which title memory could be
//! opened.
//!
//! What the Direct3D runtime and the kernel answer, measured on this PC
//! with the software adapter (the rules are theirs, not the adapter's;
//! what the card's driver adds is what the probe is for):
//!
//! - `OpenExistingHeapFromAddress` takes the base address of a whole
//!   `VirtualAlloc` allocation and nothing inside it; every page must be
//!   committed and have one protection. Opening locks every page into the
//!   PC's memory at once (256 MiB never touched: 70 ms and 256 MB of
//!   working set).
//! - `OpenExistingHeapFromAddress1` (`ID3D12Device13`) takes any committed
//!   part of an allocation, with the same rule for its pages; parts may
//!   overlap, and the whole may be opened beside them. It also takes a
//!   committed view of a section.
//! - `OpenExistingHeapFromFileMapping` takes a section made with
//!   `SEC_COMMIT` and refuses one made with `SEC_RESERVE` (how `xmem`
//!   makes the title's page pool today). The heap is the section, not a
//!   view of it: views may be unmapped, mapped elsewhere or made
//!   read-only, and the section's handle closed, with the heap alive.
//!   Opening it locks nothing (256 MiB: 0.2 ms, no working set).
//! - The heap is a custom heap in the PC's memory (write-back pages, pool
//!   L0), shared and cross-adapter shared, 64 KiB aligned. A buffer in it
//!   must have `ALLOW_CROSS_ADAPTER`; unordered access beside it is taken.
//!   A texture must be row-major with one level. Tile mappings into such
//!   a heap are refused and REMOVE THE DEVICE: never call them.
//! - While a heap opened from an address stands, the title cannot
//!   decommit, release or protect the pages in it (`VirtualFree` and
//!   `VirtualProtect` fail with error 87), nor unmap a view in it. Pages
//!   outside the opened part are free to change.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

mod section;
mod stretch;
mod report;

pub use section::*;
pub(crate) use stretch::*;
pub(crate) use report::*;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, s};
use windows_sys::Win32::System::Memory as mem;

/// The unit heaps and placed buffers are cut on, and the console's page.
pub(crate) const K64: usize = 64 << 10;
/// The host's write watching (not in windows-sys' memory module).
pub(crate) const MEM_WRITE_WATCH: u32 = 0x20_0000;

/// What kind of backing `[start, start + len)` has for a direct placement, without opening
/// anything. The two openings the layer has (see the module comment) decide what a placement can
/// use: a committed part of one private allocation, or one run of one section through a view of
/// ours. A backing is not a virtual address: keying a decision by address alone is wrong once the
/// title remaps pages, so callers re-ask this after every mapping change.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Openability {
    /// Private memory, every page committed read-write in one allocation: [`place_part`] can
    /// open a part of it.
    Private,
    /// Title view memory whose bytes are one run of one section: our own view of that run could
    /// be opened (the mechanism `crate::port` uses for the sub-4-GiB graphics heap).
    View { section: usize, offset: u64 },
    /// Nothing can be opened over it; why.
    Refused(NotOpenable),
}

/// Why `[`Openability::Refused`]`: the range is not openable as a heap.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum NotOpenable {
    /// No view of title pages there, and not private memory committed read-write (reserved,
    /// decommitted, guarded, or memory of another kind).
    Unmapped,
    /// View memory whose pages are not one contiguous run of one section.
    Scattered,
    /// View memory with pages that are not mapped at all.
    Holes,
}

/// In place now: windows and their bytes, title buffers and their bytes;
/// then, since the start: asks turned down because the memory is a view
/// or not private memory committed whole, because the host refused,
/// because of [`most`]; and what was let go because its memory changed.
pub(crate) static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// A buffer placed over title memory, and its heap.
pub(crate) struct Placed {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) heap: ID3D12Heap,
    /// The host GPU address of the title memory's first byte.
    pub(crate) gpu: u64,
    /// Bytes from the buffer's first byte to the title memory's first.
    pub(crate) bias: u64,
    /// Our own view of the section when the heap was opened on one (not on private memory):
    /// held for as long as the placed buffer lives, and unmapped after it. The heap is the field
    /// above, so it is released before the view.
    pub(crate) keep: Option<std::sync::Arc<SectionView>>,
}

/// Our own mapping of one run of a title section, kept so that a heap opened on it outlives the
/// title's own views of the same pages: the title may unmap, remap or reprotect those freely
/// while our view stands, and our heap reads the section's committed pages through it. The view
/// is unmapped when the last placed buffer that holds it is dropped, after that buffer's heap.
pub(crate) struct SectionView {
    base: usize,
}

impl SectionView {

}

impl Drop for SectionView {
    fn drop(&mut self) {
        // SAFETY: our own view; every heap opened on it was released before this (the field
        // order of `Placed` and `Shadow::place` keeps the heap first).
        unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: self.base as *mut c_void }) };
    }
}

// SAFETY: a mapping may be made and unmapped on any thread.
unsafe impl Send for SectionView {}
// SAFETY: as above.
unsafe impl Sync for SectionView {}

/// The most bytes of one section run opened as a shared region: opening locks all its pages into
/// the PC's memory, so a run larger than this is cut to the placement that asked for it.
pub(crate) const REGION_MOST: u64 = 512 << 20;

/// A heap opened on our own view of one run of a section, shared by the placements whose title
/// addresses fall in it: one view and one heap per run, not per copy. The view is held here and by
/// every placed buffer made over it; the run is forgotten when the title shows other pages there.
pub(crate) struct Region {
    /// The title addresses the run is shown at, 64 KiB aligned.
    start: u64,
    end: u64,
    heap: ID3D12Heap,
    view: std::sync::Arc<SectionView>,
}

pub(crate) static REGIONS: std::sync::Mutex<Vec<Region>> = std::sync::Mutex::new(Vec::new());

/// What a heap is opened on.
pub(crate) enum From {
    /// A whole `VirtualAlloc` allocation, by its base address.
    Region(usize),
    /// A committed part of one: address and bytes.
    Part(usize, usize),
    /// A section made with `SEC_COMMIT`, by its handle.
    Section(usize),
}

// The title's views of its physical pages, as the runtime maps them: the
// census needs them to say which view memory is one run of a section (one
// placed buffer could show it) and which is scattered pages.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SectionIdentity {
    handle: usize,
    generation: u64,
    native_importable: bool,
}

pub(crate) struct Views {
    /// By address: bytes, the section's handle, the offset in it.
    views: BTreeMap<usize, (usize, usize, u64)>,
    /// The exact section generation each view names. Kept separately so
    /// the existing alias bookkeeping remains keyed by the host handle.
    identities: BTreeMap<usize, SectionIdentity>,
    /// By section and byte offset of a 64 KiB page: the address of that
    /// page in every view that shows it. A write through one view of a
    /// page is a write of the bytes every other view shows
    /// (`crate::watch` guards them all).
    pages: BTreeMap<(usize, u64), Vec<usize>>,
    /// Of those, how many are shown more than once.
    pages_twice: usize,
    /// Sections by handle: bytes, whether native GPU imports are safe, and
    /// a generation that distinguishes a recycled numeric handle.
    sections: Vec<(usize, u64, bool, u64)>,
    next_generation: u64,
    /// Our own view of a whole section, by its handle (0: the host gave
    /// none), made when first asked for ([`beside`]) and kept.
    whole: Vec<(usize, usize)>,
}

/// Read by many threads at once (write faults, landings), changed when the
/// runtime maps or unmaps.
pub(crate) static VIEWS: std::sync::RwLock<Views> = std::sync::RwLock::new(Views {
    views: BTreeMap::new(),
    identities: BTreeMap::new(),
    pages: BTreeMap::new(),
    pages_twice: 0,
    sections: Vec::new(),
    next_generation: 0,
    whole: Vec::new(),
});

pub(crate) static VIEWS_MIN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);
pub(crate) static VIEWS_MAX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub(crate) static PAGES_TWICE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How the views cover `[at, at + len)`.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Cover {
    /// No view holds its first byte.
    None,
    /// Views hold a part of it only.
    Holes,
    /// Views hold all of it, from more than one place.
    Scattered,
    /// All of it is one run of one section: the section and the offset of
    /// `at` in it.
    Run(usize, u64),
}

/// A duplicated handle to one exact, native-import-eligible section
/// generation. Keeping the duplicate through the mapping call prevents
/// handle reuse between checking eligibility and importing the backing.
pub(crate) struct NativeStretch {
    pub(crate) first: usize,
    pub(crate) bytes: usize,
    pub(crate) section: windows_sys::Win32::Foundation::HANDLE,
    pub(crate) offset: u64,
}

impl Drop for NativeStretch {
    fn drop(&mut self) {
        // SAFETY: the duplicate made by [`native_stretch`].
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.section) };
    }
}

/// A queue, a list and a fence of the probe's own on `device`: nothing of
/// the host's submissions is touched.
pub(crate) struct Rig {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    done: u64,
    event: HANDLE,
}

impl Drop for Rig {
    fn drop(&mut self) {
        // SAFETY: our event.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.event);
        }
    }
}

impl Rig {

}

/// What the probe found. The lines are the whole account; the flags are
/// what the stages build on.
#[derive(Default)]
pub(crate) struct Probe {
    pub(crate) lines: Vec<String>,
    /// A part of private, write-watched memory opens, a buffer in it shows
    /// the memory's bytes to the GPU, also those the CPU wrote afterwards.
    pub(crate) part_reads: bool,
    /// What the GPU writes there (a copy, and a shader through unordered
    /// access) the CPU reads at the memory's address.
    pub(crate) part_writes: bool,
    /// The same two for a committed section, through a view of it.
    pub(crate) section_reads: bool,
    pub(crate) section_writes: bool,
    /// The section's heap outlives the view: the GPU's write with no view
    /// mapped shows in a view mapped afterwards.
    pub(crate) section_outlives_views: bool,
    /// A section made with `SEC_RESERVE` (as `xmem` makes the page pool)
    /// was refused.
    pub(crate) reserved_section_refused: bool,
}

// The census: which of the title memory that has host copies today could
// be opened, and by which opening.

/// Counts and bytes by kind, in the order of [`KINDS`].
#[derive(Default, Clone, Copy)]
pub(crate) struct Tally([(u64, u64); 6]);

pub(crate) const KINDS: [&str; 6] = [
    "private, committed whole (a part can be opened)",
    "view memory, one run of a section (one placed buffer)",
    "view memory, scattered pages",
    "view memory with unmapped pages",
    "private but not committed whole, or guarded",
    "other",
];

#[cfg(test)]
pub(crate) mod tests;
