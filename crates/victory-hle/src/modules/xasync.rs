//! XTaskQueue and XAsync: the runtime's callback queues and async-call
//! blocks, served as the task-queue provider's object from `QueryApiImpl`.
//!
//! As documented for the public API: a queue has a work port and a
//! completion port, each dispatched manually (the title calls dispatch),
//! on a thread pool, serialised on one thread, or immediately on the
//! submitting thread. A null queue handle means the process queue. An
//! async block's system area holds its status and result size, so both
//! stay readable after our state for the call is gone.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

mod queue;
mod task;
mod providers;

pub(crate) use queue::*;
pub(crate) use task::*;
pub(crate) use providers::*;

use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, with_spare,
};

/// The task-queue provider; it is also the interface id titles ask for.
pub const PROVIDER: Guid = Guid {
    data1: 0x073b_7dcb,
    data2: 0x1fcf,
    data3: 0x4030,
    data4: [0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28],
};

pub const E_PENDING: HRESULT = 0x8000_000A_u32 as i32;
pub const E_ABORT: HRESULT = 0x8000_4004_u32 as i32;
pub const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
pub const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
pub const E_NOT_SUFFICIENT_BUFFER: HRESULT = 0x8007_007A_u32 as i32;
pub const E_ILLEGAL_METHOD_CALL: HRESULT = 0x8000_000E_u32 as i32;

pub(crate) const WORK: u32 = 0;
pub(crate) const COMPLETION: u32 = 1;
pub(crate) const INFINITE: u32 = u32::MAX;

pub(crate) type Callback = extern "system" fn(*mut c_void, bool);
pub(crate) type MonitorCallback = extern "system" fn(*mut c_void, *const Queue, u32);
pub(crate) type TerminatedCallback = extern "system" fn(*mut c_void);
pub(crate) type CompletionRoutine = extern "system" fn(*mut AsyncBlock);
pub(crate) type Provider = extern "system" fn(u32, *const ProviderData) -> HRESULT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Manual,
    ThreadPool,
    Serialized,
    Immediate,
}

impl Mode {
}

thread_local! {
    /// The queues whose callbacks this thread is running, innermost last.
    static RUNNING: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// A title callback and its context (addresses, so tasks can cross threads).
#[derive(Clone)]
pub(crate) struct Task {
    context: usize,
    callback: usize,
    /// The queue it was submitted to, which counts it until it has run.
    queue: Weak<Queue>,
}

impl Task {

}

pub(crate) struct Port {
    mode: Mode,
    tasks: Mutex<VecDeque<Task>>,
    ready: Condvar,
}

impl Port {

}

/// Work the timer runs, or the pool besides titles' callbacks.
pub(crate) type Job = Box<dyn FnOnce() + Send>;

/// What waits in the pool: a title's callback (termination takes its
/// queue's back out) or our own job.
pub(crate) enum Pooled {
    Task(Task),
    Job(Job),
}

impl Pooled {
}

/// How long a pool worker waits for a task before it ends.
pub(crate) const IDLE_EXIT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(30)
};

/// How long tasks may wait with no worker taking one before the pool starts
/// a worker past its cap.
pub(crate) const STALL: Duration = Duration::from_millis(50);

/// The thread pool behind thread-pool ports. Idle workers are reused, and a
/// new one starts whenever more tasks wait than workers idle, up to a cap.
/// Past the cap, tasks wait for a worker, unless none has taken a task for
/// [`STALL`]: then the workers may all be blocked on callbacks still queued,
/// so one more starts. A callback that blocks on another never starves it.
/// A worker idle for [`IDLE_EXIT`] ends.
pub(crate) struct Pool {
    state: Mutex<PoolState>,
    ready: Condvar,
    /// Workers started without a stall; 0 means twice the cores.
    cap: usize,
}

pub(crate) struct PoolState {
    tasks: VecDeque<Pooled>,
    idle: usize,
    workers: usize,
    /// Tasks taken so far, to tell a stall from slow progress.
    taken: u64,
    /// A stall check is waiting on the timer.
    watching: bool,
}

pub(crate) static POOL: Pool = Pool::new(0);

impl Pool {

}

pub(crate) type Due = BTreeMap<(Instant, u64), Job>;

/// One thread waits out every delay (delayed callbacks, the pool's stall
/// check) and runs each job when it is due. Jobs must not block: a delayed
/// callback is handed to the pool. Started on first use; it stays.
pub(crate) struct Timer {
    /// Jobs by due time, then by order of arrival; and whether the thread
    /// has started.
    state: Mutex<(Due, bool)>,
    ready: Condvar,
}

pub(crate) static TIMER: Timer = Timer {
    state: Mutex::new((BTreeMap::new(), false)),
    ready: Condvar::new(),
};

impl Timer {

}

/// One registered monitor callback and its live invocations.
pub(crate) struct Monitor {
    token: u64,
    context: usize,
    callback: usize,
    /// Unregistered: no new invocation may start; the entry stays until
    /// every in-flight invocation returns so `XTaskQueueUnregisterMonitor`
    /// can wait for them.
    removed: bool,
    /// Threads currently executing this monitor callback (one entry per
    /// active frame, supporting recursive delivery on the same thread).
    running: Vec<std::thread::ThreadId>,
}

#[derive(Default)]
pub(crate) struct Monitors {
    entries: Mutex<Vec<Monitor>>,
    done: Condvar,
}

impl Monitors {

}

/// A queue handle is `Arc::into_raw` of this; duplicating and closing a
/// handle add and drop a reference.
pub struct Queue {
    ports: [Arc<Port>; 2],
    monitors: Monitors,
    terminated: AtomicBool,
    /// Delayed callbacks still waiting out their delay, in submission
    /// order: terminating the queue cancels them with the queued ones.
    delayed: Mutex<BTreeMap<u64, Task>>,
    /// Callbacks submitted and not yet run (live or canceled), and the
    /// termination callback (context, callback) waiting for them.
    running: Mutex<(usize, Option<(usize, usize)>)>,
    idle: Condvar,
}

impl Queue {

}

/// The process queue: `None` until first used (then a thread-pool queue),
/// `Some(None)` once the title clears it.
pub(crate) static PROCESS_QUEUE: Mutex<Option<Option<Arc<Queue>>>> = Mutex::new(None);

pub(crate) static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// A callback waiting on a handle: what to submit, and to which queue.
#[cfg(windows)]
pub(crate) struct Waiter {
    queue: Arc<Queue>,
    port: u32,
    context: usize,
    callback: Callback,
}

/// Waiters by token: the system's wait and the boxed [`Waiter`] it calls
/// back with, kept until the waiter is unregistered.
#[cfg(windows)]
pub(crate) static WAITERS: LazyLock<Mutex<HashMap<u64, (usize, usize)>>> = LazyLock::new(Default::default);

/// An async block: what the title fills in, then the system area.
#[repr(C)]
pub struct AsyncBlock {
    pub queue: *const Queue,
    pub context: *mut c_void,
    pub callback: Option<CompletionRoutine>,
    /// Ours: [unused, status, result size, unused].
    pub internal: [usize; 4],
}

#[repr(C)]
pub struct ProviderData {
    pub block: *mut AsyncBlock,
    pub buffer_size: usize,
    pub buffer: *mut c_void,
    pub context: *mut c_void,
}

pub(crate) const OP_BEGIN: u32 = 0;
pub(crate) const OP_DO_WORK: u32 = 1;
pub(crate) const OP_GET_RESULT: u32 = 2;
pub(crate) const OP_CANCEL: u32 = 3;
pub(crate) const OP_CLEANUP: u32 = 4;

/// One call in flight, until its result is taken or it fails.
pub(crate) struct Call {
    provider: Provider,
    context: usize,
    identity: usize,
    /// The published status of this call, even if the block is later reused.
    done: Mutex<Option<HRESULT>>,
    finished: Condvar,
    /// Provider operations under way, and whether the call was released:
    /// its cleanup then waits for the last of them to return.
    busy: Mutex<(usize, bool)>,
    /// Its number in the async log ([`log`]), 0 with the log off.
    logged: u64,
}

impl Call {

}

/// Calls by block address.
pub(crate) static CALLS: LazyLock<Mutex<HashMap<usize, Arc<Call>>>> = LazyLock::new(Default::default);

pub(crate) type Work = extern "system" fn(*mut AsyncBlock) -> HRESULT;

/// `VICTORY_ASYNC_LOG=1`: a line for each async call when it begins, when it
/// completes and when its completion routine runs, with the queue it uses (the
/// block's own, or the process queue for none) and that queue's port modes. A
/// completion on a manual port runs only when the title dispatches that port.
/// A call still pending, or a routine still waiting to run, gets a line once
/// it has waited `VICTORY_ASYNC_LOG_MS` (default 5000).
mod log {
    use std::collections::HashMap;
    use std::ffi::{CStr, c_void};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, LazyLock, Mutex, Once};
    use std::time::{Duration, Instant};

    use super::{AsyncBlock, HRESULT, Provider, Queue, lock, queue};

    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_ASYNC_LOG").is_some_and(|v| v == "1"));
    static LATE_MS: LazyLock<u64> = LazyLock::new(|| {
        std::env::var("VICTORY_ASYNC_LOG_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(5000)
    });
    static NEXT: AtomicU64 = AtomicU64::new(1);

    struct Watched {
        what: String,
        queue: String,
        begun: Instant,
        /// When it completed, with its routine still to run.
        completed: Option<Instant>,
        late: bool,
    }

    /// Calls not over yet: pending, or with a routine still to run.
    static WATCHED: LazyLock<Mutex<HashMap<u64, Watched>>> = LazyLock::new(Default::default);
    /// The call whose routine is queued, by block.
    static ROUTINES: LazyLock<Mutex<HashMap<usize, u64>>> = LazyLock::new(Default::default);

    fn title(address: usize) -> String {
        match crate::runtime::main_image() {
            Some(base) if address >= base => format!("{address:#x} (title+{:#x})", address - base),
            _ => format!("{address:#x}"),
        }
    }

    fn describe(handle: *const Queue) -> String {
        let whose = if handle.is_null() { "process" } else { "own" };
        match queue(handle) {
            Some(q) => format!(
                "{whose} queue {:#x}, work {:?} {:#x}, completion {:?} {:#x}",
                Arc::as_ptr(&q) as usize,
                q.ports[0].mode,
                Arc::as_ptr(&q.ports[0]) as usize,
                q.ports[1].mode,
                Arc::as_ptr(&q.ports[1]) as usize,
            ),
            None => format!("{whose} queue none"),
        }
    }

    pub(super) fn begun(
        block: *mut AsyncBlock,
        identity: *const c_void,
        name: *const u8,
        provider: Provider,
    ) -> u64 {
        if !*ON {
            return 0;
        }
        static WATCHER: Once = Once::new();
        WATCHER.call_once(|| {
            std::thread::spawn(watch);
        });
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut what = format!(
            "block {:#x} identity {} provider {}",
            block as usize,
            title(identity as usize),
            title(provider as usize)
        );
        if !name.is_null() {
            // SAFETY: the title's name for the call, a C string.
            let name = unsafe { CStr::from_ptr(name.cast()) };
            what += &format!(" {}", name.to_string_lossy());
        }
        // SAFETY: the block being begun is valid.
        let queue = describe(unsafe { (*block).queue });
        tracing::info!("async {id} begins: {what} on {queue}");
        lock(&WATCHED).insert(
            id,
            Watched {
                what,
                queue,
                begun: Instant::now(),
                completed: None,
                late: false,
            },
        );
        id
    }

    pub(super) fn completed(
        id: u64,
        block: *mut AsyncBlock,
        handle: *const Queue,
        result: HRESULT,
        routine: bool,
    ) {
        if id == 0 {
            return;
        }
        let mut watched = lock(&WATCHED);
        let Some(w) = watched.get_mut(&id) else {
            return;
        };
        let ms = w.begun.elapsed().as_millis();
        if routine {
            w.completed = Some(Instant::now());
            w.late = false;
            lock(&ROUTINES).insert(block as usize, id);
            tracing::info!(
                "async {id} completes {:#010x} after {ms} ms, routine to {}",
                result as u32,
                describe(handle)
            );
        } else {
            watched.remove(&id);
            tracing::info!("async {id} completes {:#010x} after {ms} ms, no routine", result as u32);
        }
    }

    pub(super) fn routine_runs(block: *mut AsyncBlock) -> u64 {
        if !*ON {
            return 0;
        }
        lock(&ROUTINES).remove(&(block as usize)).unwrap_or(0)
    }

    pub(super) fn routine_ran(id: u64) {
        if id == 0 {
            return;
        }
        let Some(w) = lock(&WATCHED).remove(&id) else {
            return;
        };
        let waited = w.completed.map_or(0, |c| c.elapsed().as_millis());
        tracing::info!(
            "async {id} routine done {waited} ms after completing, {} ms after begin",
            w.begun.elapsed().as_millis()
        );
    }

    fn watch() {
        let late = Duration::from_millis(*LATE_MS);
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let mut watched = lock(&WATCHED);
            let waiting = watched.values().filter(|w| w.completed.is_some()).count();
            let pending = watched.len() - waiting;
            for (id, w) in watched.iter_mut().filter(|(_, w)| !w.late) {
                let since = w.completed.unwrap_or(w.begun).elapsed();
                if since < late {
                    continue;
                }
                w.late = true;
                let state = if w.completed.is_some() { "routine not run" } else { "still pending" };
                tracing::warn!(
                    "async {id} {state} after {} ms: {} on {} ({pending} pending, {waiting} routines waiting)",
                    since.as_millis(),
                    w.what,
                    w.queue
                );
            }
        }
    }
}

// The object `QueryApiImpl` returns. Each method takes the object first,
// then the API's arguments; slot offsets as titles call them.

pub static OBJECT: Object = Object::new("task queue", &VTABLE);

/// Its interface id is the provider's.
pub const INTERFACES: &[Interface] = &[(PROVIDER, PROVIDER, &OBJECT)];

pub(crate) type This = *const Object;

thread_local! {
    /// `XThreadSetTimeSensitive` of this thread.
    static TIME_SENSITIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `XThreadIsTimeSensitive`.
extern "system" fn m_is_time_sensitive(_: This) -> bool {
    TIME_SENSITIVE.with(std::cell::Cell::get)
}

pub(crate) static VTABLE: Methods<39> = with_spare([
    missing::<0> as *const (),         // 0x00 QueryInterface
    add_ref as *const (),              // 0x08 AddRef
    add_ref as *const (),              // 0x10 Release: the object is static
    m_get_status as *const (),         // 0x18
    m_get_result_size as *const (),    // 0x20
    m_cancel as *const (),             // 0x28
    m_run as *const (),                // 0x30
    m_begin as *const (),              // 0x38
    missing::<8> as *const (),         // 0x40
    m_schedule as *const (),           // 0x48
    m_complete as *const (),           // 0x50
    m_get_result as *const (),         // 0x58
    m_create as *const (),             // 0x60
    m_create_composite as *const (),   // 0x68
    m_get_port as *const (),           // 0x70
    m_duplicate as *const (),          // 0x78
    m_dispatch as *const (),           // 0x80
    m_close as *const (),              // 0x88
    m_submit as *const (),             // 0x90
    m_submit_delayed as *const (),     // 0x98
    m_register_waiter as *const (),    // 0xa0 register a wait handle
    m_unregister_waiter as *const (),  // 0xa8 unregister it
    m_terminate as *const (),          // 0xb0
    m_register_monitor as *const (),   // 0xb8
    m_unregister_monitor as *const (), // 0xc0
    m_get_process_queue as *const (),  // 0xc8
    m_set_process_queue as *const (),  // 0xd0
    m_set_time_sensitive as *const (), // 0xd8 XThreadSetTimeSensitive
    missing::<28> as *const (),        // 0xe0
    m_check_thread as *const (),       // 0xe8
    m_is_time_sensitive as *const (),  // 0xf0 XThreadIsTimeSensitive
]);

#[cfg(test)]
mod tests;

/// Sizes and offsets as the GDK 2610 headers lay them out (a C++ probe
/// compiled against them).
#[cfg(test)]
mod abi;
