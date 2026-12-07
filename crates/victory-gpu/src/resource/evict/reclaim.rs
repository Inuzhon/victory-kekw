use super::*;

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
