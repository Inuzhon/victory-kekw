use super::*;

/// Whether a submission's refreshes of host copies run on several threads,
/// a copy to a thread (`VICTORY_WIDE_REFRESH=0` disables it; `=1` forces it).
///
/// A submission brings some sixty copies up to date, one after the other
/// on the submitting thread: for each, the pages the title wrote are asked
/// for and read through the kernel into the copy. That is the frame line's
/// "copies", 45-50 ms a frame, and the copies have nothing to do with one
/// another: each refresh writes its own copy and its own notes, and reads
/// title memory. With the switch the copies of a flush (four or more) are
/// spread over the threads kept for the snapshots (`crate::shadow::wide`).
/// The write-watch journal and the guards are behind their own locks, as
/// they are for the title's threads.
pub(crate) fn wide_refresh() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        wide_refresh_enabled(
            std::env::var("VICTORY_WIDE_REFRESH").ok().as_deref(),
            std::thread::available_parallelism().ok().map(|n| n.get()),
        )
    })
}

pub(crate) fn wide_refresh_enabled(setting: Option<&str>, logical_cpus: Option<usize>) -> bool {
    match setting {
        Some("1") => true,
        Some("0") => false,
        _ => logical_cpus.is_some_and(|n| n >= 4),
    }
}

/// Whether the copies that a submission's shaders write are brought up to
/// date together, on several threads, ahead of its steps
/// (`VICTORY_REFRESH_AHEAD=0`: each before the step that gives it to them).
///
/// 580 copies a frame, one after the other on the submitting thread, 3.4 to
/// 6.5 ms (session play-1125-0203).
pub(crate) fn ahead_of_writes() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_REFRESH_AHEAD").is_none_or(|v| v != "0") && wide_refresh() && crate::watch::light())
}

/// Whether everything a submission refreshes is brought up to date in one go,
/// on several threads, ahead of its steps (`VICTORY_REFRESH_FRONT=1`, and with
/// `VICTORY_JOIN_PARTS`, which needs it; else in groups where the steps ask
/// for it). Measured on its own at nothing (run submit-1: refreshes 17.1 ms a
/// frame without, 18.3 with).
///
/// A submission's refreshes were done in up to five groups one after the other
/// (the copies its shaders write, those between its steps, what is left),
/// each ending with the threads waiting for the last copy; and the submitting
/// thread went over all the steps once for each question it has (what to ask
/// about, what flights may write too, what shaders write). A refresh may come
/// earlier than its step: the title's bytes are the same until a step writes
/// title memory, and behind such a step everything is asked for again, as it
/// was.
pub(crate) fn refresh_front() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    ahead_of_writes() && (joins_asked().0 > 1 || *ON.get_or_init(|| crate::switch::on("VICTORY_REFRESH_FRONT")))
}

/// With very many refreshes in front of a submission, those known to copy
/// nothing are sifted out on all threads before the write watch is asked
/// ahead, as they are with few: it is asked for those left only, and the
/// threads then share what copies. Without it the asking ahead takes all of
/// them, and each is sifted beside the others' copies.
pub(crate) fn front_sift() -> bool {
    crate::toggled!("VICTORY_FRONT_SIFT")
}

/// [`front_sift`]: filters `(span_idx, from, to)` entries in parallel using
/// 64-item scoped chunks and a pre-snapshotted `ahead` list (zero `Arc<Shadow>`
/// clones and zero journal locks per span), preserving order in place.
pub(crate) fn sift_indexed(
    dirty: &mut Vec<(usize, usize, usize)>,
    spans: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)],
    ahead: &[(usize, usize)],
) {
    use std::sync::atomic::AtomicBool;
    const SIFT_CHUNK: usize = 64;
    let keep: Vec<AtomicBool> = (0..dirty.len()).map(|_| AtomicBool::new(false)).collect();
    crate::shadow::wide_each_scoped(dirty.len(), SIFT_CHUNK, &|lo, hi| {
        for i in lo..hi {
            let (idx, from, to) = dirty[i];
            if !spans[idx].0.nothing_new_with(ahead, from, to - from) {
                keep[i].store(true, Ordering::Relaxed);
            }
        }
    });
    let all = dirty.len();
    let mut idx = 0usize;
    dirty.retain(|_| {
        let keep_one = keep[idx].load(Ordering::Relaxed);
        idx += 1;
        keep_one
    });
    let skipped = (all - dirty.len()) as u64;
    if skipped != 0 {
        FLUSHES[2].fetch_add(skipped, Ordering::Relaxed);
    }
}

/// [`flush_sift`]: filters out unchanged spans in parallel
/// using 64-item scoped chunks and a pre-snapshotted `ahead` list (zero
/// journal locks per span), preserving order and reusing `spans`'s capacity.
pub(crate) fn sift_spans(
    mut spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    ahead: &[(usize, usize)],
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    use std::sync::atomic::AtomicBool;
    const SIFT_CHUNK: usize = 64;
    let keep: Vec<AtomicBool> = (0..spans.len()).map(|_| AtomicBool::new(false)).collect();
    crate::shadow::wide_each_scoped(spans.len(), SIFT_CHUNK, &|lo, hi| {
        for i in lo..hi {
            let (shadow, from, to) = &spans[i];
            if !shadow.nothing_new_with(ahead, *from, *to - *from) {
                keep[i].store(true, Ordering::Relaxed);
            }
        }
    });
    let all = spans.len();
    let mut idx = 0usize;
    spans.retain(|_| {
        let dirty = keep[idx].load(Ordering::Relaxed);
        idx += 1;
        dirty
    });
    let skipped = (all - spans.len()) as u64;
    if skipped != 0 {
        FLUSHES[2].fetch_add(skipped, Ordering::Relaxed);
    }
    spans
}

/// Start the largest texture first in this CPU worker batch, leaving every
/// other job in its original order. The byte count is an estimate: even a
/// large texture may already be current. No GPU command list is reordered.
pub(crate) fn largest_first<T>(jobs: &mut [T], bytes: impl Fn(&T) -> usize) {
    let Some((first, rest)) = jobs.split_first() else { return };
    let (mut best, mut size) = (0, bytes(first));
    for (i, job) in rest.iter().enumerate() {
        let n = bytes(job);
        if n > size {
            best = i + 1;
            size = n;
        }
    }
    jobs[..=best].rotate_right(1);
}

#[test]
pub(crate) fn promote_one_refresh_preserves_ties_and_all_other_jobs() {
    for n in 0..65 {
        let mut jobs: Vec<_> = (0..n).map(|i| (i, (i * 13) % 7)).collect();
        let mut expected = jobs.clone();
        if let Some(max) = expected.iter().map(|x| x.1).max() {
            let at = expected.iter().position(|x| x.1 == max).unwrap();
            let first = expected.remove(at);
            expected.insert(0, first);
        }
        largest_first(&mut jobs, |x| x.1);
        assert_eq!(jobs, expected);
    }
}

/// Per copy what is refreshed in front of a submission's steps, as
/// [`written_spans`]'s but of all copies, up to the copy's first write by
/// shaders in each part of the submission (`Touch::Part`: another begins).
/// What a part refreshes of a copy it has given to its shaders stays where it
/// stands: around what they write. What a later part refreshes is the
/// title's bytes of before either.
#[cfg(test)]
pub(crate) fn front_spans(steps: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize)> {
    let mut at: ByCopy<usize> = ByCopy::default();
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut given: Vec<u32> = Vec::new();
    front_spans_into(steps, &mut at, &mut spans, &mut given);
    spans
}

pub(crate) fn front_spans_into(
    steps: impl Iterator<Item = Touch>,
    at: &mut ByCopy<usize>,
    spans: &mut Vec<(usize, usize, usize)>,
    given: &mut Vec<u32>,
) {
    at.clear();
    spans.clear();
    given.clear();
    let (mut part, mut last) = (1, usize::MAX);
    for step in steps {
        match step {
            Touch::Refresh(copy, from, to) => {
                // (Most come several times on end.)
                let i = if spans.get(last).is_some_and(|s| s.0 == copy) {
                    last
                } else {
                    *at.entry(copy).or_insert_with(|| {
                        spans.push((copy, usize::MAX, 0));
                        given.push(0);
                        spans.len() - 1
                    })
                };
                last = i;
                if given[i] != part {
                    let span = &mut spans[i];
                    (span.1, span.2) = (span.1.min(from), span.2.max(to));
                }
            }
            Touch::Write(copy) => {
                let i = *at.entry(copy).or_insert_with(|| {
                    spans.push((copy, usize::MAX, 0));
                    given.push(0);
                    spans.len() - 1
                });
                given[i] = part;
            }
            Touch::Part => part += 1,
            Touch::Title | Touch::Nothing => {}
        }
    }
    spans.retain(|s| s.1 < s.2);
}

/// Of `steps`, up to the first that writes title memory: the copies given to
/// shaders, each with the range its refreshes before that cover.
pub(crate) fn written_spans(steps: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize)> {
    // (From, to, given to shaders.)
    let mut spans: ByCopy<(usize, usize, bool)> = ByCopy::default();
    for step in steps {
        match step {
            Touch::Refresh(copy, from, to) => {
                let span = spans.entry(copy).or_insert((from, to, false));
                if !span.2 {
                    (span.0, span.1) = (span.0.min(from), span.1.max(to));
                }
            }
            // (Not refreshed before: nothing of it is due.)
            Touch::Write(copy) => {
                if let Some(span) = spans.get_mut(&copy) {
                    span.2 = true;
                }
            }
            Touch::Title => break,
            Touch::Nothing | Touch::Part => {}
        }
    }
    spans.into_iter().filter(|(_, s)| s.2).map(|(copy, (from, to, _))| (copy, from, to)).collect()
}

/// Whether the fills of a submission's upload memory are done together on
/// several threads (`VICTORY_WIDE_FILLS=0`: one after the other, where the
/// lists name them).
///
/// They are 7,000 to 12,000 a frame, some 500 bytes each, 5 ms of the
/// submitting thread. Each reads title memory and writes memory of its own
/// that the card alone reads, when the lists run; they are done before the
/// next step that writes title memory or runs code of ours, and before the
/// submission goes on from its steps.
pub(crate) fn wide_fills() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_FILLS").is_none_or(|v| v != "0") && wide_refresh())
}

/// Whether a submission's textures are brought up to date on several
/// threads (`VICTORY_WIDE_TEXTURES=0`: one after the other, where the lists
/// name them, as before).
///
/// They are read, hashed and, if they changed, detiled into their staging
/// buffers: 5 ms a frame of the submitting thread, for some 16 MB. Each has
/// its own buffer, notes and lock, and is refreshed by the title's own
/// threads as it is. They are done before the next step that writes title
/// memory, as the copies' refreshes are, and before the lists go to the
/// card. What is new: the note of a list that its upload takes what the
/// buffer then holds (`texture.rs`, `dirty`) may come ahead of the refresh
/// an earlier list of the submission asked for, not behind it. The texture
/// is then uploaded by a later list too, once more than needed.
pub(crate) fn wide_textures() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_TEXTURES").is_none_or(|v| v != "0") && wide_refresh())
}

/// At a flush among the steps with very many refreshes (the heap's buffer
/// views once a frame), those known to copy nothing are sifted out on all
/// threads before the write watch is asked ahead, as they are with few: it
/// is asked for those left only. On by default (`VICTORY_FLUSH_SIFT=0` for
/// the old behaviour where asking ahead takes all of them).
pub(crate) fn flush_sift() -> bool {
    crate::toggled!("VICTORY_FLUSH_SIFT")
}
