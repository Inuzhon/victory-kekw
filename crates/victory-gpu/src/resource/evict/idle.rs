use super::*;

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
