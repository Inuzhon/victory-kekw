use super::*;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn process_queue() -> Option<Arc<Queue>> {
    lock(&PROCESS_QUEUE)
        .get_or_insert_with(|| {
            Some(Queue::new([
                Port::new(Mode::ThreadPool),
                Port::new(Mode::ThreadPool),
            ]))
        })
        .clone()
}

/// A new reference to the queue behind `handle` (null: the process queue).
pub(crate) fn queue(handle: *const Queue) -> Option<Arc<Queue>> {
    if handle.is_null() {
        return process_queue();
    }
    // SAFETY: a handle we returned, which the title has not closed.
    unsafe {
        Arc::increment_strong_count(handle);
        Some(Arc::from_raw(handle))
    }
}

pub fn XTaskQueueCreate(work: u32, completion: u32, out: *mut *const Queue) -> HRESULT {
    let (Some(work), Some(completion)) = (Mode::from_raw(work), Mode::from_raw(completion)) else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    let queue = Queue::new([Port::new(work), Port::new(completion)]);
    // SAFETY: checked non-null; the title passes room for a handle.
    unsafe { out.write(Arc::into_raw(queue)) };
    S_OK
}

/// A port handle points at the port, which its queue keeps alive.
pub fn XTaskQueueGetPort(handle: *const Queue, port: u32, out: *mut *const c_void) -> HRESULT {
    let Some(queue) = queue(handle) else {
        return E_INVALIDARG;
    };
    if port > COMPLETION || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    unsafe { out.write(Arc::as_ptr(&queue.ports[port as usize]).cast()) };
    S_OK
}

pub fn XTaskQueueCreateComposite(
    work: *const c_void,
    completion: *const c_void,
    out: *mut *const Queue,
) -> HRESULT {
    if work.is_null() || completion.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let port = |p: *const c_void| {
        // SAFETY: a port handle from `XTaskQueueGetPort`, whose queue is open.
        unsafe {
            Arc::increment_strong_count(p.cast::<Port>());
            Arc::from_raw(p.cast::<Port>())
        }
    };
    let queue = Queue::new([port(work), port(completion)]);
    // SAFETY: checked non-null.
    unsafe { out.write(Arc::into_raw(queue)) };
    S_OK
}

pub fn XTaskQueueDuplicateHandle(handle: *const Queue, out: *mut *const Queue) -> HRESULT {
    match queue(handle) {
        Some(queue) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(Arc::into_raw(queue)) };
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

pub fn XTaskQueueCloseHandle(handle: *const Queue) {
    if !handle.is_null() {
        // SAFETY: a handle we returned; this drops its reference.
        unsafe { Arc::decrement_strong_count(handle) };
    }
}

/// Runs one queued callback of a manual port; false if none came in time,
/// or none can come: the queue was terminated (which ends a wait under way,
/// as a dispatcher thread's loop expects).
pub fn XTaskQueueDispatch(handle: *const Queue, port: u32, timeout_ms: u32) -> bool {
    let Some(queue) = queue(handle) else {
        return false;
    };
    let Some(port) = queue.ports.get(port as usize) else {
        return false;
    };
    if port.mode != Mode::Manual {
        return false;
    }
    match port.take(timeout_ms, || queue.terminated.load(Ordering::Acquire)) {
        Some(task) => {
            task.run(false);
            true
        }
        None => false,
    }
}

pub fn XTaskQueueSubmitDelayedCallback(
    handle: *const Queue,
    port: u32,
    delay_ms: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    match (queue(handle), callback) {
        (Some(queue), Some(callback)) => queue.submit(port, delay_ms, Task::new(context, callback)),
        _ => E_INVALIDARG,
    }
}

/// Takes the queued tasks of `queue` out of `tasks`, leaving those of other
/// queues that share the port (composite queues) in order.
pub(crate) fn take_tasks(tasks: &mut VecDeque<Task>, queue: &Arc<Queue>) -> VecDeque<Task> {
    let (ours, others) = std::mem::take(tasks).into_iter().partition(|t| t.of(queue));
    *tasks = others;
    ours
}

/// Cancels what is still queued or waiting out a delay (callbacks see
/// `canceled`) and refuses new work. Termination is complete, and `callback`
/// runs, once the callbacks already running have returned too: here when
/// `wait`, otherwise on the thread of the last.
pub fn XTaskQueueTerminate(
    handle: *const Queue,
    wait: bool,
    context: *mut c_void,
    callback: Option<TerminatedCallback>,
) -> HRESULT {
    let Some(queue) = queue(handle) else {
        return E_INVALIDARG;
    };
    // Under the lock deliveries check it under; see `Queue::deliver`.
    {
        let _running = lock(&queue.running);
        queue.terminated.store(true, Ordering::Release);
    }
    let mut pending = Vec::new();
    for port in &queue.ports {
        pending.extend(take_tasks(&mut lock(&port.tasks), &queue));
        // Dispatches waiting on this queue end: nothing more will come.
        // (Those of other queues on the port see theirs is open and wait
        // on.) After the lock above, so none misses both flag and wake.
        port.ready.notify_all();
    }
    // A thread-pool port's tasks wait in the shared pool.
    pending.extend(POOL.take_tasks(&queue));
    pending.extend(std::mem::take(&mut *lock(&queue.delayed)).into_values());
    for task in pending {
        task.run(true);
    }
    // With `wait` it returns after the termination callback (XTaskQueue.h). Called from
    // the queue's own callbacks it waits for all of them but those it is inside of, then
    // calls it: as 84570e1a did (`a_callback_may_terminate_its_own_queue_and_wait`).
    let me = Arc::as_ptr(&queue) as usize;
    let own = RUNNING.with_borrow(|r| r.iter().filter(|&&q| q == me).count());
    let mut running = lock(&queue.running);
    if wait {
        running = queue.idle.wait_while(running, |r| r.0 > own).unwrap_or_else(|e| e.into_inner());
        drop(running);
        if let Some(callback) = callback {
            callback(context);
        }
        return S_OK;
    }
    if running.0 > 0 {
        running.1 = callback.map(|callback| (context as usize, callback as usize));
    } else if let Some(callback) = callback {
        drop(running);
        callback(context);
    }
    S_OK
}

/// Submits a waiter's callback to its port once its handle is signaled.
#[cfg(windows)]
pub(crate) unsafe extern "system" fn waiter_signaled(waiter: *mut c_void, _timed_out: bool) {
    // SAFETY: the boxed waiter, alive until unregistering has waited for us.
    let w = unsafe { &*waiter.cast::<Waiter>() };
    let hr = w
        .queue
        .submit(w.port, 0, Task::new(w.context as *mut c_void, w.callback));
    if hr < 0 {
        tracing::warn!(
            hr = format_args!("{:#010x}", hr as u32),
            "a signaled waiter's callback was refused"
        );
    }
}

/// `XTaskQueueRegisterWaiter(queue, port, handle, context, callback,
/// token)`: once `handle` is signaled, `callback` is submitted to the port,
/// as `XTaskQueueSubmitCallback` would. The header says the queue invokes it
/// when the handle is satisfied; it says nothing of it again, so it is
/// submitted once per registration.
pub fn XTaskQueueRegisterWaiter(
    handle: *const Queue,
    port: u32,
    wait_on: *mut c_void,
    context: *mut c_void,
    callback: Option<Callback>,
    token: *mut u64,
) -> HRESULT {
    let (Some(queue), Some(callback)) = (queue(handle), callback) else {
        return E_INVALIDARG;
    };
    if token.is_null() || wait_on.is_null() || port > COMPLETION {
        return E_INVALIDARG;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            INFINITE, RegisterWaitForSingleObject, WT_EXECUTEONLYONCE,
        };
        let waiter = Box::into_raw(Box::new(Waiter {
            queue,
            port,
            context: context as usize,
            callback,
        }));
        let mut wait = std::ptr::null_mut();
        // SAFETY: the title's handle; the waiter outlives the wait.
        let ok = unsafe {
            RegisterWaitForSingleObject(
                &mut wait,
                wait_on,
                Some(waiter_signaled),
                waiter.cast(),
                INFINITE,
                WT_EXECUTEONLYONCE,
            )
        };
        if ok == 0 {
            // SAFETY: never handed to the system.
            drop(unsafe { Box::from_raw(waiter) });
            return E_INVALIDARG;
        }
        let id = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        lock(&WAITERS).insert(id, (wait as usize, waiter as usize));
        // SAFETY: checked non-null.
        unsafe { token.write(id) };
        S_OK
    }
    #[cfg(not(windows))]
    {
        let _ = (queue, context, callback);
        E_NOTIMPL
    }
}

/// Ends a waiter, after its callback's submission if that is under way.
pub fn XTaskQueueUnregisterWaiter(_handle: *const Queue, token: u64) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Threading::UnregisterWaitEx;
        let Some((wait, waiter)) = lock(&WAITERS).remove(&token) else {
            return;
        };
        // SAFETY: our wait; INVALID_HANDLE_VALUE waits out a running
        // callback, after which the waiter is ours alone.
        unsafe {
            UnregisterWaitEx(wait as *mut c_void, INVALID_HANDLE_VALUE);
            drop(Box::from_raw(waiter as *mut Waiter));
        }
    }
    #[cfg(not(windows))]
    let _ = token;
}

pub fn XTaskQueueRegisterMonitor(
    handle: *const Queue,
    context: *mut c_void,
    callback: Option<MonitorCallback>,
    token: *mut u64,
) -> HRESULT {
    let (Some(queue), Some(callback)) = (queue(handle), callback) else {
        return E_INVALIDARG;
    };
    if token.is_null() {
        return E_INVALIDARG;
    }
    let id = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    // Write before publishing so a monitor invoked immediately on another
    // thread sees its own token once it observes the registration.
    // SAFETY: checked non-null.
    unsafe { token.write(id) };
    queue
        .monitors
        .register(id, context as usize, callback as usize);
    S_OK
}

pub fn XTaskQueueUnregisterMonitor(handle: *const Queue, token: u64) {
    if let Some(queue) = queue(handle) {
        queue.monitors.unregister(token);
    }
}

/// A new handle to the process queue, if there is one.
pub fn XTaskQueueGetCurrentProcessTaskQueue(out: *mut *const Queue) -> bool {
    let found = process_queue();
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(found.clone().map_or(std::ptr::null(), Arc::into_raw)) };
    }
    found.is_some()
}

pub fn XTaskQueueSetCurrentProcessTaskQueue(handle: *const Queue) {
    let new = if handle.is_null() {
        None
    } else {
        queue(handle)
    };
    *lock(&PROCESS_QUEUE) = Some(new);
}


impl Mode {
pub(crate) fn from_raw(mode: u32) -> Option<Mode> {
    [
        Mode::Manual,
        Mode::ThreadPool,
        Mode::Serialized,
        Mode::Immediate,
    ]
    .get(mode as usize)
    .copied()
}
}


impl Port {
pub(crate) fn new(mode: Mode) -> Arc<Port> {
    let port = Arc::new(Port {
        mode,
        tasks: Mutex::default(),
        ready: Condvar::new(),
    });
    if mode == Mode::Serialized {
        // The worker ends once it holds the last reference (every queue
        // using the port is closed) and nothing is left to run.
        let worker = port.clone();
        std::thread::spawn(move || {
            loop {
                match worker.take(1000, || false) {
                    Some(task) => task.run(false),
                    None if Arc::strong_count(&worker) == 1 => break,
                    None => {}
                }
            }
        });
    }
    port
}

pub(crate) fn submit(&self, task: Task) {
    match self.mode {
        Mode::Immediate => task.run(false),
        Mode::ThreadPool => POOL.submit(Pooled::Task(task)),
        Mode::Manual | Mode::Serialized => {
            lock(&self.tasks).push_back(task);
            self.ready.notify_one();
        }
    }
}

/// The next queued task, waiting up to `timeout_ms`, or until `ended`
/// (checked whenever the port is woken) says no task will come.
pub(crate) fn take(&self, timeout_ms: u32, ended: impl Fn() -> bool) -> Option<Task> {
    let waiting = |t: &mut VecDeque<Task>| t.is_empty() && !ended();
    let tasks = lock(&self.tasks);
    let mut tasks = if timeout_ms == INFINITE {
        self.ready
            .wait_while(tasks, waiting)
            .unwrap_or_else(|e| e.into_inner())
    } else {
        let timeout = Duration::from_millis(timeout_ms.into());
        self.ready
            .wait_timeout_while(tasks, timeout, waiting)
            .unwrap_or_else(|e| e.into_inner())
            .0
    };
    tasks.pop_front()
}
}


impl Pooled {
pub(crate) fn run(self) {
    match self {
        Pooled::Task(task) => task.run(false),
        Pooled::Job(job) => job(),
    }
}
}


impl Pool {
pub(crate) const fn new(cap: usize) -> Pool {
    Pool {
        state: Mutex::new(PoolState {
            tasks: VecDeque::new(),
            idle: 0,
            workers: 0,
            taken: 0,
            watching: false,
        }),
        ready: Condvar::new(),
        cap,
    }
}

pub(crate) fn cap(&self) -> usize {
    static CORES: LazyLock<usize> =
        LazyLock::new(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    if self.cap > 0 {
        self.cap
    } else {
        (*CORES * 2).max(4)
    }
}

pub(crate) fn submit(&'static self, work: Pooled) {
    let mut state = lock(&self.state);
    state.tasks.push_back(work);
    if state.tasks.len() <= state.idle {
        self.ready.notify_one();
    } else if state.workers < self.cap() {
        self.start(&mut state);
    } else {
        self.watch(&mut state);
    }
}

pub(crate) fn start(&'static self, state: &mut PoolState) {
    state.workers += 1;
    std::thread::spawn(move || self.work());
}

/// Asks the timer to check for a stall, unless a check is already due.
pub(crate) fn watch(&'static self, state: &mut PoolState) {
    if !state.watching {
        state.watching = true;
        let seen = state.taken;
        TIMER.after(STALL, Box::new(move || self.check(seen)));
    }
}

/// Run by the timer [`STALL`] after `watch` saw `seen` tasks taken.
pub(crate) fn check(&'static self, seen: u64) {
    let mut state = lock(&self.state);
    state.watching = false;
    if state.tasks.len() <= state.idle {
        return;
    }
    if state.taken == seen {
        self.start(&mut state);
    }
    self.watch(&mut state);
}

pub(crate) fn work(&self) {
    let mut state = lock(&self.state);
    loop {
        while state.tasks.is_empty() {
            state.idle += 1;
            let (guard, wait) = self
                .ready
                .wait_timeout(state, IDLE_EXIT)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            state.idle -= 1;
            if wait.timed_out() && state.tasks.is_empty() {
                state.workers -= 1;
                return;
            }
        }
        let work = state.tasks.pop_front();
        state.taken += 1;
        drop(state);
        if let Some(work) = work {
            work.run();
        }
        state = lock(&self.state);
    }
}

/// Takes `queue`'s callbacks out, to be canceled.
pub(crate) fn take_tasks(&self, queue: &Arc<Queue>) -> VecDeque<Task> {
    let mut state = lock(&self.state);
    let (ours, others) = std::mem::take(&mut state.tasks)
        .into_iter()
        .partition::<VecDeque<_>, _>(|w| matches!(w, Pooled::Task(t) if t.of(queue)));
    state.tasks = others;
    ours.into_iter()
        .filter_map(|w| match w {
            Pooled::Task(task) => Some(task),
            Pooled::Job(_) => None,
        })
        .collect()
}
}


impl Timer {
pub(crate) fn after(&'static self, delay: Duration, job: Job) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = Instant::now();
    // About 49 days at most (a u32 of milliseconds); kept finite anyway.
    let due = now.checked_add(delay).unwrap_or(now);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut state = lock(&self.state);
    state.0.insert((due, id), job);
    if state.1 {
        self.ready.notify_one();
    } else {
        state.1 = true;
        std::thread::spawn(move || self.run());
    }
}

pub(crate) fn run(&self) {
    let mut state = lock(&self.state);
    loop {
        let now = Instant::now();
        state = match state.0.first_key_value().map(|(&(due, _), _)| due) {
            None => self.ready.wait(state).unwrap_or_else(|e| e.into_inner()),
            Some(due) if due > now => {
                self.ready
                    .wait_timeout(state, due - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            }
            Some(_) => {
                let job = state.0.pop_first().map(|(_, job)| job);
                drop(state);
                if let Some(job) = job {
                    job();
                }
                lock(&self.state)
            }
        };
    }
}
}


impl Monitors {
pub(crate) fn register(&self, token: u64, context: usize, callback: usize) {
    lock(&self.entries).push(Monitor {
        token,
        context,
        callback,
        removed: false,
        running: Vec::new(),
    });
}

pub(crate) fn notify(&self, queue: *const Queue, port: u32) {
    // Snapshot currently registered tokens so monitors added mid-callback
    // are not invoked for an earlier submission, while re-checking each
    // entry right before calling it so a monitor unregistered meanwhile
    // never starts.
    let tokens: Vec<u64> = {
        let entries = lock(&self.entries);
        if entries.is_empty() {
            return;
        }
        entries
            .iter()
            .filter(|m| !m.removed)
            .map(|m| m.token)
            .collect()
    };
    let me = std::thread::current().id();
    for token in tokens {
        let invocation = {
            let mut entries = lock(&self.entries);
            entries
                .iter_mut()
                .find(|m| m.token == token && !m.removed)
                .map(|m| {
                    m.running.push(me);
                    (m.context, m.callback)
                })
        };
        let Some((context, callback)) = invocation else {
            continue;
        };
        struct Active<'a> {
            monitors: &'a Monitors,
            token: u64,
            thread: std::thread::ThreadId,
        }
        impl Drop for Active<'_> {
            fn drop(&mut self) {
                let mut entries = lock(&self.monitors.entries);
                if let Some(pos) = entries.iter().position(|m| m.token == self.token) {
                    let entry = &mut entries[pos];
                    if let Some(i) = entry.running.iter().position(|&t| t == self.thread) {
                        entry.running.swap_remove(i);
                    }
                    if entry.removed && entry.running.is_empty() {
                        entries.remove(pos);
                        self.monitors.done.notify_all();
                    }
                }
            }
        }
        let _active = Active {
            monitors: self,
            token,
            thread: me,
        };
        // SAFETY: stored from a `MonitorCallback` in `XTaskQueueRegisterMonitor`.
        let callback: MonitorCallback = unsafe { std::mem::transmute(callback) };
        callback(context as *mut c_void, queue, port);
    }
}

pub(crate) fn unregister(&self, token: u64) {
    let me = std::thread::current().id();
    let mut entries = lock(&self.entries);
    let Some(pos) = entries.iter().position(|m| m.token == token) else {
        return;
    };
    entries[pos].removed = true;
    if entries[pos].running.is_empty() {
        entries.remove(pos);
        return;
    }
    // A thread already inside this monitor callback cannot wait for itself
    // (or another thread simultaneously self-unregistering) without
    // deadlocking; external callers wait until every active invocation
    // returns and removes the entry.
    if entries[pos].running.contains(&me) {
        return;
    }
    drop(
        self.done
            .wait_while(entries, |entries| entries.iter().any(|m| m.token == token))
            .unwrap_or_else(|e| e.into_inner()),
    );
}
}


impl Queue {
pub(crate) fn new(ports: [Arc<Port>; 2]) -> Arc<Queue> {
    Arc::new(Queue {
        ports,
        monitors: Monitors::default(),
        terminated: AtomicBool::new(false),
        delayed: Mutex::default(),
        running: Mutex::default(),
        idle: Condvar::new(),
    })
}

pub(crate) fn submit(self: &Arc<Self>, port: u32, delay_ms: u32, mut task: Task) -> HRESULT {
    static NEXT_DELAYED: AtomicU64 = AtomicU64::new(0);
    if port > COMPLETION {
        return E_INVALIDARG;
    }
    if self.terminated.load(Ordering::Acquire) {
        return E_ABORT;
    }
    task.queue = Arc::downgrade(self);
    if delay_ms == 0 {
        return self.deliver(port, task, false);
    }
    let id = NEXT_DELAYED.fetch_add(1, Ordering::Relaxed);
    {
        // Checked again under the lock termination drains: the callback
        // is either canceled with the others or refused. Counted from
        // here, so termination also waits for one whose delay ran out
        // just before it and that is on its way to the port.
        let mut delayed = lock(&self.delayed);
        if self.terminated.load(Ordering::Acquire) {
            return E_ABORT;
        }
        lock(&self.running).0 += 1;
        delayed.insert(id, task);
    }
    let queue = self.clone();
    let delay = Duration::from_millis(delay_ms.into());
    TIMER.after(
        delay,
        Box::new(move || {
            // Delivered on the pool: an immediate port runs the callback
            // on the delivering thread, and monitors run there too.
            POOL.submit(Pooled::Job(Box::new(move || {
                // Gone if the queue was terminated meanwhile, which
                // canceled it.
                let task = lock(&queue.delayed).remove(&id);
                if let Some(task) = task {
                    queue.deliver(port, task, true);
                }
            })));
        }),
    );
    S_OK
}

/// Hands `task` to its port, unless the queue was terminated: a new one
/// is then refused, and one `counted` already (delayed) is canceled.
pub(crate) fn deliver(self: &Arc<Self>, port: u32, task: Task, counted: bool) -> HRESULT {
    let target = &self.ports[port as usize];
    let inline = {
        // Termination sets its flag under this lock and drains the ports
        // after: a task either reaches its port first, and is drained,
        // or sees the flag. Counted before, so termination waits for it.
        let mut running = lock(&self.running);
        if self.terminated.load(Ordering::Acquire) {
            drop(running);
            if counted {
                task.run(true);
            }
            return E_ABORT;
        }
        running.0 += usize::from(!counted);
        if target.mode == Mode::Immediate {
            Some(task)
        } else {
            target.submit(task);
            None
        }
    };
    if let Some(task) = inline {
        target.submit(task);
    }
    self.monitors.notify(Arc::as_ptr(self), port);
    S_OK
}

/// One of its callbacks has run: the last one to end after termination
/// completes it.
pub(crate) fn ran(&self) {
    let terminated = {
        let mut running = lock(&self.running);
        running.0 -= 1;
        // Every end: a terminate waiting inside one of the queue's callbacks waits for
        // all but its own (see `XTaskQueueTerminate`).
        self.idle.notify_all();
        if running.0 > 0 {
            return;
        }
        running.1.take()
    };
    if let Some((context, callback)) = terminated {
        // SAFETY: stored from a `TerminatedCallback` in `XTaskQueueTerminate`.
        let callback: TerminatedCallback = unsafe { std::mem::transmute(callback) };
        callback(context as *mut c_void);
    }
}
}
