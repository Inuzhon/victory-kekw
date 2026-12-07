use super::*;

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    let usage = p.usage.get_or_init(|| {
        super::super::route::first_use(&p.key, p.made.get().is_some_and(Option::is_some), p.left_out.is_some());
        // A still-pending pipeline was requested by the title too. Prewarm it
        // on the next launch, even if this run never got to use it.
        if p.left_out.is_none() {
            super::super::library::note_used(&p.key);
        }
        super::super::usage::register(&p.key, &p.shaders, p.left_out.is_some())
    });
    if let Some(record) = usage {
        record.request();
    }
    if p.left_out.is_some() {
        LEFT_OUT.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    if p.made.get().is_none() {
        let frame = crate::frame::current();
        p.asked_frame.store(frame, Ordering::Relaxed);
        start(p, REQUESTED);
        // (A compile put off for memory is not waited for: nothing makes it
        // until its pause is over.)
        if !p.retry_waits() {
            if p.graphics.is_none() && compute_waits() && compute_room(frame) {
                // Made here, or waited for while a worker makes it.
                let began = Instant::now();
                p.make();
                compute_spent(frame, began.elapsed());
            } else {
                let frame = crate::frame::current();
                wait(p, frame);
                if p.graphics.is_some() && p.made.get().is_none() {
                    p.dropped_draws.fetch_add(1, Ordering::Relaxed);
                }
                if p.made.get().is_none() {
                    dropped(p, frame);
                }
            }
        }
    }
    if p.screen && p.screen_dropped.load(Ordering::Relaxed) != u64::MAX {
        screen_drawn(p);
    }
    p.made.get()?.as_ref()
}

/// The host pipeline if it is made; otherwise queues it (on first use) and
/// returns `None` at once, for a draw that has another pipeline to fall back
/// on meanwhile.
pub(crate) fn made_or_start(p: &Arc<Pending>) -> Option<&HostPipeline> {
    let usage = p.usage.get_or_init(|| {
        super::super::route::first_use(&p.key, p.made.get().is_some_and(Option::is_some), p.left_out.is_some());
        if p.left_out.is_none() {
            super::super::library::note_used(&p.key);
        }
        super::super::usage::register(&p.key, &p.shaders, p.left_out.is_some())
    });
    if let Some(record) = usage {
        record.request();
    }
    if p.left_out.is_some() {
        return None;
    }
    match p.made.get() {
        Some(made) => made.as_ref(),
        None => {
            start(p, REQUESTED);
            None
        }
    }
}

pub(crate) fn dropped(p: &Arc<Pending>, frame: u64) {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_DROP_LOG").is_none_or(|v| v != "0")) {
        return;
    }
    static DROPPED: Mutex<Option<Dropped>> = Mutex::new(None);
    let mut d = DROPPED.lock().unwrap_or_else(|e| e.into_inner());
    let d = d.get_or_insert_with(Dropped::default);
    if d.frame != frame {
        if d.draws > 0 {
            let now = Instant::now();
            if d.logged_at.is_none_or(|at| now - at >= Duration::from_secs(1)) {
                d.logged_at = Some(now);
                d.lines = 0;
            }
            if d.lines < 4 {
                d.lines += 1;
                tracing::info!(
                    frame = d.frame,
                    draws = d.draws,
                    pipelines = d.pipelines.len(),
                    frames_not_logged = d.skipped,
                    keys = %d.keys.join(" "),
                    "draws dropped for pipelines not made yet"
                );
                d.skipped = 0;
            } else {
                d.skipped += 1;
            }
        }
        d.frame = frame;
        d.draws = 0;
        d.pipelines.clear();
        d.keys.clear();
    }
    d.draws += 1;
    if d.pipelines.insert(Arc::as_ptr(p) as usize) && d.keys.len() < 16 {
        d.keys.push(p.key.clone());
    }
}

/// Whether a dispatch waits for its compute pipeline until it is made,
/// whatever the frame's budget ([`wait_budget`]); a draw still waits within
/// the budget and is dropped while its pipeline is not there.
///
/// A dropped draw is drawn again in the next frame. A dropped dispatch may
/// not be: the title runs some compute passes once, when a scene changes
/// (a buffer reset or cleared), and what they leave is read for as long as
/// the scene lasts. In the prison corridor a compute program met for the
/// first time took 4.4 s to make on a 16 GB machine; its one dispatch was
/// dropped after the half second of budget, and the windows of the room
/// before stayed blended over the whole picture for minutes (run 195).
/// A wait of seconds once (the pipeline library has it on the next run)
/// against a picture wrong until the scene ends.
/// On by default; `VICTORY_PIPELINE_COMPUTE_WAIT=0`: within the budget, as
/// before.
pub(crate) fn compute_waits_most() -> Duration {
    static MOST: OnceLock<Duration> = OnceLock::new();
    *MOST.get_or_init(|| {
        let ms = std::env::var("VICTORY_PIPELINE_COMPUTE_WAIT_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(3000);
        Duration::from_millis(ms)
    })
}

/// A delayed request or completion must leave a newer frame's budget intact.
pub(crate) fn time_for_frame(spent: &mut (u64, Duration), frame: u64) -> Option<&mut Duration> {
    if spent.0 == u64::MAX || frame > spent.0 {
        *spent = (frame, Duration::ZERO);
    }
    (spent.0 == frame).then_some(&mut spent.1)
}

/// Whether a dispatch of `frame` may still wait for its compute pipeline
/// until it is made: after completed waits reach [`compute_waits_most`]
/// (`VICTORY_PIPELINE_COMPUTE_WAIT_MS`, 3000), later dispatches use the ordinary
/// budget. An inline call can still run over the remaining time. On a first
/// run, with nothing in the pipeline library,
/// one frame of the prologue met dozens of compute programs and made them
/// one after the other for over 30 s; the title's own watchdog ends the game
/// when its frames stop that long (the access violation at
/// `+0x23cf683`, #1031, #1428).
pub(crate) fn compute_room(frame: u64) -> bool {
    let mut spent = COMPUTE_SPENT.lock().unwrap_or_else(|e| e.into_inner());
    time_for_frame(&mut spent, frame).is_some_and(|time| *time < compute_waits_most())
}

/// `took` was waited by a dispatch of `frame` for its compute pipeline.
pub(crate) fn compute_spent(frame: u64, took: Duration) {
    let mut spent = COMPUTE_SPENT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(time) = time_for_frame(&mut spent, frame) else { return };
    *time += took;
    if *time >= compute_waits_most() && *time - took < compute_waits_most() {
        tracing::info!(frame, waited_ms = time.as_millis() as u64, "compute pipelines: this frame waited its most for them; the rest are made by the workers");
    }
}

pub(crate) fn compute_waits() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_COMPUTE_WAIT").is_none_or(|v| v != "0"))
}

/// Makes `p` on this thread if it is not made yet (waiting for a worker
/// that is making it); whether it has a host pipeline.
pub(crate) fn now(p: &Arc<Pending>) -> bool {
    if p.left_out.is_some() {
        return false;
    }
    p.make();
    p.made.get().is_some_and(|made| made.is_some())
}

/// `VICTORY_PIPELINE_PREFETCH=0`: the early list's pipelines are started only
/// when the title creates them, as before.
pub(crate) fn prefetch_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_PREFETCH").is_none_or(|v| v != "0"))
}

/// The pending pipeline for a title pipeline just described: the one made
/// ready for its key if there is one (it may be made already), else `p`.
///
/// Why: the title creates about 900 of the early list's pipelines only when
/// it loads a save, seconds before the world's first frame; loaded from the
/// library then, at 0.2 s each while the title's threads run, 150 were still
/// queued at that frame and the world came in at 3 to 15 fps for 30 to 45 s
/// (RTX 3060). Started from the book at the title's first pipeline, they
/// are loaded during the logos and the menu.
pub(crate) fn adopt(p: Pending) -> Arc<Pending> {
    if !(prefetch_on() && super::super::library::wanted_early(&p.key)) && !super::super::route::wants(&p.key) {
        return Arc::new(p);
    }
    let mut map = PREFETCHED.lock().unwrap_or_else(|e| e.into_inner());
    map.get_or_insert_default().entry(p.key.clone()).or_insert_with(|| Arc::new(p)).clone()
}

/// At the title's first pipeline: the early list's pipelines are described
/// from the book and started (once, on a thread of their own).
pub(crate) fn prefetch() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !prefetch_on() {
        return;
    }
    ONCE.call_once(|| {
        let Some(dir) = super::super::library::folder() else { return };
        let _ = std::thread::Builder::new().name("victory-pipeline-prefetch".into()).spawn(move || {
            let began = Instant::now();
            let wanted = super::super::library::early_keys();
            let recipes = super::super::known::recipes(&dir, &wanted);
            let described = recipes.len();
            let mut started = 0;
            for (shaders, graphics) in recipes {
                let p = adopt(Pending::new(shaders, graphics));
                if p.queue_state.load(Ordering::Relaxed) == NOT_QUEUED && p.made.get().is_none() {
                    started += 1;
                }
                early_start(&p);
            }
            tracing::info!(
                wanted = wanted.len(),
                described,
                started,
                ms = began.elapsed().as_millis() as u64,
                "the early list's pipelines started from the book (VICTORY_PIPELINE_PREFETCH=0: not)"
            );
        });
    });
}

/// At the title's creation of a pipeline: starts it at once if an earlier
/// run drew with it (during loading, so the world's first frames find it),
/// or if it is a confirmed opening-scene / bake producer.
pub(crate) fn early(p: &Arc<Pending>) {
    prefetch();
    super::super::route::start();
    early_start(p);
}

pub(crate) fn prefetch_route(p: Pending) -> bool {
    if p.left_out.is_some() || p.shaders.is_empty() || !super::super::route::wants(&p.key) {
        return false;
    }
    let p = adopt(p);
    if p.usage.get().is_some() || p.queue_state.load(Ordering::Relaxed) != NOT_QUEUED {
        return false;
    }
    start(&p, EARLY);
    true
}

pub(crate) fn early_start(p: &Arc<Pending>) {
    if p.left_out.is_some() {
        return;
    }
    let screen = p.screen && screens_first() && screen_early();
    if !p.shaders.is_empty() && (p.scene_input || screen || super::super::library::wanted_early(&p.key)) {
        super::super::library::EARLY.fetch_add(1, Ordering::Relaxed);
        start(p, if p.scene_input { REQUESTED } else { EARLY });
    }
}

/// Whether the frame's budget is one for all threads together: a thread
/// that waits takes what is left of it and gives back what it did not
/// use. Counted only when a wait had ended, the budget was one per thread:
/// each of the title's five recording threads began its first wait of a
/// frame with nothing counted yet and waited the whole half second, 2.5 s
/// of waiting in every frame in which pipelines were being made (runs
/// 34-49: "2504 ms waiting for pipelines" in each such frame).
/// On by default; `VICTORY_PIPELINE_WAIT_SHARED=0` counts as before.
pub(crate) fn shared_budget() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_WAIT_SHARED").is_none_or(|v| v != "0"))
}

/// Whether the worker making a pipeline a draw waits for runs at the title's
/// own priority while the draw waits. Workers run at the lowest priority
/// (`VICTORY_PIPELINE_LOWEST`), below every title thread: at world entry the
/// title keeps every core busy, and a recording thread waiting for a
/// pipeline (up to `VICTORY_PIPELINE_WAIT_MS` of its frame) can stall behind
/// a starved worker for what a library load does in milliseconds. The waiting
/// thread does nothing meanwhile, so the worker takes its share; the priority
/// goes back when the wait ends, or at the worker's next pipeline. On by
/// default; `VICTORY_PIPELINE_BOOST=0`: as before.
pub(crate) fn boosting() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_BOOST").is_none_or(|v| v != "0"))
}

/// A worker's own priority between boosts.
pub(crate) fn base_priority(screens_only: bool) -> i32 {
    use windows_sys::Win32::System::Threading::{THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_LOWEST};
    let lowest = !screens_only && std::env::var_os("VICTORY_PIPELINE_LOWEST").is_none_or(|v| v != "0");
    if lowest { THREAD_PRIORITY_LOWEST } else { THREAD_PRIORITY_BELOW_NORMAL }
}

/// Sets the priority of the worker making `p`, if one is: the title's own
/// (`up`) or the worker's base again.
pub(crate) fn boost(p: &Pending, up: bool) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenThread, SetThreadPriority, THREAD_PRIORITY_NORMAL, THREAD_SET_LIMITED_INFORMATION,
    };
    if !boosting() {
        return;
    }
    let maker = p.maker.load(Ordering::SeqCst);
    if maker == 0 {
        return;
    }
    let (id, screens_only) = (maker as u32, maker >> 32 != 0);
    // SAFETY: a thread of this process by id; the handle is closed here. A
    // worker that moved on meanwhile takes its base again at its next
    // pipeline.
    unsafe {
        let thread = OpenThread(THREAD_SET_LIMITED_INFORMATION, 0, id);
        if thread.is_null() {
            return;
        }
        let priority = if up { THREAD_PRIORITY_NORMAL } else { base_priority(screens_only) };
        if SetThreadPriority(thread, priority) != 0 && up {
            BOOSTED.fetch_add(1, Ordering::Relaxed);
        }
        CloseHandle(thread);
    }
}

pub(crate) fn since_epoch_us() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// A frame reached our window.
pub(crate) fn presented() {
    if held_limit().is_some() {
        PRESENTED_US.store(since_epoch_us() + 1, Ordering::Relaxed);
    }
}

/// How long the title may go without a present before pipeline waits stop
/// (`VICTORY_HELD_FRAME_MS`, off by default). The title's GPU watchdog (the
/// thread at image+0x2215a60) counts 30 one-second looks at the frame tick
/// and then writes to address 0. Budgets are per title frame, so on a cold
/// library one frame that is held can still wait a whole budget for each of
/// several passes and stay held past 30 s.
pub(crate) fn held_limit() -> Option<Duration> {
    static LIMIT: OnceLock<Option<Duration>> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        // With every draw waiting ([`wait_all`]): 20 s unless set.
        let millis = match std::env::var("VICTORY_HELD_FRAME_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
            Some(ms) => ms,
            None if wait_all() => 20_000,
            None => return None,
        };
        tracing::info!(millis, "pipeline waits stop once a frame is held this long");
        (millis > 0).then(|| Duration::from_millis(millis))
    })
}

/// What is left of [`held_limit`] since the last present (`None`: no limit,
/// or nothing presented yet). Past it, says so once for that present.
pub(crate) fn held_room() -> Option<Duration> {
    let limit = held_limit()?;
    let at = PRESENTED_US.load(Ordering::Relaxed);
    if at == 0 {
        return None;
    }
    let held = Duration::from_micros(since_epoch_us().saturating_sub(at - 1));
    let room = limit.saturating_sub(held);
    if room.is_zero() && HELD_TOLD.swap(at, Ordering::Relaxed) != at {
        tracing::warn!(
            held_ms = held.as_millis() as u64,
            still_being_made = waiting(),
            "a frame held past VICTORY_HELD_FRAME_MS: its draws do not wait for pipelines until the next present"
        );
    }
    Some(room)
}

/// Whether a draw waits only for a pipeline a worker can make now: one
/// being made, or one queued while a worker is free. On a cold driver cache
/// the world's first 25 s had every worker in a driver compile of about
/// 10 s, 250 requested pipelines queued behind them, and each new one met
/// took the frame's whole 500 ms before its draws were dropped: 2 to 3 fps.
/// Its draws are dropped from the first frame on, as they were after the
/// wait. Passes over the screen keep waiting.
/// `VICTORY_PIPELINE_WAIT_FREE=1`: on. Off by default.
pub(crate) fn wait_free_only() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_WAIT_FREE").is_some_and(|v| v == "1"))
}

/// Whether a pass over the screen whose wait ran out once is not waited for
/// again: its draws are dropped until a worker has made it, as other draws'
/// are past their budget. In one run's world loading every screen wait that
/// reached the 10 s budget ended without the pipeline (55 waits, 550 s) and
/// 34 of the 43 waits after such a one ran out again, while every wait under
/// 5 s got its pipeline. `VICTORY_SCREEN_WAIT_ONCE=1`; off by default.
pub(crate) fn screen_wait_once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SCREEN_WAIT_ONCE").is_some_and(|v| v == "1"))
}

/// Waits for a build or a memory deferral. Returns whether the budget ran out.
pub(crate) fn wait_for_pipeline(p: &Pending, started: Instant, budget: Duration) -> bool {
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    // A driver-retry worker can release its claim because another key took the
    // shared slot. The cooldown can expire before the waiter runs again;
    // only a future demand can queue another attempt.
    while p.made.get().is_none()
        && !p.retry_waits()
        && !(p.driver_oom.load(Ordering::Relaxed) && p.queue_state.load(Ordering::Relaxed) == NOT_QUEUED)
    {
        let rest = budget.saturating_sub(started.elapsed());
        if rest.is_zero() {
            return true;
        }
        let _span = crate::timeline::span("wait for demanded pipeline");
        held = done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
    }
    false
}

/// The time a draw may wait, reserving it while the draw waits when the
/// frame's budget is shared between recording threads.
pub(crate) fn reserve_wait(spent: &mut (u64, Duration), frame: u64, budget: Duration, room: Option<Duration>, shared: bool) -> Duration {
    let Some(time) = time_for_frame(spent, frame) else { return Duration::ZERO };
    let left = budget.saturating_sub(*time).min(room.unwrap_or(Duration::MAX));
    if shared {
        *time += left;
    }
    left
}

/// Waits for `p` while frame `frame` has budget left.
pub(crate) fn wait(p: &Pending, frame: u64) {
    let screen = p.waits_as_screen();
    if screen && p.ran_out.load(Ordering::Relaxed) {
        return;
    }
    let budget = if screen { screen_budget() } else { wait_budget() };
    let room = held_room();
    if budget.is_zero() || room.is_some_and(|r| r.is_zero()) {
        return;
    }
    if !screen
        && wait_free_only()
        && p.queue_state.load(Ordering::Relaxed) != MAKING
        && GENERAL_BUSY.load(Ordering::Relaxed) >= GENERAL_WORKERS.load(Ordering::Relaxed)
    {
        return;
    }
    // The frame the budget belongs to, and what was waited of it (or is
    // taken by a thread waiting now); of the passes over the screen too.
    static SPENT: [Mutex<(u64, Duration)>; 2] = [const { Mutex::new((u64::MAX, Duration::ZERO)) }; 2];
    let spent_of = &SPENT[usize::from(screen)];
    let shared = shared_budget();
    let left = {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        reserve_wait(&mut spent, frame, budget, room, shared)
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    // A draw waits: the worker making it runs at the title's priority
    // meanwhile ([`boost`]).
    if p.waiters.fetch_add(1, Ordering::SeqCst) == 0 {
        boost(p, true);
    }
    let timed_out = wait_for_pipeline(p, started, left);
    if p.waiters.fetch_sub(1, Ordering::SeqCst) == 1 && p.made.get().is_none() {
        boost(p, false);
    }
    let waited = started.elapsed().min(left);
    if screen
        && timed_out
        && screen_wait_once()
        && p.made.get().is_none()
        && !p.ran_out.swap(true, Ordering::Relaxed)
    {
        tracing::info!(
            ms = waited.as_millis() as u64,
            shaders = ?p.shaders,
            "a pass over the screen ran out its wait: later frames draw without it until it is made (VICTORY_SCREEN_WAIT_ONCE)"
        );
    }
    if screen && waited > Duration::from_millis(500) {
        tracing::info!(
            ms = waited.as_millis() as u64,
            made = p.made.get().is_some(),
            frame,
            formats = ?target_formats(p),
            character = p.character,
            shaders = ?p.shaders,
            "a pass over the screen was waited for (VICTORY_SCREEN_WAIT_MS=0: dropped past half a second a frame)"
        );
    }
    if screen && p.made.get().is_none() {
        let _ = p.screen_dropped.compare_exchange(u64::MAX, frame, Ordering::Relaxed, Ordering::Relaxed);
    }
    {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        // A frame that began meanwhile has its own budget.
        if spent.0 == frame {
            if shared {
                spent.1 = spent.1.saturating_sub(left - waited);
            } else {
                spent.1 += waited;
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(
        crate::copystat::C::PipelineWaitUs,
        started.elapsed().as_micros() as u64,
    );
}

/// The formats a draw with `p` draws into.
pub(crate) fn target_formats(p: &Pending) -> &[DXGI_FORMAT] {
    p.graphics.as_ref().map_or(&[], |g| &g.targets.RTFormats[..g.targets.NumRenderTargets.min(8) as usize])
}

/// Logs the first draw of a pass over the screen that finds its pipeline
/// made after a frame had dropped it: whether the title draws such a pass
/// again or only once (a lighting table filled once and never again).
#[cold]
pub(crate) fn screen_drawn(p: &Pending) {
    if p.made.get().is_none_or(Option::is_none) {
        return;
    }
    let first = p.screen_dropped.swap(u64::MAX, Ordering::Relaxed);
    if first != u64::MAX {
        tracing::info!(
            dropped_at = first,
            frame = crate::frame::current(),
            formats = ?target_formats(p),
            shaders = ?p.shaders,
            "a pass over the screen dropped after its wait is drawn"
        );
    }
}

/// How many workers may make pipelines at once that are known to take long
/// and that no draw has asked for: a quarter of them. On a fresh cache (a
/// change of the translator or the driver) the early list begins with
/// programs that take tens of seconds each: all 16 workers were in them
/// through the whole of the title's loading, 97 pipelines made in 20 s, and
/// the first minute and a half of the world ran at 0.5 to 1.6 s a frame,
/// dropping up to 2,900 draws a frame (run shaders-1).
/// `VICTORY_PIPELINE_SLOW=0`: in the order the title creates them, as before.
///
/// Not while a warm library serves the run ([`serving`]): the slow list only
/// grows (a pipeline once slow to make stays on it), and from a library the
/// slow ones load as quickly as the others. Keeping them throttled at a
/// quarter of the workers and lowest priority lets hundreds of cached early
/// pipelines spill into world entry, where draws wait up to 500 ms for them.
/// The limit still holds for cold starts (no library or rejected library),
/// until the library is open, and while the run makes many pipelines afresh.
/// `VICTORY_PIPELINE_SLOW=1`: the limit with a warm library too, as before.
pub(crate) fn slow_limit() -> usize {
    static COLD: OnceLock<usize> = OnceLock::new();
    let cold = *COLD.get_or_init(|| (worker_count(None, std::thread::available_parallelism().map_or(2, |n| n.get())) / 4).max(1));
    static ASKED: OnceLock<Option<bool>> = OnceLock::new();
    let asked = *ASKED.get_or_init(|| match std::env::var_os("VICTORY_PIPELINE_SLOW") {
        Some(v) if v == "0" => Some(false),
        Some(v) if v == "1" => Some(true),
        _ => None,
    });
    slow_limit_for(asked, serving(), cold)
}

/// Whether a warm library serves this run: it is one an earlier run saved
/// and the host took, and at most one pipeline in four of those that came in
/// so far was made afresh by the driver.
pub(crate) fn serving() -> bool {
    use super::super::library::{LOADED, MADE};
    super::super::library::warm() && MADE.load(Ordering::Relaxed) * 4 <= LOADED.load(Ordering::Relaxed)
}

/// [`slow_limit`] for the switch (`Some(false)`: no limit, `Some(true)`: the
/// limit always), a warm library or not, and the limit of a cold start.
pub(crate) fn slow_limit_for(asked: Option<bool>, warm: bool, cold: usize) -> usize {
    match asked {
        Some(false) => usize::MAX,
        Some(true) => cold,
        None if warm => usize::MAX,
        None => cold,
    }
}

/// `VICTORY_PIPELINE_KEEP_FREE=n`: early and slow pipelines, which no draw
/// has asked for, take at most all workers but `n`, so a pipeline a draw asks
/// for finds a free worker. On a cold driver cache early ones held every
/// worker in the minute before the world, 6 s each, and the ones the world
/// asked for queued behind them: every frame then waited its 500 ms in vain
/// for 25 s. Off (0) by default.
pub(crate) fn keep_free() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        let n = std::env::var("VICTORY_PIPELINE_KEEP_FREE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        n.min(GENERAL_WORKERS.load(Ordering::Relaxed).saturating_sub(1))
    })
}

/// [`slow_limit`] while the title queues nothing else
/// (`VICTORY_PIPELINE_SLOW_QUIET`). `=all`: every worker; `=3/4`: three
/// quarters of them; unset or `=0`: a quarter at all times, as before. Once
/// the early list runs out, a quarter of the workers can sit on hundreds of
/// slow ones while the rest idle, and a drive later asks for them all at once.
pub(crate) fn quiet_slow_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let workers = worker_count(None, std::thread::available_parallelism().map_or(2, |n| n.get()));
        quiet_limit(std::env::var("VICTORY_PIPELINE_SLOW_QUIET").ok().as_deref(), workers, slow_limit())
    })
}

pub(crate) fn quiet_limit(asked: Option<&str>, workers: usize, slow: usize) -> usize {
    match asked.map(str::trim) {
        Some("all") => workers.max(slow),
        Some("3/4") => (workers * 3 / 4).max(slow),
        _ => slow,
    }
}

/// `VICTORY_PIPELINE_SLOW_FIRST=1`: the slow list's longest first (by the
/// longest each took before), and those of [`LONG_MS`] or more made at
/// normal priority, so one that takes minutes to translate is not started
/// last. Off by default: in the order queued.
pub(crate) fn longest_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_SLOW_FIRST").is_some_and(|v| v == "1"))
}

/// The unclaimed entry of `list` that took longest by `ms` (the first among
/// equals); claimed ones are dropped from it.
pub(crate) fn longest(list: &mut VecDeque<Arc<Pending>>, ms: impl Fn(&str) -> u64) -> Option<Arc<Pending>> {
    list.retain(|p| p.queue_state.load(Ordering::Relaxed) == EARLY);
    let at = (0..list.len()).max_by_key(|&i| (ms(&list[i].key), std::cmp::Reverse(i)))?;
    list.remove(at)
}

/// `VICTORY_COMPUTE_FIRST=1`: compute pipelines dispatches have asked for go
/// ahead of the graphics requests, the one the slow list says is made
/// soonest first (in the order asked among equals). The long ray-tracing
/// resolves ([`long_compute`]) keep their place in the order asked. With
/// `VICTORY_PIPELINE_COMPUTE_WAIT=0` a dispatch waits only within the frame's
/// budget, and in a cold run CS_DepthCopy (a full-screen depth copy, 1 ms to
/// make) waited 245 s behind 7 to 25 s ray-tracing creates while the world
/// stayed black. Off by default.
pub(crate) fn compute_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COMPUTE_FIRST").is_some_and(|v| v == "1"))
}


impl Pending {
pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
    Self::new_with(shaders, graphics, DeadRtPolicy::current())
}

pub(crate) fn new_with(
    shaders: Vec<Arc<Shader>>,
    graphics: Option<Box<GraphicsState>>,
    dead_rt: DeadRtPolicy,
) -> Pending {
    let mut key = blake3::Hasher::new();
    for s in &shaders {
        key.update(s.stage.as_bytes());
        key.update(s.hash.as_bytes());
    }
    key.update(graphics.as_ref().map(|g| g.describe()).unwrap_or_default().as_bytes());
    let scene_input = scene_input(&shaders);
    let screen = (graphics.as_ref().is_some_and(|g| g.screen_pass())
        && shaders.iter().all(|s| s.stage != "mesh"))
        || scene_input;
    let character = character_wait() && graphics.as_ref().is_some_and(|g| g.skinned());
    if character {
        let n = CHARACTERS.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::info!(n, "skinned pipelines, waited for as passes over the screen (VICTORY_CHARACTER_WAIT)");
        }
    }
    let left_out = left_out(&shaders, dead_rt);
    let long = long_compute(&shaders);
    Pending {
        screen,
        character,
        scene_input,
        left_out,
        long,
        shaders,
        graphics,
        queue_state: AtomicU8::new(NOT_QUEUED),
        was_slow: AtomicBool::new(false),
        was_unasked: AtomicBool::new(false),
        was_early_compute: AtomicBool::new(false),
        asked_frame: AtomicU64::new(0),
        screen_dropped: AtomicU64::new(u64::MAX),
        dropped_draws: AtomicU64::new(0),
        ran_out: AtomicBool::new(false),
        made: OnceLock::new(),
        key: key.finalize().to_hex()[..32].to_owned(),
        usage: OnceLock::new(),
        maker: AtomicU64::new(0),
        waiters: AtomicU32::new(0),
        building: Mutex::new(()),
        retry_at: AtomicU64::new(0),
        driver_oom: AtomicBool::new(false),
    }
}

pub(crate) fn key(&self) -> &str {
    &self.key
}

/// Whether it goes to the screen list and waits up to the screen's
/// budget.
pub(crate) fn waits_as_screen(&self) -> bool {
    (self.screen || self.character || (self.graphics.is_some() && wait_all())) && screens_first()
}

pub(crate) fn make(&self) {
    self.make_with(|driver_oom| {
        let _zone = victory_trace::tracy_zone!("Build D3D12 pipeline");
        let began = Instant::now();
        let made = HostPipeline::build(&self.shaders, self.graphics.as_deref(), Some(driver_oom));
        super::super::library::note_time(&self.key, began.elapsed().as_millis() as u64);
        made
    });
}

pub(crate) fn make_with(&self, build: impl FnOnce(&mut bool) -> Option<HostPipeline>) {
    {
        let _one = self.building.lock().unwrap_or_else(|e| e.into_inner());
        if self.made.get().is_none() && self.retry_blocked() {
            // A queued worker or synchronous caller may arrive after another
            // has deferred this same object. Release the queue entry as well.
            let _ = self.queue_state.compare_exchange(MAKING, NOT_QUEUED, Ordering::Relaxed, Ordering::Relaxed);
        } else if self.made.get().is_none() {
            let mut driver_oom = false;
            crate::memguard::take_deferred();
            // A failed translation must complete this queue entry and wake its waiters:
            // a panic left `made` empty for ever and the worker thread gone with it.
            let (built, deferred) = match catch_unwind(AssertUnwindSafe(|| build(&mut driver_oom))) {
                Ok(pipeline) => {
                    let guarded = crate::memguard::take_deferred();
                    if driver_oom && pipeline.is_none() {
                        self.driver_oom.store(true, Ordering::Relaxed);
                    }
                    (pipeline, guarded || driver_oom)
                }
                Err(_) => {
                    tracing::warn!(shaders = ?self.shaders, "host pipeline build panicked");
                    crate::memguard::take_deferred();
                    (None, false)
                }
            };
            let ready = built.is_some();
            if settle(&self.made, built, deferred) {
                super::super::route::finished(&self.key, ready);
            } else if self.made.get().is_none() {
                self.defer(driver_oom);
            }
        }
    }
    let (lock, done) = &DONE;
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
    done.notify_all();
}

/// Whether a compile the memory guard put off waits for its time to be
/// tried again.
pub(crate) fn retry_waits(&self) -> bool {
    let at = self.retry_at.load(Ordering::Relaxed);
    if at == 0 {
        return false;
    }
    let now = crate::host::now_ms();
    now < at || (self.driver_oom.load(Ordering::Relaxed) && now < NEXT_DRIVER_RETRY.load(Ordering::Relaxed))
}

/// Called under this pipeline's build lock, so duplicate worker/draw asks
/// cannot bypass its pause or spend a second global retry token.
pub(crate) fn retry_blocked(&self) -> bool {
    let at = self.retry_at.load(Ordering::Relaxed);
    if at == 0 {
        return false;
    }
    let now = crate::host::now_ms();
    now < at || (self.driver_oom.load(Ordering::Relaxed) && !reserve_driver_retry(&NEXT_DRIVER_RETRY, now))
}

/// The build was put off for the PC's low memory: queued again by the next
/// ask after [`RETRY_AFTER_MS`], not recorded as refused.
pub(crate) fn defer(&self, driver_oom: bool) {
    static GUARD: AtomicU64 = AtomicU64::new(0);
    static DRIVER: AtomicU64 = AtomicU64::new(0);
    let (counter, reason) = if driver_oom {
        (&DRIVER, "D3D12 returned E_OUTOFMEMORY")
    } else {
        (&GUARD, "memory guard")
    };
    let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_power_of_two() {
        tracing::warn!(
            shaders = ?self.shaders,
            so_far = n, reason,
            "host pipeline not made: {reason}; it is tried again {RETRY_AFTER_MS} ms later, its draws are dropped until then"
        );
    }
    self.retry_at.store(crate::host::now_ms() + RETRY_AFTER_MS, Ordering::Relaxed);
    self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
}
}


impl Queue {
pub(crate) const fn new() -> Self {
    Self {
        screen: VecDeque::new(),
        early: VecDeque::new(),
        slow: VecDeque::new(),
        slow_now: 0,
        promotions_since_sweep: 0,
        requested: VecDeque::new(),
        unasked_now: 0,
        others_at: None,
        early_compute_now: 0,
        early_compute_cap: usize::MAX,
        compute_now: 0,
    }
}

/// How many slow pipelines may be made at once now.
pub(crate) fn slow_cap(&self) -> usize {
    if self.others_at.is_none_or(|at| at.elapsed() >= QUIET) { quiet_slow_limit() } else { slow_limit() }
}

/// Queues an unrequested pipeline or promotes one queued at creation.
/// Returns whether it is new to the queue, or `None` if nothing changed.
pub(crate) fn push(&mut self, p: &Arc<Pending>, priority: u8) -> Option<bool> {
    let slow = slow_limit() != usize::MAX
        && super::super::library::slow(&p.key)
        && !(p.screen && screen_early());
    self.push_as(p, priority, slow)
}

pub(crate) fn push_as(&mut self, p: &Arc<Pending>, priority: u8, slow: bool) -> Option<bool> {
    let prev = p.queue_state.load(Ordering::Relaxed);
    if prev >= priority {
        return None;
    }
    p.queue_state.store(priority, Ordering::Relaxed);
    if priority == REQUESTED || !slow {
        self.others_at = Some(Instant::now());
    }
    if p.screen && screens_first() && screen_early() {
        // In the screen list since its creation.
        if prev == NOT_QUEUED {
            self.screen.push_back(p.clone());
        }
    } else if priority == REQUESTED && p.waits_as_screen() {
        self.screen.push_back(p.clone());
    } else if priority == REQUESTED {
        self.requested.push_back(p.clone());
    } else if slow {
        self.slow.push_back(p.clone());
    } else {
        self.early.push_back(p.clone());
    }
    if prev == EARLY {
        self.promotions_since_sweep += 1;
    }
    Some(prev == NOT_QUEUED)
}

#[allow(dead_code)]
pub(crate) fn pop(&mut self, screens_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
    self.pop_in(screens_only, false, slow_limit)
}

/// As [`Queue::pop`]; `asked_only`: of what draws are waiting on alone
/// ([`asked_workers`]), never the early or slow lists.
pub(crate) fn pop_in(&mut self, screens_only: bool, asked_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
    // Requested work can keep stale early entries behind an unclaimed one.
    // Sweep on a worker, only after enough promotions to pay for this scan.
    let early_slots = self.early.len() + self.slow.len();
    if self.promotions_since_sweep != 0 && self.promotions_since_sweep >= early_slots.div_ceil(2) {
        let early = |p: &Arc<Pending>| p.queue_state.load(Ordering::Relaxed) == EARLY;
        self.early.retain(early);
        self.slow.retain(early);
        self.promotions_since_sweep = 0;
    }
    // An early entry can have been promoted and claimed already.
    // While early compute ones hold all they may, a graphics one only.
    let compute_free = self.early_compute_now < self.early_compute_cap;
    let unclaimed = |list: &mut VecDeque<Arc<Pending>>| {
        if compute_free {
            return std::iter::from_fn(|| list.pop_front()).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY);
        }
        let at = list.iter().position(|p| p.graphics.is_some() && p.queue_state.load(Ordering::Relaxed) == EARLY)?;
        list.remove(at)
    };
    let mut p = self.screen.pop_front();
    let mut unasked = false;
    if p.is_none() && !screens_only {
        if compute_first() && compute_ahead_places().is_none_or(|n| self.compute_now < n) {
            p = compute_ahead(&mut self.requested, super::super::library::slow_ms);
        }
        if p.is_none() {
            p = if most_dropped_first() { most_dropped(&mut self.requested) } else { newest(&mut self.requested) }
                .map(|p| quickest(&mut self.requested, p));
        }
        let free = keep_free() == 0 || self.unasked_now + keep_free() < GENERAL_WORKERS.load(Ordering::Relaxed);
        let mut early = p.is_none() && free && !asked_only;
        if early {
            p = unclaimed(&mut self.early);
            unasked = p.is_some();
        }
        if p.is_none() && free && !asked_only && self.slow_now < slow_limit {
            p = if hits_first() {
                shortest(&mut self.slow, super::super::library::slow_ms)
            } else if longest_first() {
                longest(&mut self.slow, super::super::library::slow_ms)
            } else {
                unclaimed(&mut self.slow)
            };
            if let Some(p) = &p {
                p.was_slow.store(true, Ordering::Relaxed);
                self.slow_now += 1;
                unasked = true;
            }
        }
        early &= p.is_some();
        if let Some(p) = p.as_ref().filter(|p| early && p.graphics.is_none() && self.early_compute_cap != usize::MAX) {
            p.was_early_compute.store(true, Ordering::Relaxed);
            self.early_compute_now += 1;
        }
    }
    let p = p?;
    if unasked && keep_free() > 0 {
        p.was_unasked.store(true, Ordering::Relaxed);
        self.unasked_now += 1;
    }
    p.queue_state.store(MAKING, Ordering::Relaxed);
    if p.graphics.is_none() && compute_ahead_places().is_some() {
        self.compute_now += 1;
    }
    Some(p)
}
}
