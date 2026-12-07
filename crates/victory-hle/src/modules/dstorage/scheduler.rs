use super::*;

/// The scheduler, with its workers started on first use; `None` if not
/// even one worker could start.
pub(crate) fn scheduler() -> Option<&'static Scheduler> {
    static SCHEDULER: OnceLock<Scheduler> = OnceLock::new();
    static STARTED: OnceLock<bool> = OnceLock::new();
    let scheduler: &'static Scheduler = SCHEDULER.get_or_init(|| Scheduler {
        lanes: Mutex::new(Lanes {
            lanes: HashMap::new(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging: STAGING,
            starved: false,
            next: staging_next(),
            clock: [0; 3],
            now: 0,
            lane_now: [0; 3],
            done: Default::default(),
            refused: 0,
            bcpack: Default::default(),
            since: None,
            running_since: HashMap::new(),
        }),
        work: Condvar::new(),
        finished: Condvar::new(),
    });
    let started = STARTED.get_or_init(|| {
        // As many workers as processors, those of the half that is not the frame's where the
        // process was placed (`VICTORY_DSTORAGE_WORKERS=<n>`: that many), below
        // normal priority (`VICTORY_DSTORAGE_PRIORITY=<-2..2>`, 0: normal, as before
        // 2026-11-27). While a scene streams in, all of them unpack at once: in a crowded
        // cutscene (timeline tl5, 176 s into a new game, 62 ms a frame) 16 workers ran 10 ms
        // a frame each beside 8 listing threads of 20 ms, and the threads a frame waits for
        // stood "woken, not running yet" for 9.5 ms of each frame's chain. Below them in
        // priority the workers take the processors nobody of the frame wants. The process
        // runs above normal (`runtime::ahead_of_other_programs`), so they still come before
        // other programs' threads.
        let number = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<i32>().ok());
        let all = std::thread::available_parallelism().map_or(4, |n| n.get());
        let workers = match number("VICTORY_DSTORAGE_WORKERS") {
            Some(n) if n > 0 => (n as usize).min(all),
            _ => victory_gpu::off_the_frames_cores(),
        };
        let priority = number("VICTORY_DSTORAGE_PRIORITY").map_or(-1, |p| p.clamp(-2, 2));
        let spawn = move |i: usize| {
            std::thread::Builder::new()
                .name(format!("dstorage {i}"))
                .spawn(move || {
                    #[cfg(windows)]
                    victory_gpu::keep_off_the_frames_cores("dstorage");
                    #[cfg(windows)]
                    if priority != 0 {
                        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
                        // SAFETY: this thread's own priority.
                        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
                    }
                    work(scheduler)
                })
                .is_ok()
        };
        let started = (0..workers).filter(|&i| spawn(i)).count();
        if started == 0 {
            tracing::warn!("dstorage: no worker thread could start");
            return false;
        }
        tracing::info!(workers = started, priority, "dstorage: workers (VICTORY_DSTORAGE_WORKERS, VICTORY_DSTORAGE_PRIORITY)");
        // `VICTORY_DSTORAGE_WORKERS_AFTER=<seconds>`: with fewer workers asked for, the rest of
        // them (one a CPU thread) are started that long after the first read, past the start,
        // so that streaming in play is not left to the few.
        let after = std::env::var("VICTORY_DSTORAGE_WORKERS_AFTER")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|s| s.is_finite() && *s >= 0.0);
        if let Some(after) = after
            && workers < all
        {
            let _ = std::thread::Builder::new()
                .name("dstorage grow".to_owned())
                .spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs_f32(after));
                    let more = (workers..all).filter(|&i| spawn(i)).count();
                    tracing::info!(
                        workers = workers + more,
                        after,
                        "dstorage: workers, the rest started"
                    );
                });
        }
        stuck::watch(scheduler);
        true
    });
    started.then_some(scheduler)
}

/// The walls trace (`VICTORY_WALLS_TRACE`): 0 or unset: off; 1: a line for
/// every read request that fails, with its file; 2: for every request (the
/// list of a launch's reads, by file and offset, is what a launch with the
/// first room's walls and one without are compared by).
pub(crate) fn walls_trace() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_WALLS_TRACE").ok().and_then(|v| v.trim().parse::<u8>().ok()).unwrap_or(0)
    })
}

/// The walls trace's line for a request that is done.
pub(crate) fn walls_request(request: &Request, result: &Result<(), HRESULT>, started: std::time::Instant) {
    let level = walls_trace();
    if level == 0 || (level == 1 && result.is_ok()) {
        return;
    }
    let file = if request.options & MEMORY_SOURCE != 0 {
        "memory".to_string()
    } else {
        let files = WALLS_FILES.lock().unwrap_or_else(|e| e.into_inner());
        let source = request.source as usize;
        files.iter().find(|f| f.0 == source).map_or_else(|| "?".to_string(), |f| f.1.clone())
    };
    let hr = match result {
        Ok(()) => 0,
        Err(hr) => *hr as u32,
    };
    tracing::info!(
        file,
        offset = request.offset,
        source_size = request.source_size,
        destination_size = request.destination_size,
        to_pages = request.options & PAGE_DESTINATION != 0,
        options = format_args!("{:#x}", request.options),
        ms = started.elapsed().as_millis() as u64,
        ok = result.is_ok(),
        hr = format_args!("{hr:#010x}"),
        "walls trace: a read request is done"
    );
}


impl Scheduler {
pub(super) fn lock(&self) -> MutexGuard<'_, Lanes> {
    self.lanes.lock().unwrap_or_else(|e| e.into_inner())
}
}


impl Lanes {
/// Counts a finished request; every 5 s a debug line sums them up.
pub(super) fn count(&mut self, job: &Job, started: std::time::Instant) {
    let (requests, bytes, busy) = &mut self.done;
    *requests += 1;
    *bytes += u64::from(job.request.destination_size);
    *busy += started.elapsed();
    if job.request.options & BCPACK != 0 {
        self.bcpack.0 += u64::from(job.request.destination_size);
        self.bcpack.1 += started.elapsed();
    }
    let since = *self.since.get_or_insert(started);
    let elapsed = since.elapsed();
    if elapsed.as_secs() >= 5 {
        cache::log_activity();
        let waiting: usize = self.lanes.values().map(|l| l.reads.len()).sum();
        let reading = READING.swap(0, Ordering::Relaxed) as f64 / 1e9;
        let native_attempts = NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed);
        if native_attempts != 0 {
            static REPORT_TICKS: AtomicU64 = AtomicU64::new(0);
            if REPORT_TICKS.fetch_add(1, Ordering::Relaxed).is_multiple_of(12) {
                tracing::info!(native_staging_attempts_total = native_attempts,
                    native_staging_successes_total = NATIVE_READ_SUCCESSES.load(Ordering::Relaxed),
                    native_staging_fallbacks_total = NATIVE_READ_FALLBACKS.load(Ordering::Relaxed),
                    native_staging_busy_total = NATIVE_READ_BUSY.load(Ordering::Relaxed),
                    native_staging_timeouts_total = NATIVE_READ_TIMEOUTS.load(Ordering::Relaxed),
                    native_staging_aborts_total = NATIVE_READ_ABORTS.load(Ordering::Relaxed),
                    native_staging_errors_total = NATIVE_READ_ERRORS.load(Ordering::Relaxed),
                    guest_win32_reads_total = GUEST_WIN32_READS.load(Ordering::Relaxed),
                    "dstorage: native bridge counters");
            }
        }
        tracing::debug!(
            requests = *requests,
            mb_per_s = format_args!("{:.1}", *bytes as f64 / elapsed.as_secs_f64() / 1e6),
            busy_workers = format_args!("{:.2}", busy.as_secs_f64() / elapsed.as_secs_f64()),
            reading_workers = format_args!("{:.2}", reading / elapsed.as_secs_f64()),
            staging_waits = std::mem::take(&mut self.refused),
            native_staging_attempts_total = NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed),
            native_staging_successes_total = NATIVE_READ_SUCCESSES.load(Ordering::Relaxed),
            native_staging_fallbacks_total = NATIVE_READ_FALLBACKS.load(Ordering::Relaxed),
                    native_staging_busy_total = NATIVE_READ_BUSY.load(Ordering::Relaxed),
                    native_staging_timeouts_total = NATIVE_READ_TIMEOUTS.load(Ordering::Relaxed),
                    native_staging_aborts_total = NATIVE_READ_ABORTS.load(Ordering::Relaxed),
                    native_staging_errors_total = NATIVE_READ_ERRORS.load(Ordering::Relaxed),
            guest_win32_reads_total = GUEST_WIN32_READS.load(Ordering::Relaxed),
            bcpack_mb = self.bcpack.0 / 1_000_000,
            bcpack_workers = format_args!("{:.2}", self.bcpack.1.as_secs_f64() / elapsed.as_secs_f64()),
            waiting,
            "dstorage: last {:.1} s",
            elapsed.as_secs_f64()
        );
        self.done = Default::default();
        self.bcpack = Default::default();
        self.since = None;
    }
}

/// Starts the next read of the class with the least virtual time, from
/// its lane that has started the fewest bytes, if the staging buffer
/// has room for it (or nothing else holds any).
pub(super) fn start(&mut self) -> Option<Job> {
    let busy = || self.lanes.iter().filter(|(_, l)| !l.reads.is_empty());
    let (_, class) = busy().map(|(_, l)| (self.clock[l.class], l.class)).min()?;
    let (_, _, mut id) = busy()
        .filter(|(_, l)| l.class == class)
        .filter_map(|(&id, l)| Some((l.clock, l.reads.front()?.0, id)))
        .min()?;
    if self.next
        && !self.fits(id)
        && let Some(other) = self.fitting()
    {
        // The head left behind is tried again at the next finish.
        self.starved = true;
        id = other;
    }
    let lane = self.lanes.get_mut(&id)?;
    let class = lane.class;
    let (_, read) = lane.reads.front()?;
    let staging = staging_bytes(&read.request);
    if self.staged > 0 && self.staged + staging > self.staging {
        self.starved = true;
        self.refused += 1;
        return None;
    }
    let (seq, Read { request, note, file }) = lane.reads.pop_front()?;
    lane.running.insert(seq);
    if stuck::on() {
        self.running_since.insert((id, seq), stuck::Started::new(&request));
    }
    self.staged += staging;
    let size = u64::from(request.destination_size.max(request.source_size)).max(1);
    self.now = self.clock[class];
    self.clock[class] += size * COST[class];
    self.lane_now[class] = lane.clock;
    lane.clock += size;
    Some(Job {
        lane: id,
        seq,
        request,
        note,
        file,
        staging,
    })
}

/// Whether a lane's head read has room in staging.
pub(super) fn fits(&self, id: u64) -> bool {
    let Some((_, read)) = self.lanes.get(&id).and_then(|l| l.reads.front()) else {
        return false;
    };
    self.staged == 0 || self.staged + staging_bytes(&read.request) <= self.staging
}

/// The lane `start` would pick among those whose head fits.
pub(super) fn fitting(&self) -> Option<u64> {
    self.lanes
        .iter()
        .filter_map(|(&id, l)| Some(((self.clock[l.class], l.class, l.clock, l.reads.front()?.0), id)))
        .filter(|&(_, id)| self.fits(id))
        .min()
        .map(|(_, id)| id)
}

pub(super) fn finish(&mut self, job: Job, result: Result<(), HRESULT>) {
    let Job {
        lane: id,
        seq,
        request,
        file,
        staging,
        ..
    } = job;
    let error = result
        .err()
        .map(|hr| (hr, Box::new(ErrorRecord::of(&request, hr))));
    // Release the file before publishing completion, signalling the error
    // event, or waking close.
    drop(file);
    self.running_since.remove(&(id, seq));
    self.staged -= staging;
    if let Some(lane) = self.lanes.get_mut(&id) {
        lane.running.remove(&seq);
        if let Some((hr, record)) = error {
            lane.failures.insert(seq, hr);
            lane.failed(seq, record);
        }
        lane.flush();
    }
}

/// Moves a queue's enqueued commands to the workers; `early` when the
/// title has not asked for it ([`queue`]).
pub(super) fn submit(&mut self, id: u64, early: bool) {
    let Some(class) = self.lanes.get(&id).map(|l| l.class) else {
        return;
    };
    // A class that had nothing waiting starts from now, not from the
    // credit it left behind.
    if !self
        .lanes
        .values()
        .any(|l| l.class == class && !l.reads.is_empty())
    {
        self.clock[class] = self.clock[class].max(self.now);
    }
    let Some(lane) = self.lanes.get_mut(&id) else {
        return;
    };
    if lane.reads.is_empty() {
        lane.clock = lane.clock.max(self.lane_now[class]);
    }
    trace_batch(id, &lane.unsubmitted, early);
    for command in std::mem::take(&mut lane.unsubmitted) {
        let seq = self.next_seq;
        self.next_seq += 1;
        match command {
            Command::Read(mut read) => {
                read.note.submitted(&read.request, early);
                lane.reads.push_back((seq, read));
            }
            Command::Status(status) => lane.statuses.push_back((seq, Mark::Status(status))),
            Command::Signal(signal) => lane.statuses.push_back((seq, Mark::Signal(signal))),
            Command::Event(event) => lane.statuses.push_back((seq, Mark::Event(event))),
        }
    }
    lane.flush();
}
}


impl Lane {
pub(super) fn new(priority: i8, capacity: u16) -> Lane {
    Lane {
        class: priority.clamp(-1, 1).wrapping_add(1) as usize,
        capacity: usize::from(capacity),
        clock: 0,
        unsubmitted: Vec::new(),
        reads: VecDeque::new(),
        statuses: VecDeque::new(),
        running: BTreeSet::new(),
        failures: BTreeMap::new(),
        error_event: 0,
        errors: (0, None),
        closed: false,
        auto_submit: false,
    }
}

/// Counts a failed request for the error record, keeps it if it was
/// enqueued before the first one kept, and sets the error event.
/// Nothing is cancelled here (`cancel_with_tag`), so no cancelled
/// request is counted.
pub(super) fn failed(&mut self, seq: u64, record: Box<ErrorRecord>) {
    let (count, first) = &mut self.errors;
    *count = count.saturating_add(1);
    if first.as_ref().is_none_or(|(first_seq, _)| seq < *first_seq) {
        *first = Some((seq, record));
    }
    if self.error_event != 0 {
        // SAFETY: the queue's event, open while its lane is.
        unsafe { SetEvent(self.error_event as HANDLE) };
    }
}

/// Requests and status entries held, submitted or not.
pub(super) fn entries(&self) -> usize {
    self.unsubmitted.len() + self.reads.len() + self.statuses.len() + self.running.len()
}

/// Reaches the marks whose earlier reads have all finished: writes
/// status entries, signals fences, sets events.
pub(super) fn flush(&mut self) {
    while let Some(&(seq, _)) = self.statuses.front() {
        let waiting = self.reads.front().map(|r| r.0);
        if waiting.into_iter().chain(self.running.first().copied()).any(|s| s < seq) {
            return;
        }
        let Some((_, mark)) = self.statuses.pop_front() else {
            return;
        };
        let status = match mark {
            Mark::Status(status) => status,
            Mark::Signal(signal) => {
                signal_later(signal);
                continue;
            }
            Mark::Event(event) => {
                // SAFETY: an event handle the title passed and keeps open.
                unsafe { SetEvent(event as HANDLE) };
                continue;
            }
        };
        let later = self.failures.split_off(&seq);
        let first = std::mem::replace(&mut self.failures, later)
            .into_values()
            .next();
        if stream_log::on() {
            let at = stream_log::now();
            stream_log::line(format_args!("S\t{:x}\t{seq}\t{}\t{at}", status.array as usize, status.enqueued));
            status.written().store(at, Ordering::Relaxed);
        }
        status
            .entry()
            .store(first.unwrap_or(S_OK), Ordering::Release);
        if poll_wait() > 0 {
            wake_pollers();
        }
    }
}
}


impl Signal {
/// The method at `offset` in the fence's table.
pub(super) fn method(&self, offset: usize) -> *const () {
    // SAFETY: a COM object the title passed, its table first.
    unsafe { *(*self.fence.cast::<*const *const ()>()).byte_add(offset) }
}

pub(super) fn new(fence: *mut c_void, value: u64) -> Signal {
    let signal = Signal { fence, value };
    // SAFETY: `AddRef` has this signature.
    let add_ref: extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(signal.method(Self::ADD_REF)) };
    add_ref(fence);
    signal
}

pub(super) fn fire(&self) {
    // SAFETY: `Signal` has this signature.
    let signal: extern "system" fn(*mut c_void, u64) -> HRESULT =
        unsafe { std::mem::transmute(self.method(Self::SIGNAL)) };
    let hr = signal(self.fence, self.value);
    if hr < 0 {
        tracing::warn!(hr = format_args!("{:#010x}", hr as u32), "dstorage: a fence signal failed");
    }
}
}
