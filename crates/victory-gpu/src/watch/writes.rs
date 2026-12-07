use super::*;

/// The pages of `[start, end)` (whole pages) as last written, for pages
/// written since tracking began: `(page number, asking)` in page order, and
/// this asking's number, which is higher than any in the list but those the
/// kernel just reported. `None` if the memory is not write-watched (nor,
/// with `guarded`, view memory, which is then guarded).
pub(crate) fn writes(start: usize, end: usize, guarded: bool) -> Option<(u64, Vec<(usize, u64)>)> {
    writes_with(start, end, guarded, |j, first, last| {
        if j.sync_epochs {
            WRITTEN_EPOCHS.collect_range(first, last)
        } else {
            j.written.range(first..last).map(|(&p, &w)| (p, w)).collect()
        }
    })
}

/// Asks the same journal as [`writes`] when only the presence of a newer
/// write matters. Texture refreshes avoid collecting the page records.
pub(crate) fn writes_since(start: usize, end: usize, guarded: bool, since: u64) -> Option<(u64, bool)> {
    writes_with(start, end, guarded, |j, first, last| {
        if j.sync_epochs {
            WRITTEN_EPOCHS.any_after(first, last, since)
        } else {
            j.written.range(first..last).any(|(_, &w)| w > since)
        }
    })
}

pub(crate) fn writes_with<T>(
    start: usize,
    end: usize,
    guarded: bool,
    project: impl Fn(&Journal, usize, usize) -> T,
) -> Option<(u64, T)> {
    // Guarding asks Windows about the pages and protects them: a lazy view
    // is none to it yet. (Not so a view in the books alone, which is
    // guarded there: [`use_soft_views`].)
    if guarded && soft().is_none() {
        materialize(start, end.saturating_sub(start));
    }
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let of = |j: &Journal| project(j, first, last);
    // Asked ahead with the submission's other ranges: the journal has it.
    let ahead = |j: &Journal| ahead_contains(&j.ahead, first, last).then(|| (j.ahead_asked, of(j)));
    if let Some(known) = ahead(&journal()) {
        return Some(known);
    }
    // Memory of ours whose owner tells its writes: the journal has them.
    if owned(first, last) {
        let j = journal();
        return Some((next_asking(), of(&j)));
    }
    // Read-only since an asking noted it: the bits first, then the journal.
    if guarded && published(start, end) {
        #[cfg(feature = "diagnostics")]
        {
            tally(2, 1);
            crate::faultbook::note(crate::faultbook::What::Known, first, last, 0);
        }
        let j = journal();
        return Some((next_asking(), of(&j)));
    }
    // Asked unguarded, view memory read-only by our hand keeps no written
    // pages: the kernel refuses the asking, and the answer is `None` without
    // it. Textures in view memory ask so before asking guarded: 361 refused
    // askings a frame in a Linux run's gameplay (2026-11-29).
    if !guarded && light() && PROTECTED.any(first, last) {
        return None;
    }
    // Asked, and the answer noted, with the range held: nothing else asks
    // about any of it in between.
    let _range = Asking::hold(first, last);
    if let Some(known) = ahead(&journal()) {
        return Some(known);
    }
    let mut guards_asked = false;
    // (View memory read-only by our hand, or known view/placeholder memory:
    // the kernel `GetWriteWatch` would refuse.)
    let refused = guarded && not_write_watched(first, last);
    let pages = match if refused { None } else { kernel_written(first, last) } {
        Some(pages) => pages,
        None => {
            guards_asked = true;
            if !guarded {
                return None;
            }
            #[cfg(feature = "diagnostics")]
            let guarding = std::time::Instant::now();
            let written = guard(first * PAGE, last * PAGE).map(|pages| pages.into_iter().map(|p| (p, WHOLE)).collect::<Vec<_>>());
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                let us = guarding.elapsed().as_micros() as u64;
                add(C::GuardUs, us);
                if written.is_some() {
                    add(C::Watches, 1);
                    add(C::WatchUs, us);
                    slow(us);
                }
            }
            written?
        }
    };
    if pages.is_empty() {
        // Nothing to note: the others may go on reading. Still publish clean
        // and known-hole blocks so subsequent refreshes take the lock-free
        // `published()` fast path instead of re-entering `guard()`.
        if guards_asked && light() {
            publish_range(first, last);
        }
        let j = journal();
        return Some((next_asking(), of(&j)));
    }
    let answer = {
        let mut j = journal_mut();
        let now = next_asking();
        for &(page, parts) in &pages {
            j.note(page, parts, now);
        }
        (now, of(&j))
    };
    // Noted: what the guards made clean (or know to be placeholder holes) of
    // `[first, last)` is known by its bits from now on. (The range is still
    // held: no other asking of any of it came between.)
    if guards_asked && light() {
        publish_range(first, last);
    }
    Some(answer)
}

/// Whether nothing of `[start, end)` was written that a copy with the notes
/// `copied_at` (the asking after which each page from page `base` on was taken)
/// and `ranged` (the asking after which a range that holds this one was taken
/// whole, or 0) does not hold, using a pre-snapshotted `ahead` list and
/// [`WRITTEN_EPOCHS`]. Acquires zero locks; `false` if something would have to
/// be asked.
#[allow(dead_code)] // the lock-free ask, not wired into the sweep yet
pub(crate) fn nothing_new_with(
    ahead: &[(usize, usize)],
    start: usize,
    end: usize,
    base: usize,
    copied_at: &[std::sync::atomic::AtomicU64],
    ranged: u64,
) -> bool {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let known = published(start, end);
    #[cfg(feature = "diagnostics")]
    if known {
        crate::faultbook::note(crate::faultbook::What::Known, first, last, 1);
    }
    let known = known || owned(first, last);
    if !known && !ahead_contains(ahead, first, last) {
        return false;
    }
    let Some(taken) = first.checked_sub(base).and_then(|from| copied_at.get(from..last - base)) else {
        return false;
    };
    WRITTEN_EPOCHS.all_within(first, last, taken, ranged)
}

/// Zero-allocation single-range lock-free [`nothing_new_with`]: skips [`JOURNAL`]
/// entirely when `published(start, end)` is true, otherwise borrows `j.ahead`
/// without cloning.
pub(crate) fn nothing_new_single(
    start: usize,
    end: usize,
    base: usize,
    copied_at: &[std::sync::atomic::AtomicU64],
    ranged: u64,
) -> bool {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let known = published(start, end);
    #[cfg(feature = "diagnostics")]
    if known {
        crate::faultbook::note(crate::faultbook::What::Known, first, last, 1);
    }
    let known = known || owned(first, last);
    if !known && !ahead_contains(&journal().ahead, first, last) {
        return false;
    }
    let Some(taken) = first.checked_sub(base).and_then(|from| copied_at.get(from..last - base)) else {
        return false;
    };
    WRITTEN_EPOCHS.all_within(first, last, taken, ranged)
}

/// [`nothing_new_all`]'s test of one range past the bits, `taken` cut to pages `first..last`.
pub(crate) fn new_in(j: &Journal, known: bool, first: usize, last: usize, taken: &[u64], ranged: u64) -> bool {
    if !known && !ahead_contains(&j.ahead, first, last) {
        return false;
    }
    (ranged != 0 || taken.iter().all(|&at| at != 0))
        && j.written.range(first..last).all(|(&page, &write)| write <= taken[page - first].max(ranged))
}

/// [`nothing_new`] of many ranges, each `(start, end, taken, ranged)` with
/// `taken` the asking after which each of its pages was taken: the bits of
/// all of them first, then the journal read once for all.
pub(crate) fn nothing_new_all(looks: &[(usize, usize, Vec<u64>, u64)]) -> Vec<bool> {
    let known: Vec<bool> = looks
        .iter()
        .map(|&(start, end, ..)| {
            let known = published(start, end);
            #[cfg(feature = "diagnostics")]
            if known {
                crate::faultbook::note(crate::faultbook::What::Known, start / PAGE, end.div_ceil(PAGE), 1);
            }
            known || owned(start / PAGE, end.div_ceil(PAGE))
        })
        .collect();
    let j = journal();
    looks
        .iter()
        .zip(known)
        .map(|((start, end, taken, ranged), known)| new_in(&j, known, start / PAGE, end.div_ceil(PAGE), taken, *ranged))
        .collect()
}


impl Tracked {
/// Takes changed pages of `[from, to)`, cut to the tracked range. A
/// partial page stays changed so a later take can read its other bytes.
pub(crate) fn take(&self, from: usize, to: usize) -> Vec<(usize, usize)> {
    let (from, to) = (from.max(self.start), to.min(self.end));
    if from >= to {
        return Vec::new();
    }
    let Some((_, pages)) = writes(from, to, true) else {
        return Vec::new();
    };
    let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
    let mut new: Vec<(usize, u64)> = Vec::new();
    for (page, write) in pages {
        let last = seen.get(&page).copied();
        if last.is_some_and(|last| last >= write) || (page * PAGE).max(from) >= ((page + 1) * PAGE).min(to) {
            continue;
        }
        // Keep partial pages dirty: the caller has not taken the rest.
        if (page * PAGE).max(self.start) >= from
            && ((page + 1) * PAGE).min(self.end) <= to
        {
            seen.insert(page, write);
        }
        new.push((page, last.unwrap_or(0)));
    }
    // Of a page taken before, the parts written since, where they are
    // known (`VICTORY_TAKE_PARTS=0`: the page).
    let parts = if crate::toggled!("VICTORY_TAKE_PARTS") { parts_written(&new) } else { vec![WHOLE; new.len()] };
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (&(page, last), &parts) in new.iter().zip(&parts) {
        for (first, past) in part_runs(if last == 0 { WHOLE } else { parts }) {
            let (start, end) = ((page * PAGE + first * KERNEL_PAGE).max(from), (page * PAGE + past * KERNEL_PAGE).min(to));
            if start >= end {
                continue;
            }
            match ranges.last_mut() {
                Some((_, last)) if *last == start => *last = end,
                _ => ranges.push((start, end)),
            }
        }
    }
    ranges
}
}
