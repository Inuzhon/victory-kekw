use super::*;

/// `VICTORY_COMPUTE_AHEAD=N`: [`compute_first`] takes compute ahead of the
/// graphics requests only while fewer than N compute pipelines are being
/// made; past that they go in the order asked. In a cold run the workers
/// made 377 compute pipelines and 26 graphics ones once the world began, and
/// 600 to 770 graphics requests waited. Unset: no limit.
pub(crate) fn compute_ahead_places() -> Option<usize> {
    static N: OnceLock<Option<usize>> = OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_COMPUTE_AHEAD").ok().and_then(|v| v.trim().parse().ok()).filter(|&n| n > 0))
}

/// For [`compute_first`]: the requested compute pipeline `ms` says is made
/// soonest, never a long one.
pub(crate) fn compute_ahead(list: &mut VecDeque<Arc<Pending>>, ms: impl Fn(&str) -> u64) -> Option<Arc<Pending>> {
    let at = (0..list.len()).filter(|&i| list[i].graphics.is_none() && !list[i].long).min_by_key(|&i| ms(&list[i].key))?;
    list.remove(at)
}

/// `VICTORY_PIPELINE_NOW_FIRST=1`: of the requested pipelines, the first
/// one a draw of this frame or the one before asked for, else the oldest.
/// In the order asked alone, a cold library had the world's requests waiting
/// 10 to 175 s behind requests of scenes the title had already left, and the
/// frame on screen got none of its own until those were made. Off: in the
/// order asked, as before.
pub(crate) fn now_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_NOW_FIRST").is_some_and(|v| v == "1"))
}

pub(crate) fn newest(list: &mut VecDeque<Arc<Pending>>) -> Option<Arc<Pending>> {
    if !now_first() {
        return list.pop_front();
    }
    let since = crate::frame::current().saturating_sub(1);
    let at = list.iter().position(|p| p.asked_frame.load(Ordering::Relaxed) >= since);
    match at {
        Some(at) => list.remove(at),
        None => list.pop_front(),
    }
}

/// `VICTORY_PIPELINE_HITS_FIRST=1`: the slow list is taken shortest first
/// (by the longest each took before). A cold run puts on it library loads of
/// 0.2-0.7 s beside driver compiles of 4-13 s; taken in the order queued, the
/// loads waited 12-21 s behind the compiles while the game clock stood still.
/// Off by default: in the order queued.
pub(crate) fn hits_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_HITS_FIRST").is_some_and(|v| v == "1"))
}

/// The unclaimed entry of `list` that took least by `ms` (the first among
/// equals), for [`hits_first`]; claimed ones are dropped.
pub(crate) fn shortest(list: &mut VecDeque<Arc<Pending>>, ms: impl Fn(&str) -> u64) -> Option<Arc<Pending>> {
    list.retain(|p| p.queue_state.load(Ordering::Relaxed) == EARLY);
    let at = (0..list.len()).min_by_key(|&i| (ms(&list[i].key), i))?;
    list.remove(at)
}

/// `VICTORY_PIPELINE_MOST_DROPPED=1`: of the requested pipelines, the one
/// most draws were dropped for so far is made first (in the order asked
/// among equals). In the order asked, on a cold library the world's depth
/// prepass and G-buffer pipelines were asked with some 600 others ahead,
/// which the workers took at about one a second: none was made a minute
/// later and the world stayed black, while thousands of draws were dropped
/// for each. Off: as [`newest`].
pub(crate) fn most_dropped_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_PIPELINE_MOST_DROPPED").is_some_and(|v| v == "1")
    })
}

pub(crate) fn most_dropped(list: &mut VecDeque<Arc<Pending>>) -> Option<Arc<Pending>> {
    let at = (0..list.len())
        .max_by_key(|&i| (list[i].dropped_draws.load(Ordering::Relaxed), std::cmp::Reverse(i)))?;
    list.remove(at)
}

/// `VICTORY_PIPELINE_QUICK_FIRST=1`: when the next requested pipeline is a
/// compute one, the requested compute one the slow list says is made soonest
/// goes instead (one not on it first; in the order asked among equals). In a
/// cold run draws asked for 323 compute pipelines: 107 of them took the
/// driver 20 s or more each (2,989 s in all) and the other 216 616 s in all,
/// but in the order asked they waited behind the long ones, half of them
/// 160 s or more, their dispatches dropped all the while. Graphics keep their
/// order. Off: in the order asked, as before.
pub(crate) fn quick_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_QUICK_FIRST").is_some_and(|v| v == "1"))
}

/// For [`quick_first`]: `p`, taken from `list`, or a quicker compute one
/// in its place.
pub(crate) fn quickest(list: &mut VecDeque<Arc<Pending>>, p: Arc<Pending>) -> Arc<Pending> {
    if !quick_first() || p.graphics.is_some() {
        return p;
    }
    quicker(list, p, super::super::library::slow_ms)
}

pub(crate) fn quicker(list: &mut VecDeque<Arc<Pending>>, p: Arc<Pending>, ms: impl Fn(&str) -> u64) -> Arc<Pending> {
    let at = (0..list.len()).filter(|&i| list[i].graphics.is_none()).min_by_key(|&i| ms(&list[i].key));
    match at {
        Some(at) if ms(&list[at].key) < ms(&p.key) => {
            let q = list.remove(at).expect("in the list");
            list.push_front(p);
            q
        }
        _ => p,
    }
}

/// Start or promote work for a draw without waiting behind the entire early
/// list. Queue changes and worker claims happen under the same lock.
pub(crate) fn start(p: &Arc<Pending>, priority: u8) {
    if p.queue_state.load(Ordering::Relaxed) >= priority || p.retry_waits() {
        return;
    }
    if !workers() {
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == NOT_QUEUED {
            p.make();
        }
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(new) = queue.push(p, priority) {
        if new {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        }
        // (One woken could be a worker that takes passes over the screen
        // alone: it would leave the pipeline to nobody.)
        AVAILABLE.notify_all();
    }
}

/// `VICTORY_COMPUTE_KEEP=N`: compute pipelines no draw has asked for (early
/// and slow ones) take all workers but N, so that a compute one a dispatch
/// waits for finds a worker free; at least one stays open to them. In a cold
/// run the world stayed black for 245 s: early compute creates of 7 to 25 s
/// held every worker while CS_DepthCopy, a 1 ms create its dispatch asked
/// for, waited behind them. Off (0) by default.
pub(crate) fn compute_kept() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_COMPUTE_KEEP").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// `VICTORY_PIPELINE_ASKED_WORKERS=n` (0 to 8, default 0): n workers more
/// that make only what a draw is waiting on (passes over the screen first,
/// then the rest asked for), never the early or slow lists. A pass over the
/// screen had waited 184.6 s behind 2,111 slow-list jobs that held every
/// worker, 15 to 41 s each.
pub(crate) fn asked_workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_PIPELINE_ASKED_WORKERS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
            .min(8)
    })
}

pub(crate) fn next(screens_only: bool, asked_only: bool) -> Arc<Pending> {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let quiet = quiet_slow_limit() > slow_limit();
        let cap = if quiet { queue.slow_cap() } else { slow_limit() };
        if let Some(p) = queue.pop_in(screens_only, asked_only, cap) {
            return p;
        }
        if quiet {
            // (Woken again after QUIET: the slow list's limit can have risen.)
            queue = AVAILABLE.wait_timeout(queue, QUIET).unwrap_or_else(|e| e.into_inner()).0;
        } else {
            queue = AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// How many workers make pipelines: `asked` (`VICTORY_PIPELINE_WORKERS`, 1 to
/// 64), else three quarters of the logical processors, 2 to 24. They run below
/// the title's own threads, and a cold cache queues hundreds at once. The
/// driver compiles each pipeline on one thread, so after a translator change
/// thousands of compute pipelines wait on the workers; with a warm library
/// they sit idle (two thirds, at most 16, before).
pub(crate) fn worker_count(asked: Option<usize>, processors: usize) -> usize {
    worker_count_for(asked, processors, false)
}

pub(crate) fn worker_count_for(asked: Option<usize>, processors: usize, limited_ram: bool) -> usize {
    match asked {
        Some(n) => n.clamp(1, 64),
        None if limited_ram => (processors * 3 / 4).clamp(2, 8),
        None => (processors * 3 / 4).clamp(2, 24),
    }
}

/// Starts the workers ([`worker_count`]) on first use.
pub(crate) fn workers() -> bool {
    static RUNNING: OnceLock<bool> = OnceLock::new();
    *RUNNING.get_or_init(|| {
        let mut running = false;
        crate::indirect::early();
        let workers = worker_count_for(
            std::env::var("VICTORY_PIPELINE_WORKERS")
                .ok()
                .and_then(|v| v.trim().parse().ok()),
            std::thread::available_parallelism().map_or(2, |n| n.get()),
            crate::residency::limited_host_ram(),
        );
        tracing::info!(workers, "pipeline workers");
        GENERAL_WORKERS.store(workers, Ordering::Relaxed);
        if compute_kept() > 0 {
            let cap = workers.saturating_sub(compute_kept()).max(1);
            tracing::info!(cap, "workers for compute pipelines no draw asked for (VICTORY_COMPUTE_KEEP)");
            QUEUE.lock().unwrap_or_else(|e| e.into_inner()).early_compute_cap = cap;
        }
        let screens = if screens_first() { SCREEN_WORKERS } else { 0 };
        for i in 0..workers + screens + asked_workers() {
            let screens_only = (workers..workers + screens).contains(&i);
            let asked_only = i >= workers + screens;
            let spawned = std::thread::Builder::new()
                .name(format!("victory-pipelines-{i}"))
                .spawn(move || {
                    use windows_sys::Win32::System::Threading::{
                        GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_NORMAL,
                    };
                    // Below the title's own threads (loading, recording),
                    // and the streaming one, which is below normal itself
                    // (`VICTORY_PIPELINE_LOWEST=0`: level with it, as before),
                    // except while a draw waits ([`boost`]).
                    if !screens_only {
                        crate::cores::keep_off_the_frames_cores("victory-pipelines");
                    }
                    // A worker for what draws wait on alone is never at the
                    // lowest: its maker word says so, as a screen worker's does.
                    let not_lowest = screens_only || asked_only;
                    let base = base_priority(not_lowest);
                    // SAFETY: plain calls on our own thread.
                    let me = unsafe { u64::from(GetCurrentThreadId()) } | (u64::from(not_lowest) << 32);
                    let set = |priority| {
                        // SAFETY: a plain call on our own thread.
                        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
                    };
                    loop {
                        let p = next(screens_only, asked_only);
                        // Set at every pipeline: a waiting draw may have
                        // raised this thread during the last one ([`boost`]).
                        p.maker.store(me, Ordering::SeqCst);
                        let long = longest_first()
                            && p.was_slow.load(Ordering::Relaxed)
                            && super::super::library::slow_ms(&p.key) >= LONG_MS;
                        let waited = boosting() && p.waiters.load(Ordering::SeqCst) > 0;
                        if waited {
                            BOOSTED.fetch_add(1, Ordering::Relaxed);
                        }
                        set(if long || waited { THREAD_PRIORITY_NORMAL } else { base });
                        // (`LONG_MS` is also the slow-list time for a worker to be held on the fast cores.)
                        let hold = crate::cores::hold_long_on_fast_cores()
                            && p.was_slow.load(Ordering::Relaxed)
                            && super::super::library::slow_ms(&p.key) >= LONG_MS;
                        if hold {
                            crate::cores::hold_on_fast_cores(true);
                        }
                        if !screens_only && !asked_only {
                            GENERAL_BUSY.fetch_add(1, Ordering::Relaxed);
                        }
                        p.make();
                        p.maker.store(0, Ordering::SeqCst);
                        if !screens_only && !asked_only {
                            GENERAL_BUSY.fetch_sub(1, Ordering::Relaxed);
                        }
                        if hold {
                            crate::cores::hold_on_fast_cores(false);
                        }
                        if long {
                            set(base);
                        }
                        let slow = p.was_slow.swap(false, Ordering::Relaxed);
                        let unasked = p.was_unasked.swap(false, Ordering::Relaxed);
                        let early_compute = p.was_early_compute.swap(false, Ordering::Relaxed);
                        let compute = p.graphics.is_none() && compute_ahead_places().is_some();
                        if slow || unasked || early_compute || compute {
                            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                            queue.slow_now -= usize::from(slow);
                            queue.unasked_now -= usize::from(unasked);
                            queue.early_compute_now -= usize::from(early_compute);
                            queue.compute_now -= usize::from(compute);
                            AVAILABLE.notify_all();
                        }
                        if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
                            drained();
                        } else {
                            super::super::library::save_while_busy();
                        }
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "no pipeline worker");
            } else {
                running = true;
            }
        }
        if let Some(every) = save_timer() {
            tracing::info!(secs = every.as_secs(), "pipeline library also saved on a timer");
            let saver = std::thread::Builder::new().name("victory-pipelines-save".into()).spawn(move || loop {
                std::thread::sleep(every);
                super::super::library::save(false);
            });
            if let Err(e) = saver {
                tracing::warn!(error = %e, "no pipeline library saver");
            }
        }
        running
    })
}

/// `VICTORY_LIBRARY_SAVE_TIMER_S=N`: the library is also saved every N
/// seconds (5 to 3600) on a thread of its own. The workers save only after a
/// pipeline is made, and the save when the queue runs dry is skipped inside
/// the 20 s window of the one before, so the last pipelines of a burst wait
/// for the next pipeline to be saved; with none made before the process ends
/// without an exit save, they are lost. A save with nothing added writes
/// nothing. Unset (the default): no timer.
pub(crate) fn save_timer() -> Option<Duration> {
    save_timer_from(std::env::var("VICTORY_LIBRARY_SAVE_TIMER_S").ok().as_deref())
}

pub(crate) fn save_timer_from(v: Option<&str>) -> Option<Duration> {
    let secs: u64 = v?.trim().parse().ok()?;
    (secs > 0).then(|| Duration::from_secs(secs.clamp(5, 3600)))
}

/// The workers ran out of work: logged after a batch of 10 or more, and
/// the cache saved (at most every 20 s).
pub(crate) fn drained() {
    use super::super::library::{EARLY, LOADED, MADE};
    if PEAK.swap(0, Ordering::Relaxed) >= 10 {
        tracing::info!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            started_early = EARLY.load(Ordering::Relaxed),
            boosted = BOOSTED.load(Ordering::Relaxed),
            "host pipelines all made"
        );
    }
    super::super::refused::summary(false);
    super::super::library::save(false);
}
