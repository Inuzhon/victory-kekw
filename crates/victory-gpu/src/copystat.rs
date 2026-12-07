//! Diagnostics: where the submission copies of title memory go (which
//! ranges, how often, of what memory) and what limits their rate, logged
//! with the frame-rate line. `VICTORY_COPY_MODE=plain` copies without the
//! mapped-page guard, `none` skips the copies (both for timing only).

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering::Relaxed};

mod count;
mod memory;
mod time;

pub(crate) use count::*;
pub(crate) use memory::*;
pub(crate) use time::*;

/// Counters since the last line.
pub(crate) enum C {
    Submissions,
    Copies,
    CopyBytes,
    Refreshes,
    RefreshBytes,
    Skipped,
    SkippedBytes,
    Runs,
    RunUs,
    Queries,
    QueryUs,
    MoveUs,
    Unmapped,
    /// Write-watch askings and their time.
    Watches,
    WatchUs,
    /// Bytes of watched ranges checked, and of those found unchanged.
    Checked,
    Unchanged,
    /// Copies that met an unmapped page.
    Fallbacks,
    /// Writes taken by the guard on view memory.
    GuardFaults,
    /// Texture bytes detiled after a watched write; hashed; detiled after a
    /// hash change.
    TexWatched,
    TexHashed,
    TexChanged,
    /// Changes of guarded textures the hash found and the guard did not see.
    TexHot,
    /// Frames presented since the last line (what the line divides by).
    Frames,
    /// Calls of list methods that record into a host list, and the
    /// nanoseconds they took, summed over the title's recording threads.
    RecordCalls,
    RecordNs,
    /// Waiting for host pipelines being made (`pipeline::make`).
    PipelineWaitUs,
    /// Dynamic descriptor slots: tables asked for, refused (no free run),
    /// and the nanoseconds of the searches.
    DynamicAsked,
    DynamicRefused,
    DynamicNs,
    /// Marker texts for device-removed data (`HostList::note`).
    NoteNs,
    /// Ranges given to shaders (steps), their snapshots, and the bytes
    /// compared after the submission.
    GpuWrites,
    SnapshotUs,
    BackCompared,
    /// Reading around unmapped pages after a failed bulk read.
    SparseUs,
    /// Guarding view memory (part of the write-watch askings' time).
    GuardUs,
    /// Bytes copied whole because their memory is neither write-watched
    /// nor a view (`Shadow::update_free`).
    WholeBytes,
    /// Submissions with ranges shaders write (they need the GPU's results
    /// before they return).
    BackSubmissions,
    /// The title's frame waits (`frame::wait`) and the time slept in them,
    /// over all its threads.
    PaceWaits,
    PaceUs,
    /// After a present: until the title's first list call and until its
    /// first submission; and from its last submission to its next present.
    UntilRecordUs,
    UntilSubmitUs,
    TailUs,
    /// Resetting host lists (`HostList::reset`).
    ResetNs,
    /// What shaders wrote: finding the 64 KiB pieces that differ, how many
    /// do, and putting them into title memory.
    BackScanUs,
    BackDiffer,
    BackSyncUs,
    /// Texture uploads recorded, and left out as unchanged.
    TexUploads,
    TexSkipped,
    /// Held submissions a present ran although their waits were not met.
    Forced,
    /// Ranges named through unordered access views by shaders that cannot
    /// store to buffers, not given to shaders as written, and their bytes.
    GpuWritesLeftOut,
    GpuWritesLeftOutBytes,
    /// Waits for memory values looked at (`list::ValueWait::met`) and the
    /// nanoseconds the looks took, on every thread.
    WaitChecks,
    WaitCheckNs,
    /// Host lists made (`Host::new_list`: for the lists a queue holds and
    /// for the parts of lists cut at waits) and the nanoseconds that took.
    HostLists,
    HostListNs,
    /// Parts of held submissions that ran while the part behind them could
    /// have run with them (its waits were met already).
    PartsTogether,
    /// Microseconds of the copies counted in `WholeBytes`.
    WholeUs,
    /// Submissions by how long the card was waited for (under 2 ms, 2-8,
    /// 8-32, longer), and the microseconds waited in each class.
    CardUnder2,
    Card2To8,
    Card8To32,
    CardOver32,
    CardUnder2Us,
    Card2To8Us,
    Card8To32Us,
    CardOver32Us,
    /// Submissions that hand nothing back to the title (no range shaders
    /// write, no value written when done), and the microseconds the card
    /// was waited for them.
    NothingBack,
    NothingBackUs,
    /// Waits for every earlier shader write recorded into host lists: for
    /// the title's barrier groups, for its barriers on buffers, and the
    /// indirect commands bounded (each a dispatch of ours between two such
    /// waits).
    WaitsForGroups,
    WaitsForBuffers,
    IndirectBounded,
    /// The title's barrier group calls by what they say of unordered
    /// access: one ends, one only begins, none named.
    GroupsEndWrites,
    GroupsBeginWrites,
    GroupsOther,
    /// Root views bound as the list bound them before, and looked up
    /// (`draw.rs` `State::root_view`, `VICTORY_ROOT_SAME`).
    RootSameHit,
    RootSameMiss,
    /// Bytes of host copy the root SRV tables asked to be brought up to
    /// date, and of those left out as an earlier tail of the list covered
    /// them (`draw.rs` `refresh_tail`, `VICTORY_ROOT_TAILS`).
    RootTailAsked,
    RootTailCovered,
    /// Windows given their side on the card late (`shadow.rs`
    /// `card_late_windows`, `VICTORY_CARD_WINDOWS_LATE`), and their bytes;
    /// and the times one due found no room.
    CardLateMoved,
    CardLateMovedBytes,
    CardLateRefused,
    /// Entries of tables not made afresh (`draw.rs` table_entry), and those of
    /// them left as they were (`VICTORY_TABLE_SAME=1`).
    TableEntries,
    TableEntriesSame,
    /// Batched clamps ended by a record shaders may have written since
    /// (`VICTORY_INDIRECT_BATCH=3`).
    BatchArgsWritten,
    /// Full waits with nothing written since the last one (`crate::draw::State::wait_needed`).
    WaitsQuiet,
    /// Read-back buffers made, given again from the pool, and the bytes
    /// of those made, after rounding (`Host::read_back_buffer`).
    ReadBacksMade,
    ReadBacksReused,
    ReadBacksMadeBytes,
    /// Constant views that found a copy of their bytes made for another
    /// (`VICTORY_CBV_ONCE`).
    CbvShared,
    /// Tables that found no dynamic slots and read a run another list made
    /// this frame from the same records at another table, and their slots
    /// (`VICTORY_SAME_TABLES`).
    FreshSameUsed,
    FreshSameUsedSlots,
    /// Full waits of the title left out for following one with only
    /// bindings since (`VICTORY_WAIT_SHARE`).
    WaitsLeftOut,
    /// The title's own unordered access barriers (in `list::barrier`), on
    /// every resource and on one; of them, and of the waits for buffers
    /// with them, those a wait for every resource in the same call covers,
    /// and those after nothing that writes since our last full wait
    /// (`VICTORY_UAV_FOLD`).
    UavGlobals,
    UavOnResources,
    UavFolded,
    UavQuiet,
}
// (Raised from 80 when the PR wave took the counters past it.)
pub(crate) const COUNTERS: usize = 128;
/// One of some sets of counters, each in lines of the processor's memory of
/// its own: a set for all threads had them wait for each other's lines at
/// every list call (what counts here is summed up for the log alone).
#[repr(align(64))]
pub(crate) struct Bank<const N: usize>([AtomicU64; N]);

/// The sets.
pub(crate) const BANKS: usize = 32;

pub(crate) static COUNT: [Bank<COUNTERS>; BANKS] = [const { Bank([const { AtomicU64::new(0) }; COUNTERS]) }; BANKS];

/// Per source range (start, length): copies, bytes, microseconds, memory type.
pub(crate) type Ranges = HashMap<(usize, usize), (u64, u64, u64, u32)>;
pub(crate) static RANGES: Mutex<Option<Ranges>> = Mutex::new(None);

/// Per range copied whole because its memory is not watched (start,
/// length): copies and microseconds.
pub(crate) static WHOLE: Mutex<Option<HashMap<(usize, usize), (u64, u64)>>> = Mutex::new(None);

/// The longest wait for the card since the last line: microseconds, and
/// what ran (lists and pipelines).
pub(crate) static LONGEST: Mutex<(u64, String)> = Mutex::new((0, String::new()));

/// The waits for the card since the last line by what ran (lists and
/// pipelines): how many, and their microseconds.
pub(crate) static WAITS_BY_WORK: Mutex<Option<HashMap<String, (u64, u64)>>> = Mutex::new(None);

/// With `VICTORY_GPU_TIMING`: the commands' time on the card since the last
/// line by what they ran (a pipeline, or the kind of command): how many,
/// their microseconds, and the longest one's.
pub(crate) static COMMANDS_BY_WORK: Mutex<Option<HashMap<String, (u64, u64, u64)>>> = Mutex::new(None);

/// The commands of each key of [`COMMANDS_BY_WORK`] by their size (a
/// dispatch's groups, a draw's counts, an indirect command's kind and
/// most records): how many, and their microseconds.
pub(crate) static COMMAND_SIZES: Mutex<Option<HashMap<String, HashMap<String, (u64, u64)>>>> = Mutex::new(None);

/// The barriers of the title's groups by `(kind, [sync before, sync after,
/// access before, access after])`, counted.
pub(crate) static GROUP_BARRIERS: Mutex<Option<HashMap<(u32, [u32; 4]), u64>>> = Mutex::new(None);

pub(crate) static BARRIER_TEST: AtomicU8 = AtomicU8::new(0);

/// Per range compared after a submission (start, length): times, and the
/// bytes of it written back to the title.
pub(crate) static COMPARED: Mutex<Option<HashMap<(usize, usize), (u64, u64)>>> = Mutex::new(None);

/// Our own allocations alive now, by size of block (under 4 KiB, to 64 KiB,
/// to 1 MiB, larger): bytes, then blocks. "Our own" is the Rust code of
/// every crate in the process: in diagnostics builds [`Counting`] stands in
/// front of the system's heap. The memory map's "process heap segments"
/// hold the blocks under about half a megabyte of ours, of the graphics
/// runtime and of the driver alike (3.5 GB in run 60's gameplay, growing by
/// some 2 MB a frame, and nothing said whose): this says which part is
/// ours. Bigger blocks are allocations of their own in the map.
pub(crate) static OWN: [Bank<8>; BANKS] = [const { Bank([const { AtomicU64::new(0) }; 8]) }; BANKS];

/// Our own blocks of [`BIG`] bytes and more alive now: where each is (0:
/// none) and its bytes. The memory map lists the process's big allocations
/// by size without saying whose they are (run 65: one of 544 MB, one of
/// 401 MB, two of 174 MB, two of 115 MB); the sizes here say which of them
/// are ours.
pub(crate) static BIG_AT: [std::sync::atomic::AtomicUsize; 64] = [const { std::sync::atomic::AtomicUsize::new(0) }; 64];
pub(crate) static BIG_BYTES: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
pub(crate) const BIG: usize = 32 << 20;

thread_local! {
    /// Set while [`name_big`] logs: what it allocates is not named again.
    static NAMING_BIG: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The global allocator (mimalloc) with every block counted in [`OWN`] (two atomic
/// additions per allocation and per release: diagnostics builds only).
///
/// A plain release build uses the system allocator directly: before this
/// gate it was still routed through `Counting`, so every allocation paid
/// two atomics plus a small-block branch for stats nobody read.
#[cfg(any(feature = "diagnostics", test))]
pub(crate) struct Counting;

// SAFETY: every call goes to mimalloc unchanged; only
// counters are kept beside it.
#[cfg(any(feature = "diagnostics", test))]
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let at = unsafe { mimalloc::MiMalloc.alloc(layout) };
        if !at.is_null() {
            own(layout.size(), true);
            big(at, layout.size(), true);
        }
        at
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let at = unsafe { mimalloc::MiMalloc.alloc_zeroed(layout) };
        if !at.is_null() {
            own(layout.size(), true);
            big(at, layout.size(), true);
        }
        at
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: std::alloc::Layout) {
        own(layout.size(), false);
        big(at, layout.size(), false);
        // SAFETY: the caller's contract, passed on.
        unsafe { mimalloc::MiMalloc.dealloc(at, layout) };
    }

    unsafe fn realloc(&self, at: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let moved = unsafe { mimalloc::MiMalloc.realloc(at, layout, size) };
        if !moved.is_null() {
            own(layout.size(), false);
            own(size, true);
            big(at, layout.size(), false);
            big(moved, size, true);
        }
        moved
    }
}

#[cfg(any(feature = "diagnostics", test))]
#[global_allocator]
pub(crate) static HEAP: Counting = Counting;

#[cfg(test)]
mod command_tests;

#[cfg(test)]
mod own_tests;

// The process's and the PC's memory in bytes live in procmem, which the
// always-on process memory: line uses too.
pub(crate) use crate::procmem::process_memory;
use crate::procmem::system_memory;

/// A group of allocations of one kind and one whole size, for the sizes
/// line: how many there are, what they have committed, and how much of it
/// is in the PC's memory.
#[derive(Default)]
pub(crate) struct Group {
    count: u64,
    committed: u64,
    present: u64,
}

/// The census of title textures the memory line prints
/// ([`crate::resource::census`], [`crate::resource::targets_census`]), when
/// it was taken and how long it took.
#[derive(Clone, Copy)]
pub(crate) struct Census {
    textures: [u64; 10],
    targets: [u64; 16],
    at: std::time::Instant,
    took_us: u64,
    inline: bool,
}

pub(crate) static CENSUS: Mutex<Option<Census>> = Mutex::new(None);

/// Textures walked under one hold of the textures' lock by the census's
/// own thread (~0.5 ms at the ~130 ns a texture the inline walk took).
pub(crate) const CENSUS_CHUNK: usize = 4096;

/// When the last frame was presented and when the last submission returned
/// ([`now_us`]), and whether a list call and a submission followed that
/// present yet.
pub(crate) static PRESENTED_AT: AtomicU64 = AtomicU64::new(0);
pub(crate) static SUBMITTED_AT: AtomicU64 = AtomicU64::new(0);
pub(crate) static RECORDED_SINCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
pub(crate) static SUBMITTED_SINCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// What a thread that submits did between its submissions and in them
/// (microseconds; list calls in nanoseconds).
#[derive(Default, Clone, Copy)]
pub(crate) struct Submitter {
    submissions: u64,
    /// From a submission's return to the next one's call: wall time, of it
    /// the thread running (user, kernel), and inside our list calls.
    between: u64,
    between_user: u64,
    between_kernel: u64,
    between_ours: u64,
    /// Waiting for the submission lock; running inside submissions.
    lock: u64,
    inside_user: u64,
    inside_kernel: u64,
}

/// By thread: the submitting threads, and list-call time (nanoseconds,
/// calls) of every recording thread.
pub(crate) static SUBMITTERS: Mutex<Vec<(u32, Submitter)>> = Mutex::new(Vec::new());
pub(crate) static RECORDERS: Mutex<Vec<(u32, u64, u64)>> = Mutex::new(Vec::new());

thread_local! {
    /// This thread's last submission: when it returned ([`now_us`]) and the
    /// thread's processor time then (user, kernel).
    static LEFT: std::cell::Cell<Option<(u64, u64, u64)>> = const { std::cell::Cell::new(None) };
    /// The thread's processor time when its running submission was called.
    static ENTERED: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    /// List-call nanoseconds of this thread since its last submission.
    static OURS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// List-call time not yet added to `RECORDERS` (nanoseconds, calls).
    static UNSENT: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// [`by_method`]'s counts of all threads: method, calls, nanoseconds.
pub(crate) static BY_METHOD: Mutex<Vec<(&'static str, u64, u64)>> = Mutex::new(Vec::new());

thread_local! {
    /// This thread's counts since it last gave them to [`BY_METHOD`], and
    /// how many calls that is.
    static MINE: std::cell::RefCell<(u32, Vec<(&'static str, u64, u64)>)> = const { std::cell::RefCell::new((0, Vec::new())) };
}

#[cfg(test)]
mod method_name_tests;

/// The submissions being prepared now.
pub(crate) static INSIDE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(test)]
mod memory_map_tests;
