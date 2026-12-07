use super::*;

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
pub(crate) fn hold(first: usize, last: usize) -> Asking {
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
pub(crate) fn hold_all() -> Asking {
    Asking::hold(0, usize::MAX)
}
}


impl Askings {
/// `ranges`: page ranges in order, none touching another ([`merged`]).
pub(crate) fn hold(ranges: Vec<(usize, usize)>) -> Askings {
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
pub(crate) fn hold_or_all(ranges: Vec<(usize, usize)>) -> Result<Askings, Asking> {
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
