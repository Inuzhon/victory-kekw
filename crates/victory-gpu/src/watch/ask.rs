use super::*;

/// Whether a submission's askings ([`ask_ahead`], [`ask_rest`]) hold only
/// the pages they ask about ([`Askings`]). On by default;
/// `VICTORY_ASK_HOLD_ALL=1`: they hold all memory, as before.
///
/// Holding all memory, each waited for every other asking to end and made
/// every other wait for it: the descriptor heaps' thread, which holds a
/// heap's pages through its asking and through guarding them again, began
/// its round just before the submission's asking (the log of 2026-11-28:
/// 5.1-6.4 ms of its asking a frame, in some 16 rounds), and texture
/// refreshes on the helpers ask too. Neither asks about the submission's
/// pages more often than before: only about others, at the same time.
pub(crate) fn hold_pages() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ASK_HOLD_ALL").is_none_or(|v| v != "1"))
}

/// Whether `[a, b)` overlaps one of `ranges` (in order, none touching
/// another).
pub(crate) fn overlaps(ranges: &[(usize, usize)], a: usize, b: usize) -> bool {
    // The first that ends after `a`: it overlaps if it begins before `b`.
    let i = ranges.partition_point(|&(_, end)| end <= a);
    ranges.get(i).is_some_and(|&(start, _)| start < b)
}

/// `ranges` in order, those that overlap or touch made one, empty ones
/// left out.
pub(crate) fn merged(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.retain(|r| r.0 < r.1);
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// The bits of [`NEAR`] for the MiB of `[at, end)`, `f` called on each
/// (word, bit) until it says to stop; all of them past 8,192 MiB.
pub(crate) fn near_bits(at: usize, end: usize, mut f: impl FnMut(usize, u64) -> bool) {
    let (from, to) = (at >> 20, end.saturating_sub(1).max(at) >> 20);
    if to - from >= 8192 {
        for word in 0..NEAR.len() {
            if !f(word, u64::MAX) {
                return;
            }
        }
        return;
    }
    for mib in from..=to {
        let hash = (mib as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 51;
        if !f(hash as usize / 64, 1 << (hash % 64)) {
            return;
        }
    }
}

/// Whether a range the kernel refused is left unasked for a while
/// (`VICTORY_REFUSED_KEEP=0`: every asking goes to the kernel, as before).
pub(crate) fn keep_refusals() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_REFUSED_KEEP").is_none_or(|v| v != "0"))
}

/// What a refusal stands under: the 64 frames it was made in. Inside that
/// it stands until the title is given memory over it ([`refusals_given`]):
/// only memory allocated write-watched turns a refusal into an answer.
/// Freed memory, and views mapped or unmapped, stay refused.
///
/// In a 20 s stretch of a title's intro, 65 askings a frame were refused
/// (ranges across reservations, and views), the same ranges again every
/// frame though nothing about them changed, 2.6 ms of kernel calls a
/// frame. Each thread keeps its own, so asking takes no lock all threads
/// share. A refusal kept by mistake costs time, not correctness: the range
/// is guarded, as any range the kernel refuses, and the asking after
/// finds every page written since. Every 64 frames all are asked again, in
/// case memory changed with nobody telling.
pub(crate) fn refusals_stand() -> u64 {
    crate::frame::current() / 64
}

/// The title was given memory at `[at, at + len)`: refusals of ranges that
/// overlap it are asked again.
pub(crate) fn refusals_given(at: usize, len: usize) {
    use std::sync::atomic::Ordering::{Relaxed, Release};
    if len == 0 || !keep_refusals() {
        return;
    }
    let mut near = false;
    near_bits(at, at.saturating_add(len), |word, bit| {
        near = NEAR[word].load(Relaxed) & bit != 0;
        !near
    });
    if !near {
        return;
    }
    let mut g = GIVEN.lock().unwrap_or_else(|e| e.into_inner());
    g.1.push_back((at / PAGE, at.saturating_add(len).div_ceil(PAGE)));
    if g.1.len() > GIVEN_KEPT {
        g.1.pop_front();
    }
    g.0 += 1;
    GIVEN_TOLD.store(g.0, Release);
}

/// This thread's refusals as they stand now: all gone with a new
/// [`refusals_stand`], those the title was given memory over since gone.
pub(crate) fn refusals<T>(f: impl FnOnce(&mut std::collections::HashSet<(usize, usize)>) -> T) -> T {
    use std::sync::atomic::Ordering::Acquire;
    let stand = refusals_stand();
    REFUSED.with(|r| {
        let mut r = r.borrow_mut();
        let (at, seen, ranges) = &mut *r;
        if *at != stand {
            *at = stand;
            *seen = GIVEN_TOLD.load(Acquire);
            ranges.clear();
        } else if GIVEN_TOLD.load(Acquire) != *seen {
            let g = GIVEN.lock().unwrap_or_else(|e| e.into_inner());
            let new = (g.0 - *seen) as usize;
            if new > g.1.len() {
                ranges.clear();
            } else {
                for &(a, b) in g.1.iter().skip(g.1.len() - new) {
                    ranges.retain(|&(first, last)| b <= first || last <= a);
                }
            }
            *seen = g.0;
        }
        f(ranges)
    })
}

/// The pages of `[first, last)` the kernel says were written since it was
/// last asked, in order, each once, with their written parts; `None` if the range is not write-watched
/// memory of one reservation. The caller holds the range ([`Asking`]).
pub(crate) fn kernel_written(first: usize, last: usize) -> Option<Vec<(usize, u16)>> {
    use windows_sys::Win32::System::Memory::GetWriteWatch;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;
    if keep_refusals() && refusals(|r| r.contains(&(first, last))) {
        return None;
    }
    FOUND.with(|found| {
        let mut found = found.borrow_mut();
        let mut count = (last - first) * PAGE / KERNEL_PAGE;
        if found.len() < count {
            found.resize(count, 0);
        }
        let mut granularity = 0;
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        // SAFETY: the answer buffer holds `count` entries.
        let failed = unsafe {
            GetWriteWatch(
                WRITE_WATCH_FLAG_RESET,
                (first * PAGE) as *const _,
                (last - first) * PAGE,
                found.as_mut_ptr().cast(),
                &mut count,
                &mut granularity,
            )
        } != 0;
        #[cfg(feature = "diagnostics")]
        {
            tally(10, u64::from(failed));
            tally(11, started.elapsed().as_nanos() as u64);
        }
        if failed {
            if keep_refusals() {
                near_bits(first * PAGE, last * PAGE, |word, bit| {
                    NEAR[word].fetch_or(bit, std::sync::atomic::Ordering::Relaxed);
                    true
                });
                refusals(|r| r.insert((first, last)));
            }
            return None;
        }
        #[cfg(feature = "diagnostics")]
        {
            tally(12, count as u64);
            use crate::copystat::{C, add};
            add(C::Watches, 1);
            add(C::WatchUs, started.elapsed().as_micros() as u64);
            slow(started.elapsed().as_micros() as u64);
            tally(0, 1);
            tally(1, ((last - first) * (PAGE >> 10)) as u64);
        }
        let mut pages: Vec<(usize, u16)> = Vec::new();
        for &at in &found[..count] {
            let (page, part) = (at / PAGE, 1u16 << (at % PAGE / KERNEL_PAGE));
            match pages.last_mut() {
                Some((last, parts)) if *last == page => *parts |= part,
                _ => pages.push((page, part)),
            }
        }
        Some(pages)
    })
}

/// [`AHEAD_GAP`], or `VICTORY_AHEAD_GAP_KB` to try another: an asking also resets the pages the title wrote
/// between its ranges (at 512, "asking the write watch" 2.0 ms against 2.3 on a 9950X3D, the frame rate the same).
pub(crate) fn ahead_gap() -> usize {
    static GAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *GAP.get_or_init(|| {
        let asked = std::env::var("VICTORY_AHEAD_GAP_KB").ok().and_then(|v| v.trim().parse::<usize>().ok());
        let gap = asked.map_or(AHEAD_GAP, gap_pages);
        if asked.is_some() {
            tracing::info!(kb = gap * (PAGE >> 10), "ranges asked ahead are joined over this gap (VICTORY_AHEAD_GAP_KB)");
        }
        gap
    })
}

/// A gap of `kb` KiB in pages.
pub(crate) fn gap_pages(kb: usize) -> usize {
    kb.saturating_mul(1 << 10) / PAGE
}

/// The runs [`ask_ahead`] asks about: of sorted `pieces` (first page, last), those no further than
/// `gap` pages apart, [`AHEAD_MAX`] at most together; each run its pieces `[i, k)` and its pages.
pub(crate) fn ahead_runs(pieces: &[(usize, usize)], gap: usize) -> Vec<(usize, usize, usize, usize)> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < pieces.len() {
        let first = pieces[i].0;
        let mut last = pieces[i].1;
        let mut k = i + 1;
        while k < pieces.len() && pieces[k].0 <= last + gap && last.max(pieces[k].1) - first <= AHEAD_MAX {
            last = last.max(pieces[k].1);
            k += 1;
        }
        runs.push((i, k, first, last));
        i = k;
    }
    runs
}

/// Asks the kernel about many ranges `(start, end)` at once, before the
/// [`writes`] of each: ranges close together are one asking, and `writes`
/// then answers from the journal until [`ask_ahead_done`]. The world's
/// submissions refresh thousands of host copies (6,664 askings a frame,
/// 456 ms, in run 14). Ranges that are not write-watched, or lie alone, are
/// left to `writes`.
pub(crate) fn ask_ahead(ranges: &[(usize, usize)]) {
    // The submission's one asking stands ([`ask_once`]): skip work before
    // checking bits, allocating, or touching the journal lock.
    if is_kept() {
        return;
    }
    crate::heap_hooks::tell_watch();
    let owned_ranges = owned_snapshot();
    let mut pieces: Vec<(usize, usize)> = ranges
        .iter()
        // Not view memory known by its bits: the kernel would refuse the
        // asking (and, asked together with others, theirs).
        .filter(|r| r.0 < r.1 && !published_after_tell(r.0, r.1))
        .map(|&(start, end)| (start / PAGE, end.div_ceil(PAGE)))
        // Nor memory whose owner tells its writes, or known view/placeholder
        // memory that `GetWriteWatch` would always refuse.
        .filter(|&(first, last)| !owned_in(&owned_ranges, first, last) && !not_write_watched(first, last))
        .collect();
    if pieces.len() < 2 {
        return;
    }
    pieces.sort_unstable();
    // The runs asked about: pieces close together, with the pages between
    // them, which the kernel's asking walks and resets too.
    let runs = ahead_runs(&pieces, ahead_gap());
    // Those pages held ([`hold_pages`]) until the answers are in the journal.
    let _held = Askings::hold_or_all(merged(runs.iter().map(|&(.., first, last)| (first, last)).collect()));
    // A submission may have installed its own asking while we waited.
    if journal().kept {
        return;
    }
    let (mut asked, mut written) = (Vec::new(), Vec::new());
    for &(i, k, ..) in &runs {
        ask_run(&pieces[i..k], &mut asked, &mut written);
    }
    note_hot(&written);
    let mut j = journal_mut();
    let now = next_asking();
    if !j.kept {
        j.ahead_asked = now;
        j.ahead = merged(asked);
    }
    for (page, parts) in written {
        j.note(page, parts, now);
    }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn slow(us: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    if us >= 1000 {
        SLOW[0].fetch_add(1, Relaxed);
        SLOW[1].fetch_add(us, Relaxed);
    }
    SLOW[2].fetch_max(us, Relaxed);
}

/// [`SLOW`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn slow_asks() -> [u64; 3] {
    [0, 1, 2].map(|i| SLOW[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

/// Whether a thread asks, between a submission's askings, about the memory
/// they found written (`VICTORY_ASK_EARLY=<ms>` between its rounds; off
/// unless given: in run cpu-2 the submissions' own askings were none the
/// cheaper for its 650 a frame, 12 to 18 ms where 9 were).
///
/// An asking's cost is the pages it finds written and resets, some 1.4
/// microseconds each, and the title writes 7,000 a frame: the first
/// submission that refreshes its 174 MB heap stood 8 to 10 ms in one call
/// (session play-1125-0203). Asked a little at a time while the title
/// records, the same pages are in the journal when the submission comes, and
/// its own asking finds those written since.
///
/// Nothing is seen later than before: a page goes into the journal as found
/// written by an asking of its own number, as from any thread that asks, and
/// the submission still asks for itself. A page the title writes again after
/// such a round faults once more.
pub(crate) fn early() -> Option<std::time::Duration> {
    static EVERY: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| {
        let ms = match std::env::var("VICTORY_ASK_EARLY") {
            Ok(v) => v.trim().parse::<f64>().unwrap_or(2.0),
            Err(_) => 0.0,
        };
        std::time::Duration::try_from_secs_f64(ms / 1000.0).ok().filter(|d| !d.is_zero())
    })
}

/// [`EARLY`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn early_asks() -> [u64; 2] {
    [0, 1].map(|i| EARLY[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

/// A submission's asking found `written` (pages).
pub(crate) fn note_hot(written: &[(usize, u16)]) {
    let Some(every) = early() else {
        return;
    };
    let mut hot = HOT.lock().unwrap_or_else(|e| e.into_inner());
    for (page, _) in written {
        let n = hot.entry(page / EARLY_PIECE).or_default();
        *n = (*n + 1).min(1 << 10);
    }
    HOT_MOVED.notify_one();
    drop(hot);
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-ask-early".into()).spawn(move || ask_early(every));
    });
}

pub(crate) fn ask_early(every: std::time::Duration) {
    use std::sync::atomic::Ordering::Relaxed;
    // So many rounds without a submission's asking: wait for one.
    const IDLE: u32 = 100;
    let mut round = 0u32;
    let mut idle = 0;
    let mut last = 0u64;
    loop {
        std::thread::sleep(every);
        let pieces: Vec<usize> = {
            let mut hot = HOT.lock().unwrap_or_else(|e| e.into_inner());
            let now = ASKED.load(Relaxed);
            idle = if now == last { idle + 1 } else { 0 };
            while idle > IDLE {
                hot = HOT_MOVED.wait(hot).unwrap_or_else(|e| e.into_inner());
                idle = 0;
            }
            round += 1;
            if round.is_multiple_of(64) {
                hot.retain(|_, n| {
                    *n /= 2;
                    *n > 0
                });
            }
            // The most written: a piece with a few pages is as dear to ask as
            // one with many.
            let mut most: Vec<(u32, usize)> = hot.iter().filter(|h| *h.1 >= 16).map(|(&p, &n)| (n, p)).collect();
            most.sort_unstable_by(|a, b| b.cmp(a));
            most.into_iter().take(EARLY_MOST).map(|(_, p)| p).collect()
        };
        let began = std::time::Instant::now();
        let mut asked = 0;
        for piece in pieces {
            // (A submission's asking stands: what it holds is answered from
            // the journal, and costs nothing here.)
            if published(piece * EARLY_PIECE * PAGE, (piece + 1) * EARLY_PIECE * PAGE) {
                continue;
            }
            asked += 1;
            let _ = writes(piece * EARLY_PIECE * PAGE, (piece + 1) * EARLY_PIECE * PAGE, false);
        }
        EARLY[0].fetch_add(asked, Relaxed);
        EARLY[1].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        last = ASKED.load(Relaxed);
    }
}

/// The submission's refreshes are done: `writes` asks the kernel again.
pub(crate) fn ask_ahead_done() {
    if is_kept() {
        return;
    }
    let mut j = journal_mut();
    if !j.kept {
        j.ahead.clear();
    }
}

/// Whether a submission asks the kernel once, before its first refresh,
/// about every range its lists refresh (`VICTORY_ASK_ONCE`; on by
/// default, `0` turns it off).
///
/// A submission's refreshes are done in groups, between the title's own
/// buffer copies (each copy flushes the refreshes recorded before it), and
/// every group asked the kernel again: 2,644 askings a frame, 70 a
/// submission. With the switch the journal answers all of them from one
/// asking made when the submission starts.
///
/// What changes: memory the title's other threads write while the
/// submission is being prepared is seen by the next submission's asking,
/// not by this one's later groups. What this submission's lists read was
/// written before they were submitted, so before the asking. Our own
/// writes into title memory while preparing are told to the journal
/// ([`wrote`]) or end the asking ([`ask_once_end`]).
pub(crate) fn once() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // On by default since run 81 (with card buffers: 375-450 ms a frame
    // against 573-647, the picture unchanged over four minutes);
    // `VICTORY_ASK_ONCE=0` asks per range, as before.
    *ON.get_or_init(|| std::env::var_os("VICTORY_ASK_ONCE").is_none_or(|v| v != "0"))
}

/// With [`once`]: asks about `ranges` (everything a submission's lists
/// refresh) in a single pass, including lone ranges, and lets that asking
/// stand until [`ask_once_end`].
pub(crate) fn ask_once(ranges: &[(usize, usize)]) {
    if !once() {
        return;
    }
    ask_once_end();
    if reservation::enabled() {
        crate::heap_hooks::tell_watch();
        let owned_ranges = owned_snapshot();
        let asked: Vec<(usize, usize)> = ranges
            .iter()
            .filter(|r| r.0 < r.1 && !published_after_tell(r.0, r.1))
            .filter(|r| !owned_in(&owned_ranges, r.0 / PAGE, r.1.div_ceil(PAGE)))
            .filter(|r| !not_write_watched(r.0 / PAGE, r.1.div_ceil(PAGE)))
            .copied()
            .collect();
        reservation::ask(&asked);
        return;
    }
    crate::heap_hooks::tell_watch();
    let owned_ranges = owned_snapshot();
    let mut pieces: Vec<(usize, usize)> = ranges
        .iter()
        .filter(|r| r.0 < r.1 && !published_after_tell(r.0, r.1))
        .map(|&(start, end)| (start / PAGE, end.div_ceil(PAGE)))
        .filter(|&(first, last)| !owned_in(&owned_ranges, first, last))
        .collect();
    if pieces.is_empty() {
        return;
    }
    pieces.sort_unstable();
    pieces.dedup();
    let mut runs = Vec::new();
    let mut i = 0;
    while i < pieces.len() {
        let first = pieces[i].0;
        let mut last = pieces[i].1;
        let mut k = i + 1;
        while k < pieces.len()
            && pieces[k].0 <= last + AHEAD_GAP
            && last.max(pieces[k].1) - first <= AHEAD_MAX
        {
            last = last.max(pieces[k].1);
            k += 1;
        }
        runs.push((i, k, first, last));
        i = k;
    }
    let _held = Askings::hold_or_all(merged(runs.iter().map(|&(.., first, last)| (first, last)).collect()));
    let (mut asked, mut written) = (Vec::new(), Vec::new());
    for &(i, k, ..) in &runs {
        ask_run_all(&pieces[i..k], &mut asked, &mut written);
    }
    let ahead = merged(asked);
    note_hot(&written);
    let mut j = journal_mut();
    let now = next_asking();
    j.ahead_asked = now;
    for (page, parts) in written {
        j.note(page, parts, now);
    }
    j.kept = !ahead.is_empty();
    KEPT.store(j.kept, std::sync::atomic::Ordering::Release);
    j.ahead = ahead;
}

/// `VICTORY_ASK_FIRST=1` (off by default; with [`once`]): a submission's one
/// asking is begun as soon as the submission has the lock, on a thread kept
/// for it ([`ask_first`]), beside the planning of the steps done on the card
/// and the look at the flights in the air; the submission waits for it where
/// it asked before, and asks for more there if it has to ([`ask_more`]).
///
/// Why: the asking is the kernel resetting the pages found written, 4 to 5
/// ms a frame on the thread a frame waits for, and it reads nothing the
/// steps before it make (session 2026-11-28 00:45: 4.3 to 5.4 ms of asking,
/// 5.8 to 18.5 ms of planning ahead of it, a frame).
///
/// What changes: the asking is made a few hundred microseconds earlier in
/// the submission. Memory the title's other threads write in that time is
/// seen by the next submission's asking, as what they write while the
/// refreshes run is today ([`once`]); what this submission's lists read was
/// written before they were submitted. What does not change: after a wait
/// for flights (what they landed is title memory written) the asking is made
/// again, whole, where it was made before; and the ranges of the list of
/// steps done on the card, which is made after the asking was begun, are
/// asked there.
pub(crate) fn first() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| once() && std::env::var_os("VICTORY_ASK_FIRST").is_some_and(|v| v == "1"))
}

/// [`ask_once`] of `ranges`, begun on the thread kept for it ([`first`]);
/// here and now if there is no such thread.
pub(crate) fn ask_first(ranges: Vec<(usize, usize)>) -> AskedFirst {
    type Job = Box<dyn FnOnce() + Send>;
    static THREAD: std::sync::OnceLock<Option<Mutex<std::sync::mpsc::Sender<Job>>>> = std::sync::OnceLock::new();
    let done = std::sync::Arc::new((Mutex::new(false), Condvar::new()));
    let told = done.clone();
    let job: Job = Box::new(move || {
        // (However it ends, the submission that waits goes on: where no
        // asking stands it makes its own.)
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask_once(&ranges)));
        *told.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        told.1.notify_all();
    });
    let thread = THREAD.get_or_init(|| {
        let (send, jobs) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("victory-ask".into())
            .spawn(move || {
                crate::cores::keep_on_fast_cores("victory-ask");
                // (The submitting thread waits for it.)
                let mut priority = crate::cores::Priority::new();
                jobs.into_iter().for_each(|job| {
                    priority.keep();
                    job()
                })
            })
            .ok()
            .map(|_| Mutex::new(send))
    });
    match thread {
        Some(send) => {
            if let Err(job) = send.lock().unwrap_or_else(|e| e.into_inner()).send(job) {
                (job.0)();
            }
        }
        None => job(),
    }
    AskedFirst(done)
}

/// After [`ask_first`] was waited for: asks about what of `ranges` the
/// asking that stands does not hold, and it stands on; all of them, as
/// [`ask_once`] does, if none stands (the first found nothing to hold, or
/// gave up). Whether anything was asked.
pub(crate) fn ask_more(ranges: &[(usize, usize)]) -> bool {
    if !once() {
        return false;
    }
    let held = {
        let j = journal();
        j.kept.then(|| j.ahead.clone())
    };
    let Some(held) = held else {
        ask_once(ranges);
        return true;
    };
    // (Outside the journal's lock: `published` has locks of its own.)
    let all_held = ranges.iter().all(|&(start, end)| {
        let (first, last) = (start / PAGE, end.div_ceil(PAGE));
        start >= end
            || published(start, end)
            || owned(first, last)
            || not_write_watched(first, last)
            || ahead_contains(&held, first, last)
    });
    if all_held {
        return false;
    }
    ask_rest(ranges);
    true
}

/// [`ask_once`] after its [`ask_ahead`]: what that left to `writes`, and the
/// asking stands.
pub(crate) fn ask_rest(ranges: &[(usize, usize)]) {
    // (Read, not taken: holding only its own pages ([`hold_pages`]), this
    // asking lets other threads ask meanwhile, and the journal goes on
    // answering them for what `ask_ahead` asked.)
    let mut ahead = journal().ahead.clone();
    // The ranges it asks about: those `ask_ahead` left, held until the
    // answers are in the journal.
    crate::heap_hooks::tell_watch();
    let owned_ranges = owned_snapshot();
    let mut pieces: Vec<(usize, usize)> = ranges
        .iter()
        .filter(|&&(start, end)| start < end && !published_after_tell(start, end))
        .map(|&(start, end)| (start / PAGE, end.div_ceil(PAGE)))
        .filter(|&(first, last)| {
            !ahead_contains(&ahead, first, last) && !owned_in(&owned_ranges, first, last) && !not_write_watched(first, last)
        })
        .collect();
    pieces.sort_unstable();
    pieces.dedup();
    let alone = merged(pieces.clone());
    let _held = Askings::hold_or_all(alone.clone());
    // `ask_ahead` leaves a range that lies alone to `writes`, which asks
    // once per flush: with one asking for the submission that was every
    // such range asked again at each of its 70 flushes (run 76: 2,300
    // askings a frame with the switch on, as without it). They are asked
    // here, once; what is not write-watched stays with `writes`.
    // (Those held, and no others: a range's bits found since are no reason
    // to ask about a range not held.)
    let mut written = Vec::new();
    let mut added = Vec::new();
    for (first, last) in alone {
        if let Some(pages) = kernel_written(first, last) {
            written.extend(pages);
            added.push((first, last));
            continue;
        }
        // Pieces are sorted by start and the merged groups are disjoint.
        // Within this group, an earlier successful probe covers a piece
        // exactly when its end reaches the end of that piece.
        let begin = pieces.partition_point(|&(a, _)| a < first);
        let end = begin + pieces[begin..].partition_point(|&(a, _)| a < last);
        let mut covered_to = first;
        for &(a, b) in &pieces[begin..end] {
            if covered_to < b && let Some(pages) = kernel_written(a, b) {
                written.extend(pages);
                added.push((a, b));
                covered_to = b;
            }
        }
    }
    if !added.is_empty() {
        ahead.extend(added);
        ahead = merged(ahead);
    }
    note_hot(&written);
    let mut j = journal_mut();
    // A number of its own, and the one this asking stands under: between
    // the two parts another thread may have asked about a range of the
    // second, copied it, and the title written it since. Under the first
    // part's number that write was older than the copy, and never copied.
    let now = next_asking();
    j.ahead_asked = now;
    for (page, parts) in written {
        j.note(page, parts, now);
    }
    j.kept = !ahead.is_empty();
    KEPT.store(j.kept, std::sync::atomic::Ordering::Release);
    j.ahead = ahead;
}

/// The submission's one asking stands no longer: its refreshes are done,
/// or title memory was written in a way the journal was not told.
pub(crate) fn ask_once_end() {
    if !is_kept() {
        return;
    }
    let mut j = journal_mut();
    if j.kept {
        j.kept = false;
        KEPT.store(false, std::sync::atomic::Ordering::Release);
        j.ahead.clear();
    }
}

/// We wrote title memory `[at, at + len)` while a submission's one asking
/// stands (the title's buffer copies, done at submission): its pages count
/// as written after that asking, so the refreshes that follow copy them.
pub(crate) fn wrote(at: usize, len: usize) {
    if len == 0 || !is_kept() {
        return;
    }
    let mut j = journal_mut();
    if !j.kept {
        return;
    }
    let now = next_asking();
    // What is copied from now on counts as copied after these writes (fork
    // PR 410): answers older than the writes in them made every refresh
    // until the next asking copy the pages again.
    j.ahead_asked = now;
    for page in at / PAGE..at.saturating_add(len).div_ceil(PAGE) {
        j.note(page, WHOLE, now);
    }
    for (_, others) in elsewhere(at, len) {
        for other in others {
            j.note(other / PAGE, WHOLE, now);
        }
    }
}

/// The blocks of `[at, at + len)` whose pages the title shows at other
/// addresses too, and there.
pub(crate) fn elsewhere(at: usize, len: usize) -> Vec<(usize, Vec<usize>)> {
    elsewhere_in([(at, len)])
}

pub(crate) fn elsewhere_in(spans: impl IntoIterator<Item = (usize, usize)>) -> Vec<(usize, Vec<usize>)> {
    if !view_guard() {
        return Vec::new();
    }
    let mut spans = spans.into_iter()
        .filter(|&(_, len)| len != 0)
        .map(|(at, len)| (at / BLOCK * BLOCK, at.saturating_add(len)))
        .peekable();
    if spans.peek().is_none() {
        return Vec::new();
    }
    crate::inplace::shown_elsewhere_in(spans)
}

/// One kernel asking for `pieces` (page ranges in order); by halves if it
/// fails, as a run across two reservations or into memory that is not
/// write-watched does. A piece alone is left to [`writes`]. Adds what was
/// asked to `asked` and the pages found written to `written`.
pub(crate) fn ask_run(pieces: &[(usize, usize)], asked: &mut Vec<(usize, usize)>, written: &mut Vec<(usize, u16)>) {
    if pieces.len() < 2 {
        return;
    }
    let first = pieces[0].0;
    let last = pieces.iter().map(|p| p.1).max().unwrap_or(first);
    if let Some(pages) = kernel_written(first, last) {
        written.extend(pages);
        asked.push((first, last));
        return;
    }
    let (a, b) = pieces.split_at(pieces.len() / 2);
    ask_run(a, asked, written);
    ask_run(b, asked, written);
}

/// As [`ask_run`], but also asks single write-watched pieces directly when
/// `pieces.len() == 1` (used by single-pass [`ask_once`]).
pub(crate) fn ask_run_all(pieces: &[(usize, usize)], asked: &mut Vec<(usize, usize)>, written: &mut Vec<(usize, u16)>) {
    if pieces.is_empty() {
        return;
    }
    let first = pieces[0].0;
    let last = pieces.iter().map(|p| p.1).max().unwrap_or(first);
    if asked.iter().rev().take(4).any(|&(x, y)| x <= first && last <= y) {
        return;
    }
    if let Some(pages) = kernel_written(first, last) {
        written.extend(pages);
        asked.push((first, last));
        return;
    }
    if pieces.len() == 1 {
        return;
    }
    let (a, b) = pieces.split_at(pieces.len() / 2);
    ask_run_all(a, asked, written);
    ask_run_all(b, asked, written);
}

/// Whether `[first, last)` lies inside a sorted, non-touching `ahead` slice.
#[inline]
pub(crate) fn ahead_contains(ahead: &[(usize, usize)], first: usize, last: usize) -> bool {
    debug_assert!(ahead.windows(2).all(|w| w[0].1 < w[1].0));
    if ahead.len() <= 8 {
        ahead.iter().any(|&(a, b)| a <= first && last <= b)
    } else {
        let i = ahead.partition_point(|&(a, _)| a <= first);
        i > 0 && ahead[i - 1].1 >= last
    }
}

/// What [`writes`] would say of `[start, end)` from the journal alone, if
/// the range lies in one asked ahead ([`ask_ahead`], [`ask_once`]): the
/// pages written since tracking began and the asking that last found each
/// written, with the number of the asking that stands (as [`writes`] gives
/// it). `None` if the kernel would have to be asked.
pub(crate) fn asked(start: usize, end: usize) -> Option<(u64, Vec<(usize, u64)>)> {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let j = journal();
    let of = |j: &Journal| {
        if j.sync_epochs {
            WRITTEN_EPOCHS.collect_range(first, last)
        } else {
            j.written.range(first..last).map(|(&p, &w)| (p, w)).collect()
        }
    };
    if ahead_contains(&j.ahead, first, last) {
        return Some((j.ahead_asked, of(&j)));
    }
    // Its owner tells its writes: an asking of its own, with nothing asked.
    owned(first, last).then(|| (next_asking(), of(&j)))
}

/// Whether [`writes`] of `[start, end)` would wait for another thread's
/// asking of some of it (a submission's holds everything).
pub(crate) fn would_wait(start: usize, end: usize, guarded: bool) -> bool {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let ahead = ahead_contains(&journal().ahead, first, last);
    if ahead || guarded && published(start, end) {
        return false;
    }
    ASKING.0.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, b)| a < last && first < b)
}


impl Asking {
pub(super) fn hold(first: usize, last: usize) -> Asking {
    let mut held = ASKING.0.lock().unwrap_or_else(|e| e.into_inner());
    if held.iter().any(|&(a, b)| a < last && first < b) {
        held = waited(0, || {
            let mut held = held;
            while held.iter().any(|&(a, b)| a < last && first < b) {
                held = ASKING.1.wait(held).unwrap_or_else(|e| e.into_inner());
            }
            held
        });
    }
    held.push((first, last));
    Asking(first, last)
}

/// Everything: an asking for a whole submission.
pub(super) fn hold_all() -> Asking {
    Asking::hold(0, usize::MAX)
}
}


impl Askings {
/// `ranges`: page ranges in order, none touching another ([`merged`]).
pub(super) fn hold(ranges: Vec<(usize, usize)>) -> Askings {
    let mut held = ASKING.0.lock().unwrap_or_else(|e| e.into_inner());
    if held.iter().any(|&(a, b)| overlaps(&ranges, a, b)) {
        held = waited(0, || {
            let mut held = held;
            while held.iter().any(|&(a, b)| overlaps(&ranges, a, b)) {
                held = ASKING.1.wait(held).unwrap_or_else(|e| e.into_inner());
            }
            held
        });
    }
    held.extend_from_slice(&ranges);
    Askings(ranges)
}

/// Those of `ranges` (in order, none touching another) if
/// [`hold_pages`], else all memory.
pub(super) fn hold_or_all(ranges: Vec<(usize, usize)>) -> Result<Askings, Asking> {
    if hold_pages() { Ok(Askings::hold(ranges)) } else { Err(Asking::hold_all()) }
}
}


impl AskedFirst {
/// Until that asking is made (or has given up: [`ask_more`] finds out).
pub(crate) fn wait(self) {
    let done = &*self.0;
    let mut made = done.0.lock().unwrap_or_else(|e| e.into_inner());
    while !*made {
        made = done.1.wait(made).unwrap_or_else(|e| e.into_inner());
    }
}
}
