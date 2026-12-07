use super::*;

/// For the frame-rate line: where the CPU's search for shader writes goes
/// (per frame). A copy of a title buffer can go to the card's memory,
/// where the card does the search (`VICTORY_CARD_BUFFERS_MIN_MB`); a
/// window outside buffers cannot as the code stands.
pub(crate) fn back_line(frames: f64) {
    let c: Vec<f64> = BACK_CLASS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if c.iter().all(|&v| v == 0.0) {
        return;
    }
    let mb = |v: f64| v / (1 << 20) as f64;
    tracing::info!(
        "shader writes looked for on the CPU per frame: {:.1} MB compared in {:.0} ranges of windows outside buffers ({:.1} MB \
         snapshotted), {:.1} MB in {:.0} ranges of title buffers' copies ({:.1} MB snapshotted), of them {:.1} MB in copies \
         of 1 MiB or more (VICTORY_CARD_BUFFERS_MIN_MB=1 would have the card look there)",
        mb(c[2]),
        c[5],
        mb(c[0]),
        mb(c[3]),
        c[6],
        mb(c[1]),
        mb(c[4]),
    );
}

/// What [`Shadow::copy_back`] does with a piece that differs from the
/// snapshot: `host` is the copy's bytes there, `old` the snapshot's. From
/// the first byte that differs to the last, title memory is read into
/// `title` (scratch, sized to that stretch) by `read` (the stretch's offset
/// in the piece, where to), the GPU's bytes are put in and `host` takes the
/// result. The stretch's offset in the piece and its length if that changed
/// title memory; none if nothing differs or title memory is not there.
/// `runs` takes the runs of the stretch (offsets into `title`, lengths)
/// whose bytes are the GPU's and differ from the title's as read: only
/// those are to be written, so a title write that lands between the read
/// and the write elsewhere in the stretch stays (upstream VIctory #2009).
/// `mask` is scratch.
pub(crate) fn back_piece(
    host: &mut [u8],
    old: &[u8],
    title: &mut Vec<u8>,
    mask: &mut Vec<u8>,
    runs: &mut Vec<(usize, usize)>,
    read: impl FnOnce(usize, &mut [u8]) -> bool,
) -> Option<(usize, usize)> {
    runs.clear();
    // From the first byte that differs to the last: title memory is read
    // and written there only (a shader that sets a few words of a piece
    // cost a read, a walk and a write of all 64 KiB of it).
    let first = first_difference(host, old)?;
    let last = last_difference(host, old).unwrap_or(first);
    let n = last + 1 - first;
    let (host, old) = (&mut host[first..=last], &old[first..=last]);
    title.clear();
    title.resize(n, 0);
    if !read(first, title) {
        return None;
    }
    // Title memory with the GPU's bytes put in; the copy takes the title's
    // bytes in turn.
    // Without a branch, so the loop runs many bytes at a time: the GPU's
    // byte where the copy's byte is not what it was before the submission
    // and the title left its byte as it was, else the title's. (With the
    // two searches above this was 44 ms a frame for 970 pieces.)
    // Where the shader and the title both changed a byte while the GPU ran,
    // the title's stays: the shader computed its byte from the copy's older
    // data (one cleared a bit of a record the title had already replaced,
    // and copying it back broke the title's object: an access violation
    // through 0xffffffff00000000; PalmVIDev e0b70476, VIctory f39c6c2).
    mask.clear();
    mask.resize(n, 0);
    let mut differs = 0u8;
    for (((t, h), o), m) in title.iter_mut().zip(host.iter_mut()).zip(old).zip(mask.iter_mut()) {
        let gpu = if (*h != *o) & (*t == *o) { 0xffu8 } else { 0 };
        let merged = (*t & !gpu) | (*h & gpu);
        *m = merged ^ *t;
        differs |= *m;
        *t = merged;
        *h = merged;
    }
    if differs == 0 {
        return None;
    }
    let mut i = 0;
    while i < n {
        while i < n && mask[i] == 0 {
            i += 1;
        }
        let start = i;
        while i < n && mask[i] != 0 {
            i += 1;
        }
        if i > start {
            runs.push((start, i - start));
        }
    }
    Some((first, n))
}

pub(crate) fn note_stale(why: usize) {
    STALE_WHY.store(why, Ordering::Relaxed);
}

/// [`STALE_WHY`] in words (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn stale_why() -> &'static str {
    const WHY: [&str; 4] = [
        "the memory is not watched",
        "the journal does not say what was written",
        "more changed runs than a submission sends up",
        "no snapshot",
    ];
    WHY[STALE_WHY.load(Ordering::Relaxed).min(3)]
}

/// [`MERGED`], taken.
pub(crate) fn merged_stats() -> [u64; 3] {
    [0, 1, 2].map(|i| MERGED[i].swap(0, Ordering::Relaxed))
}

/// The runs of bytes where `now` differs from `was` (of one length), as
/// (offset, bytes) in order: every differing byte is in a run and no equal
/// byte is.
pub(crate) fn changed_runs(now: &[u8], was: &[u8]) -> Vec<(usize, usize)> {
    let n = now.len().min(was.len());
    let mut runs = Vec::new();
    let mut i = 0;
    while i < n {
        // Equal bytes, many at a time while they last (a page looked at
        // under a flight's writes hardly ever differs at all).
        while i + 512 <= n && now[i..i + 512] == was[i..i + 512] {
            i += 512;
        }
        while i + 8 <= n && now[i..i + 8] == was[i..i + 8] {
            i += 8;
        }
        while i < n && now[i] == was[i] {
            i += 1;
        }
        if i >= n {
            break;
        }
        let first = i;
        while i < n && now[i] != was[i] {
            i += 1;
        }
        runs.push((first, i - first));
    }
    runs
}

/// Whether a refresh looks if what counts as written is only what a landing
/// put there, and then sends nothing of it up (`VICTORY_LAND_ECHO=0`: it copies
/// and sends it, as before).
///
/// What shaders wrote comes down, goes into title memory and into the CPU's
/// side of the copy alike. In memory the kernel watches that is a write like
/// any other (it cannot be told as the guards' blocks can, `crate::land`), and
/// the next refresh of it copied the pages and sent them up again: in the dorm
/// 14.4 MB a frame of one copy of 90 MB whose 263 pieces were all fetched and
/// all sent, 28 of 72 MB over the bus in all (run submit-2). Only pages a
/// landing was noted in are compared, 4 KiB at a time: a page that is not the
/// same goes up whole, as before, and so does every other.
pub(crate) fn land_echo() -> bool {
    crate::toggled!("VICTORY_LAND_ECHO")
}

/// Refresh known pages of a two-sided copy in 4 KiB blocks, including pages
/// written by the title rather than by a landing. First fills and copies
/// that preserve undeclared shader writes keep their regular paths.
/// Adapted from NotRexed's Mandy changes `6d0ba44f0` and `d920d850d` (GPL-3.0).
pub(crate) fn take_blocks() -> bool {
    crate::asked_for!("VICTORY_TAKE_BLOCKS")
}

pub(crate) fn log_take_blocks() {
    let [same, changed, ranges] = TAKE_BLOCKS.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
    if same != 0 || changed != 0 {
        tracing::info!(unchanged_bytes = same, changed_bytes = changed, ranges, "shadow block uploads");
    }
}

/// Whether a copy remembers more of the ranges it took whole than the last
/// one and the longest (`ranged`): a slot each in a small table of its own,
/// picked by the hash of the range's ends ([`memo_slot`]), so that a range
/// asked for again in the next submission, or the next frame, is known as
/// taken whole although other ranges of the copy were taken in between
/// (`VICTORY_RANGE_MEMO=0`: the two slots alone, as before).
///
/// Why: in the drive of 2026-11-30 (d.log) the frame line read "copies 23.3
/// ms 82.8 MB" a frame while the copies in the card's memory sent up only
/// 17.0 MB a frame of what was copied: some 60 MB a frame were read from
/// title memory (through the soft views' pages, "326487 reads of the GPU
/// side served from the pages (17239 MB)" in 10 s, 1.7 GB/s), compared, and
/// found as they were. The refreshes were 10,687 a frame in 33 flushes,
/// 8,959 known to copy nothing and 1,727 that copied, some 48 KB each. That
/// is what a page of 64 KiB that no refresh holds whole does: `copied`
/// notes a page only when a refresh holds all of it (a page held in part
/// "stays stale for the rest"), so a page of one of the title's big buffers
/// (the 174 MB heap, the vertex and constant pools) whose draws each read a
/// few KB of it is never noted, stays at 0 in `copied`, and `taken == 0`
/// copies it again at every refresh, written or not, unless the range is
/// one of the two `ranged` slots. With hundreds of ranges of a copy in a
/// submission those two slots are taken by others long before the same
/// range is asked for again by the next submission (19 a frame here): each
/// such range was read again at every one, the same bytes up to 19 times a
/// frame.
///
/// The memo says what the slots say, with the same proof: the range was
/// taken whole after that asking, and a page of it written since (an
/// asking's note above it) is copied again as before. Nothing takes a
/// copy's notes back (`copied` is only ever raised), so a note that lives
/// long is as good as one that lives short; a slot taken by another range
/// only forgets, which copies as before. Its slot is read and written under
/// `ranged`'s lock and SeqLock, three words more for each look.
pub(crate) fn range_memo() -> bool {
    crate::toggled!("VICTORY_RANGE_MEMO")
}
