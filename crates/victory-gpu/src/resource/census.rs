use super::*;

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn host_pressure_reclaimed() -> [u64; 2] {
    [
        HOST_PRESSURE[0].load(std::sync::atomic::Ordering::Relaxed),
        HOST_PRESSURE[1].load(std::sync::atomic::Ordering::Relaxed),
    ]
}

/// Whether [`let_go_idle`] lets go of copies of streamed-out textures first,
/// whatever the card's use (`VICTORY_SWEEP_UNMAPPED=0`: not, as before: by age
/// alone and only past the line).
#[cfg(windows)]
pub(crate) fn sweep_unmapped_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SWEEP_UNMAPPED").is_none_or(|v| v != "0"))
}

/// Whether a host copy is one to look at for [`let_go_idle`]'s first part,
/// before its memory is asked about and its holders counted: of a placed
/// texture the title fills, asked for once (`used` not 0) and not for a
/// while (`idle`), and not written by the host (its contents are the host's
/// alone).
#[cfg(any(windows, test))]
pub(crate) fn streamed_out_candidate(placed: bool, fills: bool, used: u64, idle: bool, host_wrote: bool) -> bool {
    placed && fills && used != 0 && idle && !host_wrote
}

/// For the memory line: what holds the host copies of placed textures the
/// title fills whose title memory is not mapped now (their first page), from
/// every 4th such copy: pairs of count and bytes for all of them; held by a
/// list not reset yet (another `Arc` of the copy); held by another reference
/// to the host texture (a slot, a list's transition, a twin); never asked for
/// (`used` 0, which the sweep passes over); asked for within the last 5 s;
/// within 5 to 30 s; written by the host (the sweep keeps those); and the
/// rest, which nothing holds and the sweep may let go (idle 30 s and more).
/// A copy is counted in the first of these that applies after "all".
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn unmapped_holders() -> [u64; 16] {
    use std::sync::atomic::Ordering::Relaxed;
    const EVERY: u64 = 4;
    let mut c = [0u64; 16];
    let mut seen = 0u64;
    let all = textures();
    for &at in all.iter() {
        // SAFETY: as in `let_go_idle`.
        let r = unsafe { &*(at as *const Resource) };
        if !r.host.placed.load(Relaxed) {
            continue;
        }
        let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
        let Some((host, _)) = made.as_ref() else {
            continue;
        };
        if !host.filled {
            continue;
        }
        seen += 1;
        if !seen.is_multiple_of(EVERY) || crate::texture::committed(r.data().cast_const(), 1) {
            continue;
        }
        let bytes = host.bytes * EVERY;
        let mut add = |i: usize| {
            c[2 * i] += EVERY;
            c[2 * i + 1] += bytes;
        };
        add(0);
        let used = r.host.used.load(Relaxed);
        let which = if std::sync::Arc::strong_count(host) > 1 {
            1
        } else if crate::host::references(&host.texture) > 1 {
            2
        } else if used == 0 {
            3
        } else if !crate::host::long_ago(used, 5_000, 4) {
            4
        } else if !crate::host::long_ago(used, 30_000, 4) {
            5
        } else if crate::texture::host_wrote(at) {
            6
        } else {
            7
        };
        add(which);
    }
    c
}

/// For the memory line: the host copies the sweep never lets go
/// ([`let_go_idle`] takes only copies of textures the title fills that the
/// host never copied into), by what would say they are dead weight. A
/// count and the bytes (twins included) of: the copies the host renders to
/// or writes; of them, those whose title memory is not mapped now (its
/// first page); those nothing has used for 30 seconds and 60 frames and
/// that no list and no slot holds; those that are both; the copies of
/// textures the title fills that the host copied into; and, of the first,
/// the placed ones, those whose title memory the title made a newer target
/// at since ([`superseded`]), and those whose title memory is not mapped now,
/// placed or not. Render-target copies grew from 2,319 MB at the world's
/// first frame to 3,075 MB 150 s later in run 197 and never shrank, while
/// 26,517 copies of filled textures were let go to stay under the card's
/// line; on an 8 GB card they grew by 1.4 GB over a session (#791).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn targets_census(chunk: Option<usize>) -> [u64; 16] {
    use std::sync::atomic::Ordering::Relaxed;
    let mut c = [0u64; 16];
    // The newest target at each address, copied before the textures' lock is
    // taken, so that the two are never held together.
    let newest = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    walk_textures(chunk, |at, r| {
        let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
        let Some((host, twin)) = made.as_ref() else {
            return;
        };
        let copied_into = host.filled && crate::texture::host_wrote(at);
        if host.filled && !copied_into {
            return;
        }
        let bytes = host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
        let mut add = |i: usize| {
            c[i] += 1;
            c[i + 1] += bytes;
        };
        if copied_into {
            add(8);
            return;
        }
        add(0);
        let placed = r.host.placed.load(Relaxed);
        // Its first page: what is there of a texture starts there.
        let unmapped = placed && !crate::texture::committed(r.data().cast_const(), 1);
        let idle = crate::host::long_ago(r.host.used.load(Relaxed), 30_000, 60)
            && std::sync::Arc::strong_count(host) == 1
            && crate::host::references(&host.texture) == 1;
        if unmapped {
            add(2);
        }
        if idle {
            add(4);
        }
        if unmapped && idle {
            add(6);
        }
        if placed {
            add(10);
        }
        if superseded(&newest, at, r.data() as u64) {
            add(12);
        }
        if !crate::texture::committed(r.data().cast_const(), 1) {
            add(14);
        }
    });
    c
}

/// Whether the target `at`, whose title memory is at `address`, is no longer
/// the newest target there: the title made another at the same memory after
/// it ([`TARGETS_AT`], `newest`, holds the newest at each address). Its host
/// copy then holds what the title no longer draws to there.
#[cfg(windows)]
pub(crate) fn superseded(newest: &std::collections::BTreeMap<u64, usize>, at: usize, address: u64) -> bool {
    newest.get(&address).is_some_and(|&n| n != at)
}

/// For the memory line: title textures with a host copy the host renders
/// to or writes and those copies' bytes (twins included); title textures
/// without a host copy and the bytes of title memory they are; host copies
/// of textures the title fills and their bytes; of all title textures,
/// the placed ones with a host copy; the bytes of the twins alone (the
/// layer's own: the console has no second texture for a depth texture
/// shaders write); and, of the host copies of placed textures the title
/// fills, the bytes of those whose title memory is not mapped any more and
/// of those a descriptor slot still shows (the card holds a texture the
/// title has given up for as long as a slot shows it). The last two are
/// estimates from every 16th such texture: asking Windows about the memory
/// of all 16,000 takes too long.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn census(chunk: Option<usize>) -> [u64; 10] {
    const EVERY: u64 = 16;
    let mut count = [0u64; 10];
    let mut placed_filled = 0u64;
    walk_textures(chunk, |_, r| {
        let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
        match made.as_ref() {
            Some((host, twin)) => {
                let kind = if host.filled { 4 } else { 0 };
                count[kind] += 1;
                count[kind + 1] += host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
                count[7] += twin.as_ref().map_or(0, |t| t.colour.bytes);
                let placed = r.host.placed.load(std::sync::atomic::Ordering::Relaxed);
                if placed {
                    count[6] += 1;
                }
                if placed && host.filled {
                    placed_filled += 1;
                    // Its first page: a texture's smallest mips lie there,
                    // and are mapped first and unmapped last.
                    if placed_filled.is_multiple_of(EVERY) && !crate::texture::committed(r.data().cast_const(), 1) {
                        count[8] += host.bytes * EVERY;
                        if crate::host::references(&host.texture) > 1 {
                            count[9] += host.bytes * EVERY;
                        }
                    }
                }
            }
            None => {
                count[2] += 1;
                count[3] += footprint(&r.desc).map_or(0, |f| f.size);
            }
        }
    });
    count
}

/// Calls `each` with every title texture alive and its resource, holding the
/// textures' lock for at most `chunk` of them at a time (`None`: for the
/// whole walk, as the memory line did on the presenting thread before). The
/// whole walk of 450-560k textures held the lock 22-146 ms (two play runs on
/// an 8 GB card) while every texture made or freed waited for it. In
/// chunks the counts are of textures alive at slightly different times,
/// which is good enough for a memory line.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn walk_textures(chunk: Option<usize>, mut each: impl FnMut(usize, &Resource)) {
    use std::ops::Bound::{Excluded, Unbounded};
    let Some(chunk) = chunk.map(|c| c.max(1)) else {
        let all = textures();
        for &at in all.iter() {
            // SAFETY: as in `let_go_idle`: the lock is held while `each`
            // runs, and a texture leaves the table before it is freed.
            each(at, unsafe { &*(at as *const Resource) });
        }
        return;
    };
    let mut after: Option<usize> = None;
    loop {
        let all = textures();
        let range = match after {
            None => all.range::<usize, _>(..),
            Some(a) => all.range((Excluded(a), Unbounded)),
        };
        let mut n = 0;
        for &at in range.take(chunk) {
            // SAFETY: as above.
            each(at, unsafe { &*(at as *const Resource) });
            after = Some(at);
            n += 1;
        }
        drop(all);
        if n < chunk {
            break;
        }
        std::thread::yield_now();
    }
}

/// What the layer's own host copies hold in the card's memory, by kind, for
/// the memory line with `VICTORY_CARD_BREAKDOWN=1` (a diagnostics aid).
#[cfg(windows)]
pub(crate) fn breakdown() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    format!(
        "host textures {} ({} MB), aliased targets {} MB, free texture blocks {} MB",
        HOST_TEXTURES[0].load(Relaxed),
        HOST_TEXTURES[1].load(Relaxed) >> 20,
        crate::alias_rt::allocated_bytes() >> 20,
        crate::pool::texture_room() >> 20
    )
}
