use super::*;

#[cfg(windows)]
pub(crate) fn ask_flush(kind: u8) {
    FLUSH_ASKED.fetch_max(kind, std::sync::atomic::Ordering::Relaxed);
}

/// What a copy must have been idle for to go at a flush of `kind`: one only
/// its texture holds, and one that slots show (by their tables' stamps;
/// longer, as for those a copy in use does not say so itself). Never nothing:
/// a slot the card is reading at this moment must not be written.
#[cfg(windows)]
pub(crate) fn flush_idle_ms(kind: u8) -> (u64, u64) {
    if kind == FLUSH_HARD {
        (1_000, 3_000)
    } else {
        (3_000, 10_000)
    }
}

/// Gives the process's working set back to the system: what is touched again
/// comes back from memory (or the page file) by a fault each.
#[cfg(windows)]
pub(crate) fn empty_working_set() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn K32EmptyWorkingSet(process: windows_sys::Win32::Foundation::HANDLE) -> i32;
    }
    // SAFETY: this process's pseudo handle.
    unsafe { K32EmptyWorkingSet(windows_sys::Win32::System::Threading::GetCurrentProcess()) != 0 }
}

/// `VICTORY_TEXTURE_SOFT_MB`: past this many bytes of host copies of
/// textures the title fills, the sweep lets go of those idle
/// [`SOFT_IDLE_MS`] and more down to it ([`soft_keep`]). Unset: none.
/// Unlike `VICTORY_TEXTURE_BUDGET_MB` it never refuses a new copy: at 5,000
/// that limit turned the cafe black (run f-l12: 4,731 passes made none for
/// lack of room) while copies idle for seconds stayed.
pub(crate) fn soft_budget() -> Option<u64> {
    static SOFT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *SOFT.get_or_init(|| {
        let mb = std::env::var("VICTORY_TEXTURE_SOFT_MB").ok()?.trim().parse::<u64>().ok()?;
        (mb > 0).then_some(mb << 20)
    })
}

/// The sweep's idle time and bytes at most (`kept`) with `filled` bytes of
/// copies against a soft budget of `soft`: under it as they are; over it,
/// the copies idle [`SOFT_IDLE_MS`] go down to it at least, and what the
/// card's own rule lets go as well.
pub(crate) fn soft_keep(filled: u64, soft: u64, kept: (u64, u64)) -> (u64, u64) {
    let (idle_ms, most) = kept;
    if filled <= soft {
        return kept;
    }
    let over = filled - soft;
    if idle_ms > SOFT_IDLE_MS { (SOFT_IDLE_MS, over) } else { (idle_ms, most.max(over)) }
}

/// Lets go of the host copies of textures the title fills that nothing
/// names any more: placed textures were never released (one host texture
/// per address and description ever viewed: 18,639 of them, 2.5 GB, after
/// nine minutes of run 24), nor those of texture objects before the title
/// released them. A host copy goes when
/// - the title fills the texture ([`fills`]) and the host never copied
///   into it: its contents are in title memory;
/// - only the resource holds it: no list not yet reset names it (a list
///   holds the copies of the textures it uses, `HostList::transition`);
/// - only the host copy holds the host texture: no descriptor slot views
///   it (a slot keeps what it views, `HostHeap::kept`), so no shader can
///   read it through a slot made earlier, by a table or by an index;
/// - nothing asked for it for `IDLE_MS` and `IDLE_FRAMES` frames.
///
/// The next use makes the host copy anew and uploads the title's memory
/// again (its staging state goes with it). The title resource stays: its
/// address is what views and lists name.
/// shortcut: [`host_resource`] hands out the host texture without holding
/// it; a thread that asked for it and has not yet recorded its use (which
/// makes the list or the slot hold it) is protected by that idle time alone.
/// Every caller uses it at once, within the title's call.
/// Called before a submission starts, by the thread that submits.
/// `VICTORY_TEXTURE_SWEEP=0` lets nothing go.
#[cfg(windows)]
pub(crate) fn let_go_idle() {
    use std::sync::atomic::Ordering::Relaxed;
    const IDLE_FRAMES: u64 = 4;
    let flush = FLUSH_ASKED.swap(0, Relaxed);
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_SWEEP").is_none_or(|v| v != "0")) {
        return;
    }
    // Copies replaced by ones with more levels, as any let go.
    {
        let mut replaced = REPLACED.lock().unwrap_or_else(|e| e.into_inner());
        let (gone, keep): (Vec<_>, Vec<_>) =
            replaced.drain(..).partition(|(at, _)| crate::host::long_ago(*at, 1000, IDLE_FRAMES));
        *replaced = keep;
        drop(replaced);
        for (_, made) in gone {
            crate::host::retire(made);
        }
    }
    let memory = crate::host::host().and_then(|h| h.video_memory());
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let keep = *KEEP
        .get_or_init(|| !matches!(std::env::var("VICTORY_TEXTURE_KEEP").as_deref(), Ok("0") | Ok("1")));
    // The card's rule keeps idle copies for ten minutes while the card has
    // room. When the PC's own commit is the limit, only copies for title
    // memory that is no longer mapped are taken, after 5 s (1 s under
    // 8 GiB): a mapped, hot texture keeps the full cache. If the card itself
    // is already pressured, keep VRAM eviction active instead of letting host
    // pressure short-circuit it.
    // (A flush also takes copies whose title memory is still mapped.)
    let host_idle = if flush != 0 { None } else { crate::residency::host_texture_idle_ms() };
    let card_rule = match memory {
        // A flush takes every copy idle that long, whatever the line says.
        _ if flush != 0 => (flush_idle_ms(flush).0, u64::MAX),
        Some([budget, used, ..]) if keep => {
            let used = used.saturating_sub(crate::pool::texture_room())
                + crate::shadow::card_room_kept()
                + targets_room_kept(memory);
            let line = room_line(budget).saturating_sub(face_headroom_bytes());
            crate::host::vram_keep_below(budget, used, line)
        }
        _ => (crate::host::vram_idle_ms(memory), u64::MAX),
    };
    let (idle_ms, most, unmapped_only) = idle_sweep_policy(host_idle, card_rule);
    // Past the soft budget the copies idle for a while go down to it, as on
    // a full card; nothing is refused for it ([`room`] stands).
    let (idle_ms, most) = match soft_budget().or_else(|| dynamic_texture_cap(memory)) {
        Some(soft) => {
            let filled = HOST_TEXTURES[1].load(Relaxed);
            let kept = soft_keep(filled, soft, (idle_ms, most));
            if kept != (idle_ms, most) {
                SOFT_SWEEPS.fetch_add(1, Relaxed);
            }
            kept
        }
        None => (idle_ms, most),
    };
    // For the trail (`crate::host::trail`): how many went, their bytes,
    // and the first one.
    let (mut went, mut bytes, mut first) = (0u64, 0u64, None);
    let all = textures();
    // First, whatever the card's use: copies of placed textures the title
    // streamed out (their first page unmapped) that nothing holds and nothing
    // asked for in `STREAMED_OUT_IDLE_MS`. The title cannot read them, and by
    // age alone they stayed (census run f-h1: 2.0 GB of them on average,
    // 4.4 GB at most, three quarters held by nothing and idle 30 s and more,
    // while the sweep let go older copies still mapped and 9,224 of those were
    // made and uploaded again). A part of the table at each look.
    if sweep_unmapped_on() {
        const PART: usize = 8192;
        static FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let (mut looked, mut next) = (0, 0);
        for &at in all.range(FROM.load(Relaxed)..).take(PART) {
            looked += 1;
            next = at + 1;
            // SAFETY: as below.
            let r = unsafe { &*(at as *const Resource) };
            let used = r.host.used.load(Relaxed);
            if !streamed_out_candidate(
                r.host.placed.load(Relaxed),
                fills(&r.desc),
                used,
                used != 0 && crate::host::long_ago(used, STREAMED_OUT_IDLE_MS, IDLE_FRAMES),
                crate::texture::host_wrote(at),
            ) || crate::texture::committed(r.data().cast_const(), 1)
            {
                continue;
            }
            let gone = {
                let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
                let free = made.as_ref().is_some_and(|(host, _)| {
                    crate::host::long_ago(r.host.used.load(Relaxed), STREAMED_OUT_IDLE_MS, IDLE_FRAMES)
                        && std::sync::Arc::strong_count(host) == 1
                        && crate::host::references(&host.texture) == 1
                });
                if free {
                    let Some(copy) = r.take_unmapped_host(&mut made) else { continue };
                    crate::texture::unstage(at as This);
                    r.host.wanted.store(u32::MAX, Relaxed);
                    r.host.used.store(0, Relaxed);
                    Some(copy)
                } else {
                    None
                }
            };
            if let Some((host, _)) = gone {
                r.host.gone.store(true, Relaxed);
                KINDS[2].fetch_add(1, Relaxed);
                KINDS[3].fetch_add(host.bytes, Relaxed);
                STREAMED_OUT[0].fetch_add(1, Relaxed);
                STREAMED_OUT[1].fetch_add(host.bytes, Relaxed);
                went += 1;
                bytes += host.bytes;
                if first.is_none() {
                    first = Some(at);
                }
                crate::host::retire(host);
            }
        }
        FROM.store(if looked == PART { next } else { 0 }, Relaxed);
    }
    let began = std::time::Instant::now();
    const PART: usize = 8192;
    const MAX_SWEEP_US: u128 = 4_000;
    static FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static WHOLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let whole = *WHOLE.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_SWEEP").is_some_and(|v| v == "whole"));
    let full_scan = flush != 0 || whole;
    let from = if full_scan { 0 } else { FROM.load(Relaxed) };
    // With a limit, the longest idle first (bounded by `PART` unless forced/whole).
    let mut by_age: Vec<(u64, usize)> = Vec::new();
    if most != u64::MAX {
        if full_scan {
            for &at in all.iter() {
                // SAFETY: as below.
                let r = unsafe { &*(at as *const Resource) };
                let used = r.host.used.load(Relaxed);
                if used != 0 && fills(&r.desc) && crate::host::long_ago(used, idle_ms, IDLE_FRAMES) {
                    by_age.push((used & 0xffff_ffff, at));
                }
            }
        } else {
            let (mut scanned, mut last_at) = (0usize, 0usize);
            for &at in all.range(from..).take(PART) {
                scanned += 1;
                last_at = at;
                // SAFETY: as below.
                let r = unsafe { &*(at as *const Resource) };
                let used = r.host.used.load(Relaxed);
                if used != 0 && fills(&r.desc) && crate::host::long_ago(used, idle_ms, IDLE_FRAMES) {
                    by_age.push((used & 0xffff_ffff, at));
                }
            }
            FROM.store(if scanned == PART { last_at + 1 } else { 0 }, Relaxed);
        }
        by_age.sort_unstable();
    }
    // Without one, a bounded slice of textures at each look (`VICTORY_TEXTURE_SWEEP=whole`: all).
    let part = if most != u64::MAX {
        0
    } else if full_scan {
        usize::MAX
    } else {
        PART
    };
    let mut looked = 0usize;
    for at in all.range(from..).take(part).copied().chain(by_age.iter().map(|&(_, at)| at)) {
        if bytes >= most {
            break;
        }
        looked += 1;
        if !full_scan && most == u64::MAX {
            FROM.store(if looked == PART { at + 1 } else { 0 }, Relaxed);
        }
        if !full_scan && (looked & 255) == 0 && began.elapsed().as_micros() >= MAX_SWEEP_US {
            if most == u64::MAX {
                FROM.store(at + 1, Relaxed);
            }
            break;
        }
        // SAFETY: a texture leaves the table before it is freed, under the
        // lock held here (`Drop for Resource`).
        let r = unsafe { &*(at as *const Resource) };
        // (Without its lock first: most were used lately or have none.)
        let used = r.host.used.load(Relaxed);
        if used == 0 || !fills(&r.desc) || !crate::host::long_ago(used, idle_ms, IDLE_FRAMES) || crate::texture::host_wrote(at) {
            continue;
        }
        if unmapped_only {
            // All of the placed texture's range, not just its first page:
            // a smaller-but-mapped part would be lost with the copy. With
            // neither end committed this is two queries and no walk
            // (`texture::mapped_bytes`); a mapped first page answers at
            // once. Portions mapped between the ends make it skip.
            let unmapped = r.host.placed.load(Relaxed)
                && footprint(&r.desc).is_some_and(|f| {
                    f.size > 0 && crate::texture::mapped_bytes(r.data().cast_const(), f.size as usize) == 0
                });
            if !unmapped {
                // Mapped, hot: the card's rule still decides when it may go.
                continue;
            }
        }
        let gone = {
            let mut made = if unmapped_only {
                let Ok(made) = r.host.made.try_lock() else { continue };
                made
            } else {
                r.host.made.lock().unwrap_or_else(|e| e.into_inner())
            };
            let idle = made.as_ref().is_some_and(|(host, _)| {
                crate::host::long_ago(r.host.used.load(Relaxed), idle_ms, IDLE_FRAMES)
                    && std::sync::Arc::strong_count(host) == 1
                    && crate::host::references(&host.texture) == 1
            });
            if idle {
                let pressure_gone = if unmapped_only {
                    let Backing::Address(address) = r.backing else { continue };
                    if !r.host.placed.load(Relaxed) || crate::texture::host_wrote(at) {
                        continue;
                    }
                    let Some(size) = texture_layout(&r.desc)
                        .and_then(|layout| layout_footprint(&r.desc, &layout))
                        .and_then(|footprint| usize::try_from(footprint.size).ok())
                    else {
                        continue;
                    };
                    let Some(reading) = crate::watch::title_memory_reading_now() else { continue };
                    if !crate::texture::wholly_unmapped(address as usize, size, &reading) {
                        continue;
                    }
                    // Detach before the remap guard goes away. The guard is
                    // released before taking the staging lock.
                    made.take()
                } else {
                    None
                };
                // Under the lock: the next use must not find the staging
                // state of the texture let go (it says "uploaded").
                crate::texture::unstage(at as This);
                r.host.wanted.store(u32::MAX, Relaxed);
                // Not used since: the looks pass it by (`used == 0`) until
                // a use makes its copy again. Kept, it stayed idle and every
                // look over the line sorted and locked it, finding nothing
                // to let go: a look cost 3 ms after a minute and 14 ms after
                // 30 (issue #12). The next use stamps it under this lock.
                r.host.used.store(0, Relaxed);
                pressure_gone.or_else(|| made.take())
            } else {
                None
            }
        };
        if let Some((host, _)) = gone {
            r.host.gone.store(true, Relaxed);
            KINDS[2].fetch_add(1, Relaxed);
            KINDS[3].fetch_add(host.bytes, Relaxed);
            went += 1;
            bytes += host.bytes;
            if first.is_none() {
                first = Some(at);
            }
            if unmapped_only {
                HOST_PRESSURE[0].fetch_add(1, Relaxed);
                HOST_PRESSURE[1].fetch_add(host.bytes, Relaxed);
            }
            crate::host::retire(host);
        }
    }
    // The table of textures is let go first: `reclaim_dead_render_targets`
    // takes `TARGETS_AT` before `textures()` and queries descriptor heaps
    // outside `textures()`, and `slot_evict` takes `textures()` itself (a lock
    // taken twice by one thread waits for ever).
    drop(all);
    reclaim_dead_render_targets();
    if most != u64::MAX {
        SWEEP_LIMITED[0].fetch_add(1, Relaxed);
        SWEEP_LIMITED[1].fetch_add(most, Relaxed);
        SWEEP_LIMITED[2].fetch_add(bytes, Relaxed);
        SWEEP_LIMITED[3].fetch_add(by_age.len() as u64, Relaxed);
    }
    SWEPT_US[0].fetch_add(1, Relaxed);
    SWEPT_US[1].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    SWEPT_US[2].fetch_max(began.elapsed().as_micros() as u64, Relaxed);
    // Memory stack by skornuta (skornuta/victory-memory-stack 57fb136,
    // GPL-3.0): `VICTORY_SLOT_EVICT=1`; without it, nothing.
    let slot_idle_ms = if flush != 0 { flush_idle_ms(flush).1 } else { card_rule.0 };
    let (slot_went, slot_bytes) = slot_evict(memory, slot_idle_ms, IDLE_FRAMES, flush);
    if flush == FLUSH_HARD {
        let (staged, staged_bytes) = crate::texture::let_go_staging(flush_idle_ms(flush).0);
        crate::host::drop_spare_chunks();
        let emptied = empty_working_set();
        tracing::info!(
            "hard flush (F7): also {staged} texture staging buffers ({} MB) let go and spare scratch chunks trimmed; \
             working set given back: {emptied}",
            staged_bytes >> 20
        );
    }
    if flush != 0 {
        let [budget, used] = memory.map_or([0, 0], |[budget, used, ..]| [budget, used]);
        tracing::info!(
            "texture flush ({}): {} host copies let go, {} MB: {went} held by their texture alone ({} MB), {slot_went} shown by \
             slots ({} MB); the card used {} MB of a budget of {} MB before it",
            if flush == FLUSH_HARD { "F7" } else { "F8" },
            went + slot_went,
            (bytes + slot_bytes) >> 20,
            bytes >> 20,
            slot_bytes >> 20,
            used >> 20,
            budget >> 20
        );
    }
    if went > 0 {
        crate::host::trail(|| {
            format!(
                "sweep: {went} host copies of textures the title fills let go ({} KiB), each held by its title texture alone (no list, no slot); the first: title texture {:#x}",
                bytes >> 10,
                first.unwrap_or(0)
            )
        });
    }
}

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

#[cfg(windows)]
pub(crate) fn reclaim_dead_render_targets_with(
    now_ms: u64,
    superseded_idle_ms: u64,
    unmapped_idle_ms: u64,
    idle_frames: u64,
) -> (u64, u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    // Copy `TARGETS_AT` before taking `textures()` so the two locks are never
    // held together (matching `targets_census`).
    let newest = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut unmapped_rts = 0u64;
    let mut superseded_rts = 0u64;
    let mut slot_rts = 0u64;
    let mut dead_bytes = 0u64;
    let mut slot_candidates: Vec<(usize, usize, u64, bool)> = Vec::new();
    {
        let all = textures();
        for &at in all.iter() {
            // SAFETY: table lock `all` is held.
            let r = unsafe { &*(at as *const Resource) };
            let used = r.host.used.load(Relaxed);
            if used == 0 || fills(&r.desc) {
                continue;
            }
            let data = r.data() as u64;
            if data == 0 {
                continue;
            }
            let idle_superseded = crate::host::long_ago(used, superseded_idle_ms, idle_frames);
            if !idle_superseded {
                continue;
            }
            let is_superseded = superseded(&newest, at, data);
            let idle_unmapped = crate::host::long_ago(used, unmapped_idle_ms, idle_frames);
            let is_unmapped = idle_unmapped && !crate::texture::committed(r.data().cast_const(), 1);
            if !dead_rt_reclaimable(is_unmapped, is_superseded, idle_unmapped, idle_superseded) {
                continue;
            }
            let min_idle_ms = if is_superseded { superseded_idle_ms } else { unmapped_idle_ms };
            let (gone, slot_raw) = {
                let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
                let mut pinned_raw = None;
                let idle = made.as_ref().is_some_and(|(host, twin)| {
                    let basic = crate::host::long_ago(r.host.used.load(Relaxed), min_idle_ms, idle_frames)
                        && std::sync::Arc::strong_count(host) == 1
                        && twin.as_ref().is_none_or(|t| {
                            std::sync::Arc::strong_count(&t.colour) == 1
                                && crate::host::references(&t.colour.texture) == 1
                        });
                    if !basic {
                        return false;
                    }
                    if crate::host::references(&host.texture) == 1 {
                        true
                    } else {
                        pinned_raw = Some(windows::core::Interface::as_raw(&host.texture) as usize);
                        false
                    }
                });
                if idle {
                    // Not superseded: only once the whole backing is unmapped,
                    // not its first page alone.
                    let copy = if is_superseded { made.take() } else { r.take_unmapped_host(&mut made) };
                    if copy.is_some() {
                        r.host.used.store(0, Relaxed);
                        r.host.twin_tried.store(false, Relaxed);
                    }
                    (copy, None)
                } else {
                    (None, pinned_raw)
                }
            };
            if let Some((host, twin)) = gone {
                if is_superseded {
                    superseded_rts += 1;
                } else {
                    unmapped_rts += 1;
                }
                dead_bytes += host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
                crate::host::retire(host);
                if let Some(twin) = twin {
                    crate::host::retire(twin);
                }
            } else if let Some(raw) = slot_raw {
                slot_candidates.push((at, raw, min_idle_ms, is_superseded));
            }
        }
    }
    // `TEXTURES` is dropped before querying descriptor heaps or evicting slots.
    if !slot_candidates.is_empty() {
        let frame = crate::frame::current();
        if let Some(cutoff) = record_frame_ring(frame, now_ms, superseded_idle_ms) {
            let mut raws = std::collections::HashMap::with_capacity(slot_candidates.len());
            for &(at, raw, ..) in &slot_candidates {
                raws.insert(raw, at);
            }
            let slots = crate::descriptor::evictable_dead_rt_slots(&raws, frame, cutoff);
            for (at, raw, min_idle_ms, is_superseded) in slot_candidates {
                let Some(evict) = slots.get(&at) else {
                    continue;
                };
                let (reset, busy) = crate::descriptor::evict_dead_rt_slots(at, raw, evict);
                if busy {
                    if reset > 0 {
                        crate::descriptor::texture_made(at);
                    }
                    continue;
                }
                let (gone, alive) = {
                    let all = textures();
                    if !all.contains(&at) {
                        (None, false)
                    } else {
                        // SAFETY: `all` is held and contains `at`.
                        let r = unsafe { &*(at as *const Resource) };
                        let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
                        let idle = made.as_ref().is_some_and(|(host, twin)| {
                            windows::core::Interface::as_raw(&host.texture) as usize == raw
                                && crate::host::long_ago(r.host.used.load(Relaxed), min_idle_ms, idle_frames)
                                && std::sync::Arc::strong_count(host) == 1
                                && crate::host::references(&host.texture) == 1
                                && twin.as_ref().is_none_or(|t| {
                                    std::sync::Arc::strong_count(&t.colour) == 1
                                        && crate::host::references(&t.colour.texture) == 1
                                })
                        });
                        if idle {
                            r.host.used.store(0, Relaxed);
                            r.host.twin_tried.store(false, Relaxed);
                            (made.take(), true)
                        } else {
                            (None, true)
                        }
                    }
                };
                match gone {
                    Some((host, twin)) => {
                        if is_superseded {
                            superseded_rts += 1;
                        } else {
                            unmapped_rts += 1;
                        }
                        slot_rts += 1;
                        dead_bytes += host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
                        crate::host::retire(host);
                        if let Some(twin) = twin {
                            crate::host::retire(twin);
                        }
                    }
                    None if alive && reset > 0 => {
                        crate::descriptor::texture_made(at);
                    }
                    None => {}
                }
            }
        }
    }
    if unmapped_rts + superseded_rts > 0 {
        tracing::info!(
            unmapped_rts,
            superseded_rts,
            slot_rts,
            freed_mb = dead_bytes >> 20,
            "reclaimed dead idle render targets"
        );
    }
    (unmapped_rts, superseded_rts, slot_rts, dead_bytes)
}

#[cfg(windows)]
pub(crate) fn slot_evict(video: Option<[u64; 4]>, idle_ms: u64, frames: u64, flush: u8) -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let forced = flush != 0;
    static NEXT_SLOT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now_ms = crate::host::now_ms();
    let frame = crate::frame::current();
    let over_budget = video.is_some_and(|[budget, used, ..]| used >= budget);
    let evict_idle_ms = if over_budget {
        3_000
    } else {
        idle_ms.clamp(4_000, 15_000)
    };
    let cutoff = record_frame_ring(frame, now_ms, evict_idle_ms);
    // (After the ring above, which a flush reads with the switch off too.)
    // A flush needs neither the switch nor the card's numbers.
    let settings = slot_evict_settings().zip(video);
    if settings.is_none() && !forced {
        return (0, 0);
    }
    static EVICTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let need = match settings {
        _ if forced => u64::MAX,
        Some(((high, low, cap), [budget, used, ..])) => {
            let room_eff = room_line(budget).saturating_sub(face_headroom_bytes());
            // Counted as the texture queue counts it, what is kept for card
            // copies of buffers and for render targets included: else the
            // queue says "no room, new textures wait" while eviction, short
            // of those ~740 MB, never starts, and the textures wait for good
            // (#3829: 5,365 MB against the queue's line of 5,272 MB, 4,621 MB
            // against eviction's 5,251 MB; on an 8 GB card the waiting
            // textures flicker black). `VICTORY_SLOT_EVICT_KEPT=0`: as
            // before, without them.
            let count_kept = crate::toggled!("VICTORY_SLOT_EVICT_KEPT");
            let counted = if count_kept {
                queue_use(video, used)
            } else {
                used.saturating_sub(crate::pool::texture_room())
            };
            let cap = if over_budget { cap.max(768 << 20) } else { cap };
            let align = count_kept
                && texture_budget_limit().is_none()
                && KINDS[1].load(Relaxed) + crate::tiles::given_total() >= texture_floor_bytes(Some(budget));
            let (on, need) =
                slot_plan_for_queue(EVICTING.load(Relaxed), budget, counted, (high, low, cap), room_eff, align);
            EVICTING.store(on, Relaxed);
            SLOT_STATE[0].store(u64::from(on), Relaxed);
            need
        }
        None => 0,
    };
    if need == 0 {
        return (0, 0);
    }
    // Not yet a frame `evict_idle_ms` back: nothing is known idle by its slots.
    let Some(cutoff) = cutoff else {
        return (0, 0);
    };
    if !forced && now_ms < NEXT_SLOT_MS.load(Relaxed) {
        return (0, 0);
    }
    let protect_ms = if over_budget { 10_000 } else { PROTECT_MS };
    let job = SlotJob { need, evict_idle_ms, frames, frame, cutoff, protect_ms, flush };
    // A flush (F7, F8) says at once what it let go, so it looks here.
    if !forced && slot_evict_aside() {
        slot_look_aside(job);
        return (0, 0);
    }
    let all = textures();
    let mut look = SlotLook::default();
    for &at in all.iter() {
        slot_look(at, &job, &mut look);
    }
    drop(all);
    let victims = slot_choose(look, &job);
    let (n, bytes) = slot_apply(victims, &job, false);
    // (#2549: a pass that let nothing go backs off longer.)
    if !forced {
        NEXT_SLOT_MS.store(now_ms.saturating_add(slot_evict_backoff_ms(n, over_budget)), Relaxed);
    }
    (n, bytes)
}

/// [`slot_evict`]'s look at title texture `at`; the caller holds the table.
#[cfg(windows)]
pub(crate) fn slot_look(at: usize, job: &SlotJob, look: &mut SlotLook) {
    use std::sync::atomic::Ordering::Relaxed;
    // SAFETY: as in `let_go_idle` (the caller holds the table).
    let r = unsafe { &*(at as *const Resource) };
    if !fills(&r.desc) || crate::texture::host_wrote(at) {
        return;
    }
    let back = r.host.slot_returned.load(Relaxed);
    if job.flush != FLUSH_HARD && back != 0 && !crate::host::long_ago(back, job.protect_ms, 0) {
        return;
    }
    let stamp = r.host.used.load(Relaxed);
    if stamp == 0 || !crate::host::long_ago(stamp, job.evict_idle_ms, job.frames) {
        return;
    }
    let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((host, _)) = made.as_ref()
        && std::sync::Arc::strong_count(host) == 1
    {
        look.copies.push((at, stamp & 0xffff_ffff, host.bytes));
        look.raws.insert(windows::core::Interface::as_raw(&host.texture) as usize, at);
    }
}

/// Of what [`slot_look`] found, the textures whose slots may all be let go
/// (`crate::descriptor::evictable_slots`), the oldest first, until their
/// bytes cover the job's need.
#[cfg(windows)]
pub(crate) fn slot_choose(look: SlotLook, job: &SlotJob) -> Vec<SlotVictim> {
    use std::sync::atomic::Ordering::Relaxed;
    let SlotLook { mut copies, raws } = look;
    if copies.is_empty() {
        return Vec::new();
    }
    let (mut slots, kept, blocked, cold) = crate::descriptor::evictable_slots(&raws, job.frame, job.cutoff);
    SLOT_STATE[3].store(raws.len() as u64, Relaxed);
    SLOT_STATE[2].store(blocked, Relaxed);
    SLOT_STATE[1].store(kept, Relaxed);
    {
        let cold: std::collections::HashSet<usize> = cold.into_iter().collect();
        let bytes: u64 = copies.iter().filter(|c| cold.contains(&c.0)).map(|c| c.2).sum();
        crate::sampled::COLD[0].store(blocked, Relaxed);
        crate::sampled::COLD[1].store(cold.len() as u64, Relaxed);
        crate::sampled::COLD[2].store(bytes, Relaxed);
    }
    copies.retain(|&(at, ..)| slots.contains_key(&at));
    let raw_of: std::collections::HashMap<usize, usize> = raws.iter().map(|(&raw, &at)| (at, raw)).collect();
    oldest_covering(copies, job.need)
        .into_iter()
        .filter_map(|at| Some(SlotVictim { at, raw: *raw_of.get(&at)?, slots: slots.remove(&at)? }))
        .collect()
}

/// Whether [`slot_evict`]'s look runs on a thread of its own
/// (`VICTORY_SLOT_EVICT_ASIDE`, on unless `0`). With the card over its line
/// every pass looked at every title texture under the table's lock and at
/// every slot of every heap (`crate::descriptor::evictable_slots`), on the
/// submitting thread: 28-79 ms a second on an 8 GB card (#1644), 57-104 ms
/// on an RTX 4080 16 GB at 4K output with about 58,000 title textures (a
/// fork's run R8, 2026-11-29, 200 sweeps of 20 ms or more). Aside, the table
/// is held [`SLOT_LOOK_PART`] entries at a time and the choice is carried
/// out at the next submission's sweep ([`slot_evict_ready`]), each texture
/// looked at again first ([`slot_still_victim`]); one whose state changed
/// in between is kept. The rules, the order and the caps are the same; only
/// where and when the look runs moves. A flush (F7, F8) still looks on the
/// submitting thread. `VICTORY_SLOT_EVICT_ASIDE=0`: every pass there, as
/// before.
#[cfg(windows)]
pub(crate) fn slot_evict_aside() -> bool {
    crate::toggled!("VICTORY_SLOT_EVICT_ASIDE")
}

/// Up to `most` entries of the table `all` from `from` on, and where the
/// next part begins (`None`: that was the last).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn table_part(all: &std::collections::BTreeSet<usize>, from: usize, most: usize) -> (Vec<usize>, Option<usize>) {
    let part: Vec<usize> = all.range(from..).take(most).copied().collect();
    let next = match part.last() {
        Some(&last) if part.len() == most => last.checked_add(1),
        _ => None,
    };
    (part, next)
}

/// Begins [`slot_evict`]'s look on a thread of its own, unless one runs.
#[cfg(windows)]
pub(crate) fn slot_look_aside(job: SlotJob) {
    use std::sync::atomic::Ordering::{AcqRel, Relaxed, Release};
    if SLOT_LOOKING.swap(true, AcqRel) {
        return;
    }
    let look = move || {
        // Cleared however the look ends, a panic included: else no look
        // would run again.
        struct Done;
        impl Drop for Done {
            fn drop(&mut self) {
                SLOT_LOOKING.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _done = Done;
        let began = std::time::Instant::now();
        let mut look = SlotLook::default();
        let mut from = 0usize;
        loop {
            let all = textures();
            let (part, next) = table_part(&all, from, SLOT_LOOK_PART);
            for &at in &part {
                slot_look(at, &job, &mut look);
            }
            drop(all);
            match next {
                Some(next) => from = next,
                None => break,
            }
        }
        // (The slots after the table: a thread making a slot takes the
        // table under the slot's lock.)
        let victims = slot_choose(look, &job);
        let us = began.elapsed().as_micros() as u64;
        SLOT_ASIDE[0].fetch_add(1, Relaxed);
        SLOT_ASIDE[1].fetch_add(us, Relaxed);
        SLOT_ASIDE[2].fetch_max(us, Relaxed);
        if !victims.is_empty() {
            *SLOT_READY.lock().unwrap_or_else(|e| e.into_inner()) = Some((job, victims));
            SLOT_HAS_READY.store(true, Release);
        }
        let n = SLOT_ASIDE[0].load(Relaxed);
        if n.is_power_of_two() || n.is_multiple_of(64) {
            let s = SLOT_ASIDE.each_ref().map(|c| c.load(Relaxed));
            tracing::info!(
                "slot eviction aside (VICTORY_SLOT_EVICT_ASIDE), since the start: {} looks off the submitting thread, {:.1} ms each, \
                 the longest {:.1}; {} textures let go at the next sweep, {} kept at their second look, the longest carrying out {:.2} ms",
                s[0],
                s[1] as f64 / 1e3 / s[0].max(1) as f64,
                s[2] as f64 / 1e3,
                s[3],
                s[4],
                s[5] as f64 / 1e3
            );
        }
    };
    if std::thread::Builder::new().name("victory-slot-look".into()).spawn(look).is_err() {
        SLOT_LOOKING.store(false, Release);
    }
}

/// At every submission's sweep: carries out the choice a look aside made,
/// if one is waiting ([`slot_evict_aside`]).
#[cfg(windows)]
pub(crate) fn slot_evict_ready() {
    use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
    if !SLOT_HAS_READY.load(Acquire) || !SLOT_HAS_READY.swap(false, AcqRel) {
        return;
    }
    let Some((job, victims)) = SLOT_READY.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    let began = std::time::Instant::now();
    slot_apply(victims, &job, true);
    SLOT_ASIDE[5].fetch_max(began.elapsed().as_micros() as u64, Relaxed);
}

/// Whether `victim`, chosen by a look aside a while ago, may still be let
/// go: still in the table, still unused for the job's idle time, the same
/// host copy held by its texture alone, and every one of its slots still
/// showing it and still safe to put back to waiting
/// (`crate::descriptor::slots_still_evictable`). A slot made of the copy
/// since was a use of it (`hosted` stamps `used`), so it fails the second.
#[cfg(windows)]
pub(crate) fn slot_still_victim(victim: &SlotVictim, job: &SlotJob) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let same = {
        let all = textures();
        all.contains(&victim.at) && {
            // SAFETY: in the table, which is held.
            let r = unsafe { &*(victim.at as *const Resource) };
            let stamp = r.host.used.load(Relaxed);
            stamp != 0
                && crate::host::long_ago(stamp, job.evict_idle_ms, job.frames)
                && r.host.made.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|(host, _)| {
                    std::sync::Arc::strong_count(host) == 1
                        && windows::core::Interface::as_raw(&host.texture) as usize == victim.raw
                })
        }
    };
    // (The slots after the table, as in the look.)
    same && crate::descriptor::slots_still_evictable(victim.raw, &victim.slots, crate::frame::current(), job.cutoff)
}

/// Lets go of the host copies of `victims` with their slots; how many and
/// their bytes. `again`: they were chosen a while ago, aside, and each is
/// looked at once more first ([`slot_still_victim`]), and kept unless it
/// passes.
#[cfg(windows)]
pub(crate) fn slot_apply(victims: Vec<SlotVictim>, job: &SlotJob, again: bool) -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let &SlotJob { evict_idle_ms, frames, .. } = job;
    let (mut n, mut bytes) = (0u64, 0u64);
    for victim in victims {
        if again && !slot_still_victim(&victim, job) {
            SLOT_ASIDE[4].fetch_add(1, Relaxed);
            continue;
        }
        let SlotVictim { at, raw, slots } = victim;
        // Keep the texture if a slot is busy or has changed, even if some
        // of its other slots were already reset.
        let (reset, changed) = crate::descriptor::evict_slots(at, raw, &slots);
        SLOT_EVICT[2].fetch_add(reset, Relaxed);
        if changed {
            SLOT_EVICT[6].fetch_add(1, Relaxed);
            continue;
        }
        let outcome = {
            let all = textures();
            if !all.contains(&at) {
                None
            } else {
                // SAFETY: `at` is still in `TEXTURES` under the held lock.
                let r = unsafe { &*(at as *const Resource) };
                let gone = {
                    let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
                    let idle = !changed && made.as_ref().is_some_and(|(host, _)| {
                        crate::host::long_ago(r.host.used.load(Relaxed), evict_idle_ms, frames)
                            && std::sync::Arc::strong_count(host) == 1
                            && windows::core::Interface::as_raw(&host.texture) as usize == raw
                    });
                    if idle {
                        // As the sweep lets a copy go (`let_go_idle`).
                        crate::texture::unstage(at as This);
                        r.host.wanted.store(u32::MAX, Relaxed);
                        r.host.used.store(0, Relaxed);
                        r.host.slot_evicted.store(crate::host::moment().max(1), Relaxed);
                        made.take()
                    } else {
                        None
                    }
                };
                if gone.is_some() {
                    r.host.gone.store(true, Relaxed);
                }
                Some(gone)
            }
        };
        match outcome {
            Some(Some((host, _))) => {
                KINDS[2].fetch_add(1, Relaxed);
                KINDS[3].fetch_add(host.bytes, Relaxed);
                SLOT_EVICT[0].fetch_add(1, Relaxed);
                SLOT_EVICT[1].fetch_add(host.bytes, Relaxed);
                n += 1;
                bytes += host.bytes;
                SLOT_ASIDE[3].fetch_add(u64::from(again), Relaxed);
                crate::host::retire(host);
            }
            Some(None) => {
                // Used meanwhile: its slots are made again before the next
                // submission.
                SLOT_EVICT[6].fetch_add(1, Relaxed);
                crate::descriptor::texture_made(at);
            }
            None => {}
        }
    }
    if n > 0 {
        crate::host::trail(|| format!("sweep: {n} host copies let go with their slots under pressure ({} KiB)", bytes >> 10));
    }
    (n, bytes)
}
