use super::*;

impl Shadow {
/// Whether shaders of a submission not yet copied back may be writing
/// the copy.
pub(crate) fn writes_pending(&self) -> bool {
    self.has_pending.load(Ordering::Acquire)
}

/// Whether one of those submissions may be writing in title memory
/// `[from, to)`.
pub(crate) fn writes_pending_in(&self, from: usize, to: usize) -> bool {
    self.has_pending.load(Ordering::Acquire)
        && self.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, e)| a < to && e > from)
}

/// Whether [`Shadow::update`] of `[address, address + len)` would leave
/// title bytes behind: a range shaders may be writing holds a page the
/// title wrote since the copy last took it. The answer comes from the
/// write-watch journal alone, as the submission's one asking left it
/// (`crate::watch::asked`); where the journal cannot say (memory not
/// write-watched, a range not asked about) it is yes. A page the copy
/// never took whole counts as written if the title ever wrote it.
///
/// For submissions sent to the card without a wait
/// (`crate::host::late`): the ranges are those of flights in the air,
/// which are then settled before this refresh.
pub(crate) fn stale_under_writes(&self, address: usize, len: usize) -> bool {
    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
    let (from, to) = (address.max(start), (address + len).min(end));
    if from >= to {
        return false;
    }
    let busy: Vec<(usize, usize)> = self
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|&&(a, e)| a < to && e > from)
        .map(|&(a, e)| (a.max(from), e.min(to)))
        .collect();
    if busy.is_empty() {
        return false;
    }
    if self.watched.load(Ordering::Relaxed) == NOT_WATCHED {
        return true;
    }
    let base = start / PAGE;
    let _lock = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
    busy.into_iter().any(|(a, e)| match crate::watch::asked(a, e) {
        Some((_, written)) => !stale_pages_in_atomic(base, &self.copied, a, e, &written).is_empty(),
        None => true,
    })
}

/// Where [`Shadow::stale_under_writes`] says yes: puts the bytes the
/// title changed into the copy, in the ranges shaders may be writing,
/// and only those bytes, so that what the shaders write beside them
/// stays (`crate::host::late_exact`). For each page of such a range
/// that the title wrote since the copy last took it, title memory as
/// it is now is compared with what the copy held when the range was
/// given to the shaders: the copy's CPU side for a copy in the card's
/// memory (the changed runs go up before the next submission, each a
/// copy of its own bytes, `runs_left` of them at most), the snapshot
/// for the others (the changed bytes go into the copy and into the
/// snapshot, so the compare after the card ran takes them for the
/// title's and not the shaders').
///
/// Whether the caller must still settle the flights: the journal
/// cannot say what was written, a snapshot is missing, or `runs_left`
/// ran out. Pages done before that stay done.
pub(crate) fn merge_under_writes(&self, address: usize, len: usize, runs_left: &mut usize) -> bool {
    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
    let (from, to) = (address.max(start), (address + len).min(end));
    if from >= to {
        return false;
    }
    let busy: Vec<(usize, usize)> = self
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|&&(a, e)| a < to && e > from)
        .map(|&(a, e)| (a.max(from), e.min(to)))
        .collect();
    if busy.is_empty() {
        return false;
    }
    if self.watched.load(Ordering::Relaxed) == NOT_WATCHED {
        note_stale(0);
        return true;
    }
    // The declared ranges overlap (views of the title's whole heap from
    // dozens of offsets): as one range each page is asked about and
    // compared once. Every byte of it is in a declared range, and of a
    // copy in the PC's memory in the snapshot.
    let busy = if crate::watch::light() { joined(busy) } else { busy };
    let base = start / PAGE;
    for (a, e) in busy {
        // As the refresh itself asks (`update_free`): the journal if
        // the submission's asking covered the range, else the kernel,
        // else the guards. The journal alone said nothing for copies
        // of view memory, which is guarded and not write-watched, and
        // those were all of run 99's cases: the flights were settled
        // 4-5 times a frame for "0 pages looked at".
        let Some((now, written)) = crate::watch::writes(a, e, true) else {
            note_stale(1);
            return true;
        };
        let stale: Vec<usize> = {
            let _lock = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
            stale_pages_in_atomic(base, &self.copied, a, e, &written)
        };
        if stale.is_empty() {
            continue;
        }
        // A GPU landing through another physical view is not a title
        // store. Sending it under this copy's pending writes can replace
        // newer GPU results with the older alias's output (skinned beard
        // positions replaced by an index buffer, RTX 3060, 2026-12-03).
        // Land this owner's flights first, then ask about memory again.
        if crate::toggled!("VICTORY_ALIAS_LAND_WAIT") && stale.iter().any(|&page| {
            let taken = self.copied[page - base].load(Ordering::Acquire);
            crate::watch::foreign_gpu_landing(page, taken)
        }) {
            note_stale(1);
            return true;
        }
        // The lock of the copy's reference (the snapshot, or the
        // CPU's side of a copy in the card's memory), from before
        // title memory is read until the title's bytes are in: with
        // the copy-back on its own thread ([`relay`]) that thread
        // puts what the card wrote into title memory and into the
        // reference under the same lock, and a page read before
        // such a merge and compared after it would take the card's
        // bytes for the title's.
        let merging = self.merge_write_pages(a / PAGE, e.div_ceil(PAGE));
        let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let held = if self.card.is_some() {
            self.data as usize
        } else {
            before.as_mut().map_or(0, |snapshot| snapshot.as_mut_ptr() as usize)
        };
        if held == 0 {
            note_stale(3);
            return true;
        }
        // A page's part in the range, compared and put in: the runs it
        // changed; unread if the page is not there (left as it is, and
        // looked at again next time), or over if it had too many.
        enum PageMerge {
            Unread,
            Over,
            Merged(Vec<(usize, usize)>, u64),
        }
        struct UnderSlots(Vec<std::cell::UnsafeCell<PageMerge>>);
        // SAFETY: each worker writes exclusively to its own index `i`.
        unsafe impl Sync for UnderSlots {}
        impl UnderSlots {
            unsafe fn write(&self, index: usize, value: PageMerge) {
                // SAFETY: caller guarantees exclusive access to `index`.
                unsafe { *self.0[index].get() = value };
            }
        }
        let left = std::sync::atomic::AtomicI64::new(*runs_left as i64);
        let over = std::sync::atomic::AtomicBool::new(false);
        let done = UnderSlots((0..stale.len()).map(|_| std::cell::UnsafeCell::new(PageMerge::Unread)).collect());
        let page_of = |i: usize| -> (usize, usize) { ((stale[i] * PAGE).max(a), ((stale[i] + 1) * PAGE).min(e)) };
        let one = |i: usize| {
            let (lo, hi) = page_of(i);
            if lo < hi && !over.load(Ordering::Relaxed) {
                // SAFETY: the reference holds the copy's bytes at the
                // copy's offsets, and these are in a declared range; the
                // locks held above keep out what else writes them, and
                // no two pages are the same.
                let outcome = match unsafe { self.merge_page_under_writes(lo, hi - lo, held as *mut u8, &left) } {
                    Ok(Some((runs, bytes))) => PageMerge::Merged(runs, bytes),
                    Ok(None) => PageMerge::Unread,
                    Err(()) => {
                        over.store(true, Ordering::Relaxed);
                        PageMerge::Over
                    }
                };
                // SAFETY: index `i` is written exclusively by this worker.
                unsafe { done.write(i, outcome) };
            }
        };
        // (Not on the threads of `wide`: the thread that waits there
        // takes whatever work comes, and a landing's takes the lock.)
        if stale.len() > 2 && under_wide() {
            crate::land::each_under(stale.len(), &one);
        } else {
            (0..stale.len()).for_each(one);
        }
        *runs_left = left.into_inner().max(0) as usize;
        let done: Vec<PageMerge> = done.0.into_iter().map(std::cell::UnsafeCell::into_inner).collect();
        let mut total_runs = 0usize;
        for entry in &done {
            if let PageMerge::Merged(runs, _) = entry {
                total_runs += runs.len();
            }
        }
        if total_runs > 0
            && let Some(card) = &self.card
        {
            let mut dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
            dirty.reserve(total_runs);
            for (i, entry) in done.iter().enumerate() {
                let PageMerge::Merged(runs, _) = entry else {
                    continue;
                };
                if runs.is_empty() {
                    continue;
                }
                let lo = (stale[i] * PAGE).max(a);
                let base_off = lo - start;
                push_dirty_runs(&mut dirty, runs.iter().map(|&(r, m)| (base_off + r, base_off + r + m)));
            }
            // (Under the lock: what takes the list sees it or finds it set.)
            if !card.touched.swap(true, Ordering::AcqRel)
                && let Some(me) = card.me.get()
            {
                TOUCHED.lock().unwrap_or_else(|e| e.into_inner()).push(me.clone());
            }
        }
        drop(before);
        drop(merging);
        let mut pages_read = 0u64;
        let mut total_bytes = 0u64;
        {
            let _lock = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
            for (i, entry) in done.iter().enumerate() {
                match entry {
                    PageMerge::Unread => continue,
                    PageMerge::Over => {
                        pages_read += 1;
                        continue;
                    }
                    PageMerge::Merged(_, bytes) => {
                        pages_read += 1;
                        total_bytes += *bytes;
                    }
                }
                let (lo, hi) = ((stale[i] * PAGE).max(a), ((stale[i] + 1) * PAGE).min(e));
                // Taken, if the range holds all of the page that is in the
                // copy; else the rest of it is the refresh's, which notes
                // only whole pages, and the page is looked at again.
                if lo < hi
                    && (stale[i] * PAGE).max(start) >= a
                    && ((stale[i] + 1) * PAGE).min(end) <= e
                    && let Some(at) = self.copied.get(stale[i] - base)
                {
                    at.store(now, Ordering::Release);
                }
            }
        }
        if pages_read > 0 {
            MERGED[0].fetch_add(pages_read, Ordering::Relaxed);
        }
        if total_runs > 0 {
            MERGED[1].fetch_add(total_runs as u64, Ordering::Relaxed);
        }
        if total_bytes > 0 {
            MERGED[2].fetch_add(total_bytes, Ordering::Relaxed);
        }
        drop(done);
        if over.into_inner() {
            note_stale(2);
            return true;
        }
    }
    false
}

/// Of [`Shadow::merge_under_writes`]: title memory `[lo, lo + n)`, in one
/// page, compared with the reference, which begins at `held`, and put in.
/// The runs that changed and their total bytes, none if it cannot be read,
/// and an error if there were more to copy one by one than `left`.
///
/// # Safety
/// The reference holds the copy's length, and nothing else writes these
/// bytes of it during the call.
pub(crate) unsafe fn merge_page_under_writes(
    &self,
    lo: usize,
    n: usize,
    held: *mut u8,
    left: &std::sync::atomic::AtomicI64,
) -> Result<Option<(Vec<(usize, usize)>, u64)>, ()> {
    thread_local! {
        static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    TITLE.with_borrow_mut(|title| {
        title.resize(PAGE, 0);
        let title = &mut title[..n];
        if !crate::host::read_into(lo as *const u8, title) {
            return Ok(None);
        }
        let at = lo - self.start as usize;
        // SAFETY: the caller's.
        let held = unsafe { std::slice::from_raw_parts_mut(held.add(at), n) };
        if self.card.is_some() {
            // Whole words go up as pairs, all of them in one
            // dispatch: only what is a copy of its own counts.
            let words_under = crate::host::words_under();
            let runs = if words_under { word_runs(lo, title, held) } else { changed_runs(title, held) };
            let copies = if words_under {
                runs.iter().filter(|&&(r, m)| !crate::host::goes_as_words(at + r, m)).count() as i64
            } else {
                runs.len() as i64
            };
            if copies > 0 && left.fetch_sub(copies, Ordering::Relaxed) < copies {
                return Err(());
            }
            let was = (!runs.is_empty() && crate::host::upcheck::on()).then(|| held.to_vec());
            let mut bytes = 0u64;
            for &(r, m) in &runs {
                held[r..r + m].copy_from_slice(&title[r..r + m]);
                bytes += m as u64;
            }
            if let Some(was) = was {
                crate::host::upcheck::note(self.id, at, &was, held);
            }
            return Ok(Some((runs, bytes)));
        }
        let runs = changed_runs(title, held);
        let mut bytes = 0u64;
        let copy = self.tiled.as_ref().map_or_else(|| self.data.wrapping_add(at), |tiled| tiled.ensure_at(&self.buffer, at));
        for &(r, m) in &runs {
            // SAFETY: inside the copy's mapping. The card may be
            // writing the copy beside these bytes; they are
            // written here and nothing around them.
            unsafe { std::ptr::copy_nonoverlapping(title.as_ptr().add(r), copy.add(r), m) };
            held[r..r + m].copy_from_slice(&title[r..r + m]);
            bytes += m as u64;
        }
        Ok(Some((runs, bytes)))
    })
}
}
