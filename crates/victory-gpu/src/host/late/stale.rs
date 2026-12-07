use super::*;

/// With flights in the air, after the submission's write-watch asking:
/// whether `runs` refresh a range of a host copy that a flight's shaders
/// may write and that the title wrote since it was last copied. The
/// refresh leaves ranges shaders are writing alone (`Shadow::update`), so
/// the title's bytes there would reach the card a submission late.
pub(crate) fn stale_under_flights(runs: &[&HostList]) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    stale_of(pending_refresh_spans(runs))
}

pub(crate) fn pending_refresh_spans(runs: &[&HostList]) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    use std::sync::Arc;
    // Per copy, the span of what is refreshed (a flush brings that much
    // up to date at most).
    let mut spans: Vec<(Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    // Only index copies that have pending writes. A frame has 20,000
    // refreshes of some 4,500 copies. No flight starts writing while we scan;
    // if the last writer lands, `stale_of` finds no writes left to resolve.
    let mut places: ByCopy<usize> = ByCopy::default();
    for list in runs {
        for step in &list.deferred().copies {
            let Step::Refresh(shadow, address, len) = step else { continue };
            if !shadow.writes_pending() {
                continue;
            }
            let place = places.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| {
                spans.push((shadow.clone(), *address, *address + *len));
                spans.len() - 1
            });
            let s = &mut spans[*place];
            (s.1, s.2) = (s.1.min(*address), s.2.max(*address + *len));
        }
    }
    spans
}

/// Of `spans` (a copy shaders may be writing, and the span of what a
/// submission refreshes of it), those [`stale_under_flights`] answers.
pub(crate) fn stale_of(
    mut spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    if late_exact() {
        // The title's bytes are put in beside the flights' writes; a
        // settle is still due where that could not be done. At most this
        // many changed runs go up to copies in the card's memory, each a
        // copy of its own there. With [`card_steps`] the pages of the
        // title's ring of constants come here too, which were waited for
        // before: hundreds of short runs each, at about 1.5 us a run.
        let mut runs_left = if card_steps::stage() > 0 { 4096 } else { 512 };
        spans.retain(|(shadow, from, to)| shadow.merge_under_writes(*from, *to - *from, &mut runs_left));
        return spans;
    }
    spans.retain(|(shadow, from, to)| shadow.stale_under_writes(*from, *to - *from));
    spans
}

/// How many parts of submissions, and lists, the line's thread gives to the
/// host as one (`VICTORY_JOIN_PARTS=<n>`; off by default, 1; `VICTORY_JOIN_LISTS`,
/// 48).
///
/// The idea is fxceless/victory-fork's, commit 39731795 (GPL-3.0-or-later, as
/// this): the title's lists wait for memory values, which cuts a frame into
/// some 29 parts, each prepared on its own: the write watch asked, the heaps'
/// records, the title's bytes under the flights' writes, a list that sends
/// what changed and one that compares. (Run submit-1, the dorm, 12 of 28 parts
/// joined, eight at most: the thread works 51.4 ms a frame instead of 54.8, the
/// frame is 0.6 to 3 ms shorter.) What differs here: the parts are taken
/// off one queue's entries of the line (`crate::queue`), still go to the queue
/// in calls of their own, and everything they refresh is brought up to date in
/// front of the first ([`refresh_front`], without which a later part's title
/// bytes under an earlier part's declared writes would go missing).
pub(crate) fn joins() -> (usize, usize) {
    if ahead_of_writes() { joins_asked() } else { (1, 1) }
}

pub(crate) fn joins_asked() -> (usize, usize) {
    static MOST: OnceLock<(usize, usize)> = OnceLock::new();
    let of = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok());
    let (parts, lists) = *MOST.get_or_init(|| (of("VICTORY_JOIN_PARTS").unwrap_or(1).max(1), of("VICTORY_JOIN_LISTS").unwrap_or(48).max(1)));
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_JOIN_PARTS") {
        return (if on { 8 } else { 1 }, lists);
    }
    (parts, lists)
}

/// With flights in the air: before which part of joined submissions
/// ([`joins`]) they are cut, so that the parts ahead of the first one that
/// waits for flights go to the card without waiting
/// (`VICTORY_CUT_WAITING=1`; off by default).
///
/// The parts are joined while they wait in the line, without looking at
/// the flights, and are prepared as one: a part that reads what a flight
/// writes held back those in front of it too. In one run past the intro
/// the line waited three times a frame for fills of the title's ring of
/// constants, and the card stood behind the thread that lands and
/// prepares with nothing of ours queued. Cut, the parts in front run on
/// the card while the rest waits.
///
/// Only for the relay's exact wait ([`relay_exact`]), which waits for the
/// flights that write what is read and not for the parts just sent; a
/// settle for everything would wait for those as well.
pub(crate) fn cut_waiting(runs: &[&HostList], parts: &[usize]) -> Option<usize> {
    if parts.is_empty() || !cut_waiting_on() || !relay_exact() {
        return None;
    }
    let (written, copies) = {
        let line = line();
        if line.written.is_empty() {
            return None;
        }
        (line.written.clone(), card_steps::copies(&line))
    };
    let why = |runs: &[&HostList]| blocked_by(&written, runs, false).or_else(|| card_steps::copied_read(&copies, runs).then_some(WHY_READ));
    let mut cut = 0;
    for &end in parts.iter().chain(std::iter::once(&runs.len())) {
        match why(&runs[cut..end]) {
            None => cut = end,
            Some(WHY_READ) => break,
            Some(_) => return None,
        }
    }
    // (Copies at their place are looked at across parts.)
    if cut == 0 || cut == runs.len() || why(&runs[..cut]).is_some() {
        return None;
    }
    LATE_STATS[19].fetch_add(1, Ordering::Relaxed);
    Some(cut)
}

pub(crate) fn cut_waiting_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_CUT_WAITING"))
}

/// Whether the part `next` can be prepared together with `ahead`, which goes
/// before it and has not been sent: nothing done on the CPU for it reads what
/// those give their shaders, write back or write when they are done, and it
/// changes no title memory that they read ([`Step::Copy`], [`Step::Run`]).
pub(crate) fn joinable<'a>(ahead: impl Iterator<Item = &'a HostList>, next: &[&HostList]) -> bool {
    if next.iter().any(|l| l.deferred().copies.iter().any(|s| matches!(s, Step::Copy(..) | Step::Run(_)))) {
        return false;
    }
    let ahead: Vec<&HostList> = ahead.collect();
    let mut written: Vec<(usize, usize)> = declared_writes(&ahead).into_iter().flat_map(|(_, ranges)| ranges).collect();
    for list in &ahead {
        let deferred = list.deferred();
        written.extend(deferred.writes.iter().map(|&(at, _, bytes)| (at, at + bytes)));
        written.extend(deferred.backs.iter().map(|&(_, at, shape)| (at, at + shape.guest_bytes())));
        written.extend(deferred.texture_backs.iter().map(crate::texback::Back::range));
    }
    let mut joined = Vec::new();
    join_ranges(&mut joined, written);
    blocked_by(&joined, next, false).is_none()
}

/// Whether a bottom-of-pipe write of `list` meets `wait`.
pub(crate) fn will_meet(list: &HostList, wait: &crate::list::ValueWait) -> bool {
    let (address, bytes) = wait.place();
    // The last write there says.
    let deferred = list.deferred();
    let last = deferred.writes.iter().rev().find(|(at, _, n)| *at < address + bytes && address < *at + *n);
    matches!(last, Some((at, crate::queue::Written::Value(v), n)) if *at == address && *n >= bytes && wait.holds_for(*v))
}

/// Whether a submission sent ahead is cut before its first list that waits
/// for flights, and the lists in front of it go to the card at once
/// (`VICTORY_SEND_FREE_FIRST=1`; off by default).
///
/// The card stood 37 ms a frame with nothing of ours queued while the
/// submitting thread worked, in a play run of 2026-11-27 (game
/// 90-180 s, 222 ms frames): a submission that reads what the flights write
/// waits for them to land, the card runs dry, and its lists are prepared
/// after that with the card standing. Its first lists may read nothing the
/// flights write: those now run behind the flights while the thread waits
/// and prepares the rest.
pub(crate) fn send_free_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_SEND_FREE_FIRST"))
}
