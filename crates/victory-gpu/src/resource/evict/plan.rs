use super::*;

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
