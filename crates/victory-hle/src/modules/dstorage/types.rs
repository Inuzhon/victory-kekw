use super::*;

/// One of our objects with state: the runtime's object header (method
/// table first), a reference count, then `T`.
#[repr(C)]
pub(crate) struct Instance<T> {
    pub(super) base: Object,
    pub(super) refs: AtomicU32,
    pub(super) state: T,
}

/// `DSTORAGE_QUEUE_DESC1`: source type, capacity, priority, name, options.
/// `DSTORAGE_QUEUE_DESC` (2020, `CreateQueue`) is the same without
/// `options`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct QueueDesc {
    pub(super) source_type: u64,
    pub(super) capacity: u16,
    pub(super) priority: i8,
    pub(super) name: *const c_char,
    /// `DSTORAGE_QUEUE_OPTIONS`.
    pub(super) options: u64,
}

pub(crate) struct File {
    pub(super) files: Files,
    pub(super) prompt_patch: Option<&'static prompt_patch::Patch>,
    pub(super) disk_identity: Option<disk_cache::Key>,
    /// The path the title opened it by, for what is said of a request of
    /// it that fails ([`source_path`]).
    pub(super) name: String,
    /// The path as the title named it, for error records.
    pub(super) path: Vec<u16>,
    pub(super) model_archive: Option<std::sync::Arc<model_patches::Archive>>,
}

/// A file as the workers read it: the handle the title opened, and those
/// made from it when a worker first reads.
pub(crate) struct Files {
    pub(super) generation: u64,
    pub(super) first: std::fs::File,
    pub(super) others: Box<[OnceLock<Option<std::fs::File>>]>,
    pub(super) io: Io,
    pub(super) native: OnceLock<Option<native_dstorage::NativeFile>>,
}

pub(crate) struct StatusArray {
    pub(super) entries: Box<[AtomicI32]>,
    /// For the log: when each entry was written ([`stream_log::now`]); 0
    /// once the title has seen it.
    pub(super) written: Box<[AtomicU64]>,
}

/// A queue object: its lane in the scheduler, the description it was
/// created with (for `Query`), and its error event (0 if none could be
/// made).
pub(crate) struct Queue {
    pub(super) id: u64,
    pub(super) desc: QueueDesc,
    pub(super) error_event: usize,
}

/// `DSTORAGE_ERROR_RECORD`, its `FirstFailure` flattened:
/// the HRESULT, the command type, then the arm of its union for a request
/// (`EnqueueRequest`'s parameters), the only command that fails here.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct ErrorRecord {
    /// Failed requests since the last `RetrieveErrorRecord`.
    pub(super) failure_count: u32,
    pub(super) _pad: u32,
    pub(super) hresult: HRESULT,
    /// `DSTORAGE_COMMAND_TYPE`.
    pub(super) command_type: i32,
    pub(super) options: u64,
    pub(super) destination: *mut c_void,
    pub(super) destination_size: u32,
    /// For a file source, the file's path (`MAX_PATH`).
    pub(super) filename: [u16; 260],
    pub(super) file_offset: u64,
    /// For a memory source.
    pub(super) source: *const c_void,
    pub(super) source_size: u32,
    pub(super) tag: u64,
    /// `DSTORAGE_REQUEST_MAX_NAME`.
    pub(super) name: [u8; 64],
}

/// Every queue's requests, run by a pool of workers.
pub(crate) struct Scheduler {
    pub(super) lanes: Mutex<Lanes>,
    /// Requests to start, or staging space freed.
    pub(super) work: Condvar,
    /// A request finished (for full queues and `close`).
    pub(super) finished: Condvar,
}

pub(crate) struct Lanes {
    pub(super) lanes: HashMap<u64, Lane>,
    pub(super) next_id: u64,
    /// Submission order over all queues.
    pub(super) next_seq: u64,
    /// Bytes of staging held by running requests, and the limit.
    pub(super) staged: u64,
    pub(super) staging: u64,
    /// A start waited for staging space since the last finish.
    pub(super) starved: bool,
    /// [`staging_next`].
    pub(super) next: bool,
    /// Weighted round robin: each class's virtual time (bytes × cost), and
    /// the time of the last start; within a class, the lane clock of the
    /// last start.
    pub(super) clock: [u64; 3],
    pub(super) now: u64,
    pub(super) lane_now: [u64; 3],
    /// Since the last debug summary: requests, bytes written, time spent
    /// running them.
    pub(super) done: (u64, u64, std::time::Duration),
    pub(super) refused: u64,
    /// BCPack bytes written and time spent on them.
    pub(super) bcpack: (u64, std::time::Duration),
    pub(super) since: Option<std::time::Instant>,
    /// For [`stuck`]: when each running read started.
    pub(super) running_since: HashMap<(u64, u64), stuck::Started>,
}

/// A queue's requests in the scheduler.
pub(crate) struct Lane {
    pub(super) class: usize,
    pub(super) capacity: usize,
    /// Bytes started, for round robin among the lanes of a class.
    pub(super) clock: u64,
    /// Enqueued, not yet submitted.
    pub(super) unsubmitted: Vec<Command>,
    /// Submitted, by sequence number: reads not started, marks (status
    /// entries, fence signals, events) not yet reached, reads running, and
    /// failures not yet reported.
    pub(super) reads: VecDeque<(u64, Read)>,
    pub(super) statuses: VecDeque<(u64, Mark)>,
    pub(super) running: BTreeSet<u64>,
    pub(super) failures: BTreeMap<u64, HRESULT>,
    /// The queue's error event, and the failures since the title last
    /// retrieved them: how many, and the first in enqueue order with its
    /// sequence number.
    pub(super) error_event: usize,
    pub(super) errors: (u32, Option<(u64, Box<ErrorRecord>)>),
    pub(super) closed: bool,
    /// Submits itself once half full (the queue's options did not disable
    /// it).
    pub(super) auto_submit: bool,
}

/// A read a worker runs.
pub(crate) struct Job {
    pub(super) lane: u64,
    pub(super) seq: u64,
    pub(super) request: Request,
    pub(super) note: Note,
    pub(super) file: HeldFile,
    pub(super) staging: u64,
}

/// A read request as the title builds it, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Request {
    pub(super) options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page
    /// numbers.
    pub(super) destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are where in the first page
    /// the destination starts.
    pub(super) page_offset: u64,
    pub(super) destination_size: u32,
    /// Our file object, or with `MEMORY_SOURCE` an address.
    pub(super) source: *const c_void,
    pub(super) offset: u64,
    pub(super) source_size: u32,
    /// Compressed size between two decompression stages; unused here.
    pub(super) intermediate_size: u32,
    /// Matched by cancellation; the title leaves it 0.
    pub(super) tag: u64,
    pub(super) name: *const c_char,
}

/// `EnqueueSignal`: a fence (`ID3D12Fence`) to set to a value, held with a
/// reference until then.
pub(crate) struct Signal {
    pub(super) fence: *mut c_void,
    pub(super) value: u64,
}

/// Owns a COM reference to a file-backed request's `Instance<File>` until the
/// queued or running read drops.
pub(crate) struct HeldFile(pub(crate) Option<NonNull<Instance<File>>>);

impl HeldFile {
}

/// An enqueued request, and what the trace knows of it. Owns a reference to
/// its file until the read finishes or is dropped.
pub(crate) struct Read {
    pub(super) request: Request,
    pub(super) note: Note,
    pub(super) file: HeldFile,
}

/// When a request was enqueued and submitted, and what its page list held
/// then (a hash; 0 without a list). Only filled in for the trace, but for
/// `early`.
#[derive(Clone, Copy, Default)]
pub(crate) struct Note {
    pub(super) enqueued: Option<std::time::Instant>,
    pub(super) at_enqueue: u64,
    pub(super) submitted: Option<std::time::Instant>,
    pub(super) at_submit: u64,
    /// Started before the title's submit.
    pub(super) early: bool,
}

/// A running request in the trace.
pub(crate) struct Traced {
    pub(super) pages: Vec<usize>,
    pub(super) at_start: u64,
    pub(super) shown: Vec<(usize, usize)>,
}

/// A status entry to write, holding a reference on its array.
pub(crate) struct Status {
    pub(super) array: Array,
    pub(super) index: u32,
    /// For the log.
    pub(super) enqueued: u64,
}

/// Buffers a worker keeps between requests (`VICTORY_DSTORAGE_BUFFERS`, on
/// unless `0`). A request's source, its zlib intermediate and the buffer of a
/// write to scattered pages were each `vec![0; size]`: a new allocation of
/// the size of the read, which for megabytes Windows takes as fresh pages and
/// gives back at the end, so that every request faulted in all its pages
/// again. A buffer kept is already in the working set. It is zeroed again
/// before it is used, as `vec![0; size]` was, so what a request sees is the
/// same. Per thread, at most `SPARE_COUNT` buffers of at most `SPARE_MAX`
/// bytes; larger reads allocate as before and keep nothing (the budget is below).
pub(crate) struct Scratch {
    pub(super) bytes: Vec<u8>,
    pub(super) keep: bool,
}

/// A worker's spare buffers; those it still holds when its thread ends are
/// let go of in the count of the bytes kept.
pub(crate) struct Spares(pub(crate) Vec<Vec<u8>>);

impl Drop for Spares {
    fn drop(&mut self) {
        for b in &self.0 {
            scratch_left(&KEPT, b.capacity() as u64);
        }
    }
}


/// How files are read (`VICTORY_DSTORAGE_IO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Io {
    /// `one`: all workers through the one handle, as before. The host does
    /// the reads of a handle one after the other.
    One,
    /// `handles`: a handle for each worker.
    Handles,
    /// `overlapped`: one handle, whose reads the host does side by side.
    Overlapped,
    /// `direct`: a handle for each worker, past the host's file cache.
    Direct,
    /// `windows`: experimental PC DirectStorage, with Win32 fallback.
    Windows,
}

pub(crate) enum Command {
    Read(Read),
    Status(Status),
    Signal(Signal),
    /// `EnqueueSetEvent`: an event handle, as an integer.
    Event(usize),
}

/// What a queue does once every read enqueued before it has finished.
pub(crate) enum Mark {
    Status(Status),
    Signal(Signal),
    Event(usize),
}

/// A request's source bytes: the title's own memory, or a buffer.
pub(crate) enum Held {
    Borrowed(&'static [u8]),
    Scratch(Scratch),
}

/// Only the owned Vec branch is eligible for the native bridge. Guest
/// destinations retain the existing Win32 guarded-memory retry behavior.
pub(crate) enum ReadBuffer<'a> { Guest(&'a mut [u8]), Owned(&'a mut Vec<u8>) }


pub(crate) type Out = *mut *mut c_void;

pub(crate) type Factory = *const Object;

pub(crate) type FileRef = *const Instance<File>;

pub(crate) type Array = *mut Instance<StatusArray>;

pub(crate) type QueueRef = *const Instance<Queue>;

/// The bytes of pages that running requests write, for the trace: by page
/// number, the request and its bytes in the page.
pub(crate) type Writers = HashMap<usize, Vec<(u64, usize, usize)>>;


/// `IDStorageFactoryX2`, the factory interface the title asks for.
pub(crate) const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);

/// `IDStorageFactoryX` and `IDStorageFactoryX1`, which older titles
/// ask for: their slots are the first ones of ours.
pub(crate) const FACTORY_X: Guid = Guid::new(
    0xfb3b_54ac,
    0xbf82,
    0x463a,
    [0xb7, 0x77, 0x73, 0x19, 0x58, 0x37, 0x86, 0x4d],
);

pub(crate) const FACTORY_X1: Guid = Guid::new(
    0xc74c_2a5b,
    0x1e43,
    0x46a5,
    [0xa2, 0x24, 0x91, 0x16, 0x35, 0x8e, 0x11, 0x18],
);

pub(crate) const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;

pub(crate) const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)`: the source ends early.
pub(crate) const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;

/// `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)`: a bad compressed stream.
pub(crate) const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;

/// `IUnknown`.
pub(crate) const IUNKNOWN: Guid = Guid::new(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);

/// `DSTORAGE_QUEUE_OPTIONS::AutoSubmitDisabled`: the queue never submits
/// itself once half full; the title submits it (ours sets this).
pub(crate) const AUTO_SUBMIT_DISABLED: u64 = 1;

/// `DSTORAGE_COMMAND_TYPE_NONE` and `_REQUEST`.
pub(crate) const COMMAND_NONE: i32 = -1;

pub(crate) const COMMAND_REQUEST: i32 = 0;

/// Priority weights per class (low, normal, high and real-time), as the
/// console's: about 10x per level, counted against request sizes.
pub(crate) const COST: [u64; 3] = [100, 10, 1];

/// The console's default staging buffer.
pub(crate) const STAGING: u64 = 32 << 20;

// Request options.
/// Inflate zlib (RFC 1950) data.
pub(crate) const ZLIB: u64 = 1;

/// Bits 1-4: decode BCPack data of this BC format number (0: none).
pub(crate) const BCPACK: u64 = 0xf << 1;

pub(crate) const PAGE_DESTINATION: u64 = 1 << 21;

pub(crate) const MEMORY_SOURCE: u64 = 1 << 22;

pub(crate) const PAGE: usize = 64 * 1024;

pub(crate) const SPARE_COUNT: usize = 3;

pub(crate) const SPARE_MAX: usize = 32 << 20;

/// How often a read the host refuses is tried again (about 0.25 s in all).
pub(crate) const READ_RETRIES: u32 = 8;


pub(crate) static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

pub(crate) static FACTORY_VTABLE: Methods<16> = Methods([
    query_factory as *const (),
    add_ref as *const (),
    add_ref as *const (),
    create_queue_without_options as *const (), // 0x18 CreateQueue
    open_file as *const (),                    // 0x20
    create_status_array as *const (),          // 0x28
    set_cpu_affinity as *const (),             // 0x30
    set_debug_flags as *const (),              // 0x38
    set_staging_buffer_size as *const (),      // 0x40
    get_stats as *const (),                    // 0x48
    create_queue as *const (),                 // 0x50 CreateQueue1
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

/// Padded past the slots known, so a later interface's method logs
/// instead of jumping through whatever follows the table.
pub(crate) static FILE_VTABLE: Methods<12> = Methods([
    query_instance::<File> as *const (),
    add_ref_instance::<File> as *const (),
    release::<File> as *const (),
    close_file as *const (),  // 0x18 Close
    file_handle as *const (), // 0x20 GetHandle
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
    missing::<8> as *const (),
    missing::<9> as *const (),
    missing::<10> as *const (),
    missing::<11> as *const (),
]);

/// Woken at each status entry written, while [`poll_wait`] is on.
pub(crate) static WRITTEN: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

/// Padded as `FILE_VTABLE`.
pub(crate) static STATUS_VTABLE: Methods<8> = Methods([
    query_instance::<StatusArray> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
]);

/// The files opened, by the address of our file object, with their paths
/// (for the walls trace: a request names its file by that address).
pub(crate) static WALLS_FILES: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());

pub(crate) static WRITERS: Mutex<Option<Writers>> = Mutex::new(None);

/// Tests decode streams made against tables of their own, from this folder.
#[cfg(test)]
pub(crate) static BCPACK_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

/// The bytes of spare buffers the workers keep now, and the buffers a
/// request made that were let go for the budget (for the log).
pub(crate) static KEPT: AtomicU64 = AtomicU64::new(0);

pub(crate) static LET_GO: AtomicU64 = AtomicU64::new(0);

/// Nanoseconds workers spent reading files, for the debug summary.
pub(crate) static READING: AtomicU64 = AtomicU64::new(0);

pub(crate) static NATIVE_READ_ATTEMPTS: AtomicU64 = AtomicU64::new(0);

pub(crate) static NATIVE_READ_COMPLETED: AtomicU64 = AtomicU64::new(0);

pub(crate) static NATIVE_READ_SUCCESSES: AtomicU64 = AtomicU64::new(0);

pub(crate) static NATIVE_READ_FALLBACKS: AtomicU64 = AtomicU64::new(0);

pub(crate) static NATIVE_READ_BUSY: AtomicU64 = AtomicU64::new(0);

pub(crate) static NATIVE_READ_TIMEOUTS: AtomicU64 = AtomicU64::new(0);

pub(crate) static NATIVE_READ_ABORTS: AtomicU64 = AtomicU64::new(0);

pub(crate) static NATIVE_READ_ERRORS: AtomicU64 = AtomicU64::new(0);

pub(crate) static GUEST_WIN32_READS: AtomicU64 = AtomicU64::new(0);

/// Slots by the 2020 order, which the argument shapes at
/// the title's call sites match (0x18, 0x20, 0x30 and 0x40 are called).
/// `IDStorageQueueX`, then `X1` (`EnqueueSetEvent`) and `X2` (`Query1`):
/// one object answers for all three, whatever id the queue was asked for.
/// Padded as `FILE_VTABLE`.
pub(crate) static QUEUE_VTABLE: Methods<16> = Methods([
    query_instance::<Queue> as *const (),
    add_ref_instance::<Queue> as *const (),
    release::<Queue> as *const (),
    enqueue_request as *const (),   // 0x18
    enqueue_status as *const (),    // 0x20
    enqueue_signal as *const (),    // 0x28
    submit as *const (),            // 0x30
    cancel_with_tag as *const (),   // 0x38
    close as *const (),             // 0x40
    error_event as *const (),       // 0x48
    error_record as *const (),      // 0x50
    query as *const (),             // 0x58
    enqueue_set_event as *const (), // 0x60
    query1 as *const (),            // 0x68
    missing::<14> as *const (),
    missing::<15> as *const (),
]);
