use super::*;

/// Once a second, before a submission starts: lets go of what nothing
/// names any more (copies of windows of title memory, staging buffers,
/// host copies of textures the title fills).
/// `VICTORY_SWEEP=0` keeps everything, as before.
pub(crate) fn sweep() {
    // The in-place probe and census, if asked for (`VICTORY_INPLACE_PROBE`).
    crate::inplace::tick();
    crate::tilepool::probe_once();
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_SWEEP").is_none_or(|v| v != "0")) {
        return;
    }
    let mut reclaimed_request = false;
    if crate::draw::take_idle_reclaim_request() {
        crate::resource::let_go_idle();
        reclaimed_request = true;
    }
    // Slot eviction chosen off this thread since the last sweep: carried out
    // here, at every submission's sweep (`VICTORY_SLOT_EVICT_ASIDE`).
    crate::resource::slot_evict_ready();
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 1000
        || LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::book::check();
    crate::residency::refresh();
    // (Every sweep: the send memory in use lately, which its trim keeps.)
    send::tick();
    let pressured = crate::residency::pressured();
    if pressured {
        if idle_reclaim() {
            crate::list::trim_idle(now);
        }
        trim_spare_uploads();
        trim_spare_chunks();
        crate::texback::sweep_read_backs();
        send::trim();
        crate::texture::trim_spare_linear();
    }
    crate::shadow::trim_snapshot_pool(pressured);
    uav_pool::sweep_uav_spare();
    let video = host().and_then(|h| h.video_memory());
    crate::pool::room(video);
    memory_now(video);
    crate::pipeline::trim_library();
    crate::shadow::let_go_idle();
    crate::texture::let_go_idle();
    if !reclaimed_request {
        crate::resource::let_go_idle();
    }
}

/// Once a second at info: the process's committed memory and the card's
/// memory in use (for the scene-change benchmark's table): whether they
/// climb at scene changes, where residency waits pile up.
pub(crate) fn memory_now(video: Option<[u64; 4]>) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    let [budget, used, _, shared] = video.unwrap_or_default();
    let breakdown = if std::env::var_os("VICTORY_CARD_BREAKDOWN").is_some() {
        format!("; {}", crate::resource::breakdown())
    } else {
        String::new()
    };
    tracing::info!(
        "memory now: committed {} MB, the card's own {} MB in use of a budget of {} MB, the PC's shared with the card {} MB in use{}",
        c.PagefileUsage >> 20,
        used >> 20,
        budget >> 20,
        shared >> 20,
        breakdown
    );
}

/// The number of the newest submission begun, and of the newest of which all
/// before it have finished too.
pub(crate) fn submissions() -> (u64, u64) {
    (STARTED.load(Ordering::Acquire), FINISHED.load(Ordering::Acquire))
}

/// Drops `object` once every submission running now has finished: at once
/// if none is.
pub(crate) fn retire<T: 'static>(object: T) {
    // (Those the title made and the host has not begun get the next numbers.)
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if bury_lag() == 0 && started <= FINISHED.load(Ordering::Acquire) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
    retired_shard()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back((started, Retired::Any(Box::new(object))));
}

/// [`retire`] for a resource.
pub(crate) fn retire_resource(object: ID3D12Resource) {
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if bury_lag() == 0 && started <= FINISHED.load(Ordering::Acquire) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
    retired_shard()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back((started, Retired::Resource(object)));
}

/// How many submissions later than it could (the last one that may use it
/// has finished) an object let go is dropped, and a host list that has run
/// is reset, about two frames: the device losses of the night of 2026-11-25
/// were page faults in memory nothing of ours named any more, at no command
/// in particular. Objects let go while nothing runs wait as well: lists
/// recorded and not yet sent may name them. `VICTORY_BURY_LAG=0`: not.
pub(crate) fn bury_lag() -> u64 {
    static LAG: OnceLock<u64> = OnceLock::new();
    *LAG.get_or_init(|| {
        let default = if crate::residency::limited_host_ram() { 16 } else { 64 };
        std::env::var("VICTORY_BURY_LAG").ok().and_then(|v| v.parse().ok()).unwrap_or(default)
    })
}

pub(crate) fn bury_pool() -> Option<&'static BuryPool> {
    static POOL: OnceLock<Option<&'static BuryPool>> = OnceLock::new();
    *POOL.get_or_init(|| {
        let pool: &'static BuryPool = Box::leak(Box::new(BuryPool {
            queue: Mutex::new(std::collections::VecDeque::new()),
            ready: std::sync::Condvar::new(),
        }));
        std::thread::Builder::new()
            .name("victory-bury".into())
            .spawn(move || {
                loop {
                    let batch = {
                        let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
                        while q.is_empty() {
                            q = pool.ready.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                        q.pop_front()
                    };
                    drop(batch);
                }
            })
            .ok()
            .map(|_| pool)
    })
}

/// Drops what waited for submissions up to `finished` ([`bury_lag`]). The
/// numbers come in order within each thread's shard.
pub(crate) fn bury(finished: u64) {
    const MAX_PENDING_BATCHES: usize = 64;
    uav_pool::drain_retired_uavs(finished);
    let finished = finished.saturating_sub(bury_lag());
    let timing = relay_timing().then(Instant::now);
    let mut done: Vec<(u64, Retired)> = Vec::new();
    let mut lock_time = timing.map(|_| Duration::ZERO);
    for shard in &RETIRED {
        let asked = timing.map(|_| Instant::now());
        let mut retired = shard.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(asked), Some(total)) = (asked, lock_time.as_mut()) {
            *total += asked.elapsed();
        }
        let n = retired.iter().take_while(|(at, _)| *at <= finished).count();
        if n > 0 {
            done.extend(retired.drain(..n));
        }
    }
    if done.is_empty() && timing.is_none() {
        return;
    }
    if timing.is_none()
        && let Some(pool) = bury_pool()
    {
        let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() < MAX_PENDING_BATCHES {
            q.push_back(done);
            drop(q);
            pool.ready.notify_one();
            return;
        }
    }
    let count = done.len();
    let drained = timing.map(|_| Instant::now());
    drop(done);
    if let (Some(start), Some(lock_time), Some(drained)) = (timing, lock_time, drained) {
        let total = start.elapsed();
        if total >= Duration::from_millis(5) {
            tracing::info!(
                finished,
                objects = count,
                thread = std::thread::current().name().unwrap_or("unnamed"),
                total_us = total.as_micros() as u64,
                lock_us = lock_time.as_micros() as u64,
                drain_us = drained.duration_since(start).saturating_sub(lock_time).as_micros() as u64,
                release_us = total.saturating_sub(drained.duration_since(start)).as_micros() as u64,
                "slow retirement"
            );
        }
    }
}

pub(crate) fn trail_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TRAIL").is_none_or(|v| v != "0"))
}

/// Microseconds since the first call.
pub(crate) fn now_us() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

/// The calling thread, as the log's other lines name threads.
pub(crate) fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}

/// Notes something done to the host's objects ([`TRAIL`]); `what` is only
/// run when the trail is kept.
pub(crate) fn trail(what: impl FnOnce() -> String) {
    if !trail_on() {
        return;
    }
    let entry = (now_us(), thread_id(), what());
    let mut trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    if trail.len() >= TRAIL_MOST {
        trail.pop_front();
    }
    trail.push_back(entry);
}

pub(crate) fn submitting(phase: u64, lists: usize) {
    SUBMITTING[1].store(lists as u64, Ordering::Relaxed);
    SUBMITTING[2].store(now_us(), Ordering::Relaxed);
    SUBMITTING[0].store(phase, Ordering::Relaxed);
}

/// What was going on when the host device went: whether a submission was
/// on the card, the pipeline library's state and the calls running in it,
/// and the trail.
pub(crate) fn removal_context() -> String {
    use std::fmt::Write;
    let now = now_us();
    let ms = |at: u64| now.saturating_sub(at) as f64 / 1000.0;
    let phase = match SUBMITTING[0].load(Ordering::Relaxed) {
        0 => "between submissions (nothing of ours was running on the card)",
        1 => "preparing a submission (nothing of ours was running on the card)",
        2 => "waiting for the card to run a submission",
        _ => "copying back what a submission wrote (nothing of ours was running on the card)",
    };
    let mut text = format!(
        "the submitting thread was {phase}, of {} lists, for {:.1} ms; {}; objects let go at once {} and after a running submission {}; submissions started {} finished {}",
        SUBMITTING[1].load(Ordering::Relaxed),
        ms(SUBMITTING[2].load(Ordering::Relaxed)),
        crate::pipeline::library_removal_note(),
        RETIREMENTS[0].load(Ordering::Relaxed),
        RETIREMENTS[1].load(Ordering::Relaxed),
        STARTED.load(Ordering::Relaxed),
        FINISHED.load(Ordering::Relaxed),
    );
    let trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    let _ = write!(text, "; the last {} things done, newest last:", trail.len());
    for (at, thread, what) in trail.iter() {
        let _ = write!(text, "\n  {:.1} ms before, thread {thread}: {what}", ms(*at));
    }
    text
}

/// Says [`removal_context`] in the log, once: called by whoever finds the
/// host device removed.
pub(crate) fn log_removal_context() {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !(trail_on() || dred_any()) || SAID.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::error!("when the host device went: {}", removal_context());
    if dred_any() {
        let data = host().map(|h| h.removal_data(&[])).unwrap_or_default();
        tracing::error!("device-removed data{}", if data.is_empty() { "; none" } else { &data });
    }
}

/// The thread that holds the submission lock starts (`on`) or stops
/// working; whether it worked until now.
pub(crate) fn working(on: bool) -> bool {
    gaps::change(gaps::Change::Work(on));
    let now = now_us() + 1;
    let since = WORKING[1].swap(if on { now } else { 0 }, Ordering::Relaxed);
    if since != 0 {
        WORKING[0].fetch_add(now.saturating_sub(since), Ordering::Relaxed);
    }
    since != 0
}

/// [`WORKING`] as of now: microseconds worked so far.
pub(crate) fn worked() -> u64 {
    let since = WORKING[1].load(Ordering::Relaxed);
    let now = if since != 0 { (now_us() + 1).saturating_sub(since) } else { 0 };
    WORKING[0].load(Ordering::Relaxed) + now
}

/// The thread that holds the submission lock stood waiting for the card
/// from `since` until now ([`CARD_CLOCK_US`]).
pub(crate) fn stood(since: std::time::Instant) {
    let us = since.elapsed().as_micros() as u64;
    CARD_CLOCK_US[2].fetch_add(us, Ordering::Relaxed);
    if let Some(trace) = crate::run_trace::recorder() { trace.waited(us); }
    crate::texture::ahead::submit_waited(us);
}

/// The clock's thread: waits for the newest signal sent and notes when the
/// card got there with nothing newer behind it.
pub(crate) fn card_clock_watch(clock: &'static CardClock) {
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        return;
    };
    let mut seen = 0;
    loop {
        let target = {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.0 == seen {
                state = clock.sent.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.0
        };
        // SAFETY: the clock's fence and this thread's event.
        seen = target;
        if unsafe {
            clock.fence.SetEventOnCompletion(target, event).is_err()
                || WaitForSingleObject(event, INFINITE) != WAIT_OBJECT_0
                || !(target..u64::MAX).contains(&clock.fence.GetCompletedValue())
        } {
            continue;
        }
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 == target && state.1.is_none() {
            state.1 = Some((std::time::Instant::now(), worked()));
            gaps::change(gaps::Change::Empty(true));
            crate::timeline::point("queue observed empty", target);
        }
    }
}

/// For the frame-rate line: [`CARD_CLOCK_US`] per frame, `ms` being the
/// frame's time. Returns the panel's GPU busy estimate and submit wait.
pub(crate) fn card_clock_line(frames: f64, ms: f64) -> [f64; 2] {
    gaps::report();
    let [idle, behind, stood] = [0, 1, 2].map(|i| CARD_CLOCK_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
    tracing::info!(
        "the card's clock per frame: nothing of ours queued {idle:.1} ms (the card about {:.0}% busy by this count), \
         {behind:.1} ms of that while the submitting thread was working (the card idle behind us), the rest outside marked submit work; the submitting thread stood waiting for the card {stood:.1} ms",
        if ms > 0.0 { (100.0 * (1.0 - idle / ms)).clamp(0.0, 100.0) } else { 0.0 }
    );
    [ms - idle.min(ms), stood]
}
