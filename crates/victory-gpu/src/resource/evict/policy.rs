use super::*;

/// Decides `(idle_ms, most, unmapped_only)` for [`let_go_idle`].
///
/// When the card itself is pressured (`card_most != u64::MAX` or `card_idle < 60_000`),
/// VRAM eviction stays active even if host memory pressure (`host_idle`) is also
/// present, so mapped idle textures are still reclaimed to keep the card under
/// budget. Otherwise, when only host memory is pressured, only unmapped placed
/// textures are reclaimed using `host_idle`.
pub(crate) fn idle_sweep_policy(host_idle: Option<u64>, card_rule: (u64, u64)) -> (u64, u64, bool) {
    let (card_idle, card_most) = card_rule;
    let card_pressured = card_most != u64::MAX || card_idle < 60_000;
    if card_pressured {
        (card_idle, card_most, false)
    } else if let Some(ms) = host_idle {
        (ms, u64::MAX, true)
    } else {
        (card_idle, card_most, false)
    }
}

/// For the frame-rate line, with `VICTORY_SLOT_EVICT=1`: what [`slot_evict`]
/// did since the last line, when it did anything. Its counts were kept but
/// written nowhere, so a log could not tell whether eviction was at work
/// while textures came and went (#955).
#[cfg(windows)]
pub(crate) fn slot_evict_line() {
    use std::sync::atomic::Ordering::Relaxed;
    if slot_evict_settings().is_none() {
        return;
    }
    // The independent lifetime report also reads these counters.
    static LAST: std::sync::Mutex<[u64; 8]> = std::sync::Mutex::new([0; 8]);
    let counts = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        eviction_delta(&mut last, SLOT_EVICT.each_ref().map(|c| c.load(Relaxed)))
    };
    let state = SLOT_STATE.each_ref().map(|c| c.load(Relaxed));
    if let Some(text) = slot_evict_text(counts, state) {
        tracing::info!("{text}");
    }
}

#[cfg(windows)]
pub(crate) fn eviction_delta(last: &mut [u64; 8], totals: [u64; 8]) -> [u64; 8] {
    let before = std::mem::replace(last, totals);
    std::array::from_fn(|i| totals[i].wrapping_sub(before[i]))
}

/// [`slot_evict_line`]'s text from [`SLOT_EVICT`]'s counts since the last
/// line and [`SLOT_STATE`]; `None` when nothing was let go, put back to
/// waiting, made again or given up.
#[cfg(windows)]
pub(crate) fn slot_evict_text(counts: [u64; 8], state: [u64; 4]) -> Option<String> {
    let [gone, bytes, waiting, back, soon, away, given_up, _] = counts;
    if gone + waiting + back + given_up == 0 {
        return None;
    }
    let [on, kept, blocked, idle] = state;
    // Tenths of a second, summed over the textures made again.
    let away = if back == 0 { 0.0 } else { away as f64 / 10.0 / back as f64 };
    Some(format!(
        "slot eviction since the last line (VICTORY_SLOT_EVICT=1): {gone} host copies of textures let go though slots showed them ({:.1} MB), {waiting} slots put back to waiting; {back} let go before and made again, {soon} of them within {} s (let go too soon), away {away:.1} s on average; {given_up} given up as a draw used the texture meanwhile. Evicting: {}; of the last {idle} idle-looking textures, {kept} kept as a draw's table showed them, {blocked} not to be taken (a slot shaders pick by index shows them)",
        bytes as f64 / 1e6,
        FAST_BACK_MS / 1000,
        if on != 0 { "yes" } else { "no" },
    ))
}

/// `VICTORY_SLOT_EVICT=1` (off by default): under pressure, idle host
/// copies of textures the title fills are let go although title slots a
/// draw reads through a table show them. Two lines: eviction starts above
/// `VICTORY_SLOT_EVICT_PERCENT` of the card's budget (85, 50 to 97) and
/// goes on, at most `VICTORY_SLOT_EVICT_MB` (256, 16 to 2048) a sweep,
/// until the card is under `VICTORY_SLOT_EVICT_LOW_PERCENT` (the high one
/// less 10, 40 to the high one less 1). The high one, the low one and the
/// cap in bytes.
#[cfg(windows)]
pub(crate) fn slot_evict_settings() -> Option<(u64, u64, u64)> {
    static S: std::sync::OnceLock<Option<(u64, u64, u64)>> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        let num = |k: &str| std::env::var(k).ok().and_then(|v| v.trim().parse::<u64>().ok());
        (std::env::var("VICTORY_SLOT_EVICT").is_ok_and(|v| v == "1")).then(|| {
            let high = num("VICTORY_SLOT_EVICT_PERCENT").unwrap_or(85).clamp(50, 97);
            let low = num("VICTORY_SLOT_EVICT_LOW_PERCENT").unwrap_or(high.saturating_sub(10)).clamp(40, high - 1);
            (high, low, num("VICTORY_SLOT_EVICT_MB").unwrap_or(256).clamp(16, 2048) << 20)
        })
    })
}

/// Whether [`slot_evict`] is on (`VICTORY_SLOT_EVICT=1`), for its log line.
#[cfg(windows)]
pub(crate) fn slot_evict_on() -> bool {
    slot_evict_settings().is_some()
}

/// What a [`slot_evict`] pass does, with the card's `used` bytes of
/// its budget: whether eviction is on from here (`evicting`: it was on after
/// the last pass) and how many bytes to let go now. It starts once the card
/// is over `high` bytes, then lets go of the excess over `low`,
/// at most `cap` a pass, until it reaches `low`, and stops: the card does
/// not sit on one line, freeing and making copies again every second.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn slot_plan(evicting: bool, used: u64, high: u64, low: u64, cap: u64) -> (bool, u64) {
    if !evicting && used <= high {
        return (false, 0);
    }
    match used.saturating_sub(low) {
        0 => (false, 0),
        need => (true, need.min(cap)),
    }
}

/// In the automatic budget's counted path, the queue's byte line can be
/// lower than the rounded, clamped percentage. It refuses at equality.
/// Keep the six-point gap below that line even when it falls below the
/// usual range, so the pass does not evict and refill at the same line.
#[cfg(any(windows, test))]
pub(crate) fn slot_plan_for_queue(
    evicting: bool,
    budget: u64,
    counted: u64,
    (high, low, cap): (u64, u64, u64),
    line: u64,
    align: bool,
) -> (bool, u64) {
    let percent = budget / 100;
    let (high, low) = if align && line > 0 {
        let high = (percent * high).min(line - 1);
        let low = (percent * low).min(high.saturating_sub(percent * 6));
        (high, low)
    } else {
        let line_pct = (line * 100 / budget.max(1)).clamp(50, 97);
        let high = high.min(line_pct);
        let low = low.min(high.saturating_sub(6).max(40));
        (percent * high, percent * low)
    };
    slot_plan(evicting, counted, high, low, cap)
}

/// The latest frame of `ring` (frame, milliseconds, oldest first) at or
/// before `at_ms`; `None` if the ring does not reach back that far.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn frame_at(ring: &std::collections::VecDeque<(u64, u64)>, at_ms: u64) -> Option<u64> {
    ring.iter().rev().find(|&&(_, ms)| ms <= at_ms).map(|&(frame, _)| frame)
}

/// The addresses of the oldest of `copies` (address, last use, bytes),
/// sorted, whose bytes first cover `need`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn oldest_covering(mut copies: Vec<(usize, u64, u64)>, need: u64) -> Vec<usize> {
    copies.sort_by_key(|&(_, used, _)| used);
    let mut sum = 0u64;
    let mut out: Vec<usize> = copies
        .into_iter()
        .take_while(|&(_, _, bytes)| {
            let more = sum < need;
            sum += bytes;
            more
        })
        .map(|(at, ..)| at)
        .collect();
    out.sort_unstable();
    out
}

/// With [`slot_evict_settings`], under pressure: lets go of idle host
/// copies of textures the title fills that only title slots hold, the ones
/// a draw reads through a table (`crate::descriptor::evictable_slots`).
/// The sweep ([`let_go_idle`]) takes only copies nothing but their title
/// texture holds, and a texture drawn through a table always has a slot
/// that shows it.
///
/// The slots go back to waiting first (null views: nothing reads the
/// resource through them any more; `crate::descriptor::evict_slots`), then
/// the copy is taken under its lock if still idle and held by no list,
/// and retired behind the running submissions; else the slots are made
/// again before the next submission. A list holds a copy by `Arc`
/// (`strong_count`): such a texture is never taken. A draw that reads the
/// texture through a table makes the copy again from title memory, and its
/// slot after the list ([`hosted`], `HostHeap::mirror_after`). A texture
/// any of whose slots a draw's table showed after "idle time ago" is kept:
/// a texture drawn through a table every frame never asks for its host
/// copy again, so its last use says nothing of that, and only its slots'
/// table stamps do. That frame is read from a ring of (frame, time) points
/// kept at most one a second, two minutes of them. A texture that came
/// back is not taken again for [`PROTECT_MS`].
///
/// shortcut: as the sweep's, a thread that took a view of the copy and has
/// not yet recorded its use is protected by the idle time alone.
/// Milliseconds to wait before running [`slot_evict`] again after a pass.
/// Empty passes (when bindless textures block eviction) back off for 15 s so
/// descriptor-heap scans do not stall every second for zero gain.
pub(crate) fn slot_evict_backoff_ms(evicted: u64, over_budget: bool) -> u64 {
    if evicted == 0 {
        15_000
    } else if over_budget {
        2_000
    } else {
        5_000
    }
}

#[cfg(windows)]
pub(crate) fn dead_rt_reclaimable(
    is_unmapped: bool,
    is_superseded: bool,
    idle_unmapped: bool,
    idle_superseded: bool,
) -> bool {
    (is_superseded && idle_superseded) || (is_unmapped && idle_unmapped)
}

/// Records `(frame, now_ms)` at most once per second and returns the frame
/// number `idle_ms` ago from the 120-second ring, shared by [`slot_evict`] and
/// [`reclaim_dead_render_targets`].
#[cfg(windows)]
pub(crate) fn record_frame_ring(frame: u64, now_ms: u64, idle_ms: u64) -> Option<u64> {
    static RING: std::sync::Mutex<std::collections::VecDeque<(u64, u64)>> =
        std::sync::Mutex::new(std::collections::VecDeque::new());
    let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
    // (At most a point a second: the sweep runs at every submission.)
    if ring.back().is_none_or(|&(_, ms)| now_ms >= ms + 1000) {
        ring.push_back((frame, now_ms));
    }
    while ring.len() > 120 {
        ring.pop_front();
    }
    frame_at(&ring, now_ms.saturating_sub(idle_ms))
}

/// Every 5 s, reclaims idle render-target / UAV host copies whose title memory
/// has been unmapped (30 s / 60 frames idle) or superseded by a newer target at
/// the same title address (10 s / 60 frames idle), including copies pinned only
/// by stale title descriptor slots. Called with `TEXTURES` released so
/// `TARGETS_AT` and `SHADER_HEAPS` never nest under `TEXTURES`.
#[cfg(windows)]
pub(crate) fn reclaim_dead_render_targets() {
    use std::sync::atomic::Ordering::Relaxed;
    static NEXT_DEAD_RT_SWEEP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now_ms = crate::host::now_ms();
    let next_rt = NEXT_DEAD_RT_SWEEP.load(Relaxed);
    if now_ms < next_rt
        || NEXT_DEAD_RT_SWEEP
            .compare_exchange(next_rt, now_ms.saturating_add(5_000), Relaxed, Relaxed)
            .is_err()
    {
        return;
    }
    reclaim_dead_render_targets_with(now_ms, SUPERSEDED_IDLE_MS, UNMAPPED_IDLE_MS, RT_IDLE_FRAMES);
}
