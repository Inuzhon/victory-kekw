use super::*;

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
    use super::super::super::library::{LOADED, MADE};
    super::super::super::library::warm() && MADE.load(Ordering::Relaxed) * 4 <= LOADED.load(Ordering::Relaxed)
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
