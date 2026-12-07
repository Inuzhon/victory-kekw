use super::*;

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
    if !(prefetch_on() && super::super::super::library::wanted_early(&p.key)) && !super::super::super::route::wants(&p.key) {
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
        let Some(dir) = super::super::super::library::folder() else { return };
        let _ = std::thread::Builder::new().name("victory-pipeline-prefetch".into()).spawn(move || {
            let began = Instant::now();
            let wanted = super::super::super::library::early_keys();
            let recipes = super::super::super::known::recipes(&dir, &wanted);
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
    super::super::super::route::start();
    early_start(p);
}

pub(crate) fn prefetch_route(p: Pending) -> bool {
    if p.left_out.is_some() || p.shaders.is_empty() || !super::super::super::route::wants(&p.key) {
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
    if !p.shaders.is_empty() && (p.scene_input || screen || super::super::super::library::wanted_early(&p.key)) {
        super::super::super::library::EARLY.fetch_add(1, Ordering::Relaxed);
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
