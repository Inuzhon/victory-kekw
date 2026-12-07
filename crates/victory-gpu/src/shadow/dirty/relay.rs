use super::*;

impl Shadow {
/// Offsets `[from, to)` of the copy are compared with the snapshot: for
/// the frame line's counts.
pub(crate) fn compared(&self, from: usize, to: usize) {
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::BackCompared, (to - from) as u64);
    let (bytes, ranges) = if self.window { (2, 5) } else { (3, 6) };
    BACK_CLASS[bytes].fetch_add((to - from) as u64, Ordering::Relaxed);
    BACK_CLASS[ranges].fetch_add(1, Ordering::Relaxed);
    if !self.window && self.len >= 1 << 20 {
        BACK_CLASS[4].fetch_add((to - from) as u64, Ordering::Relaxed);
    }
}

/// [`relay`]: the declared range `[address, address + len)` of a copy
/// in the PC's memory is about to be looked through
/// (`crate::shadow::find_all`) by the thread that settles: counted as
/// [`Shadow::copy_back_with`] counts it.
pub(crate) fn relay_compared(&self, address: usize, len: usize) {
    let (from, to) = self.inside(address, len);
    self.compared(from, to);
}

/// [`relay`], for a copy in the PC's memory: offsets `[at, at + n)`
/// are a 64 KiB piece of a declared range that differed from the
/// snapshot when it was looked through. What the card wrote there
/// since the snapshot was last brought up goes into title memory, from
/// the first to the last such byte, and into the snapshot, so that the
/// next flight's merge finds only what the card writes from now on.
/// The copy is read once and never written: a later flight's shaders
/// may be writing it at this moment. Under the snapshot's lock, which
/// [`Shadow::merge_under_writes`] holds while it reads title memory
/// and puts the title's bytes into the copy and the snapshot: the two
/// never see each other half done. `now` and `title` are scratch
/// memory. Returns the bytes written to title memory.
pub(crate) fn relay_merge(&self, at: usize, n: usize, now: &mut Vec<u8>, title: &mut Vec<u8>) -> usize {
    let start = self.start as usize;
    if self.card.is_some() || n == 0 || at + n > self.len as usize {
        return 0;
    }
    let mut snapshot = self.before.lock().unwrap_or_else(|e| e.into_inner());
    let Some(before) = snapshot.as_mut() else {
        return 0;
    };
    now.clear();
    now.reserve(n);
    // SAFETY: inside the copy's mapping (checked above), read into
    // room just reserved; the card may write the mapping meanwhile, and
    // each byte read is one it held at some moment.
    unsafe {
        self.read_copy(at, now.as_mut_ptr(), n);
        now.set_len(n);
    }
    // SAFETY: the snapshot's allocation holds the copy's length
    // (`writing`), and these offsets are in a range declared and not
    // done with, whose bytes it holds; nothing else touches them
    // without the lock held here.
    let held = unsafe { std::slice::from_raw_parts_mut(before.as_mut_ptr().add(at), n) };
    let Some(first) = first_difference(now, held) else {
        return 0;
    };
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::BackDiffer, 1);
    let last = last_difference(now, held).unwrap_or(first);
    let (at, n) = (at + first, last + 1 - first);
    let (now, held) = (&now[first..=last], &mut held[first..=last]);
    title.clear();
    title.resize(n, 0);
    // Title memory not there: looked at again when the next flight
    // that declared the range lands (the snapshot stays as it is).
    if !crate::host::read_into((start + at) as *const u8, title) {
        return 0;
    }
    let was = title.clone();
    if !merge_piece(now, held, title) {
        return 0;
    }
    let put = put_changed(start + at, &was, title);
    if put > 0 {
        self.check_gpu_ro_merge(start + at, n, "relay_merge");
    }
    put
}

/// The 64 KiB pieces (cut at multiples of 64 KiB of title memory) of
/// `[from, to)` of the copy that differ from `before` (the bytes from
/// `from` on), as (offset, bytes) in order; compared on several threads
/// when the range is big.
pub(crate) fn differing(&self, from: usize, to: usize, before: &[u8]) -> Vec<(usize, usize)> {
    let start = self.start as usize;
    let scan = |a: usize, b: usize| -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        let mut at = a;
        while at < b {
            let n = (PIECE - (start + at) % PIECE).min(b - at);
            // SAFETY: inside the mapping, which nothing writes while a
            // submission's results are compared.
            let host = unsafe { std::slice::from_raw_parts(self.held_at(at), n) };
            if host != &before[at - from..at - from + n] {
                found.push((at, n));
            }
            at += n;
        }
        found
    };
    const PER_THREAD: usize = 16 << 20;
    let threads = ((to - from) / PER_THREAD).clamp(1, 8);
    if threads == 1 {
        return scan(from, to);
    }
    // Cut on piece boundaries, so that every thread sees whole pieces.
    let cut = |i: usize| {
        if i == threads {
            return to;
        }
        let at = from + (to - from) / threads * i;
        scan_boundary(start, from, at)
    };
    let scan = &scan;
    std::thread::scope(|s| {
        let parts: Vec<_> = (0..threads)
            .map(|i| {
                let (a, b) = (cut(i), cut(i + 1));
                s.spawn(move || scan(a, b))
            })
            .collect();
        parts
            .into_iter()
            .flat_map(|part| match part.join() {
                Ok(found) => found,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    })
}

/// After [`Shadow::copy_back`] of a submission's ranges: every submitted
/// step that declared one of `ranges` (`(address, end)`, as declared) is
/// done with it (one submission runs at a time), and the snapshot with
/// the last range.
///
/// With [`relay`] several submissions may hold a range: `ranges` are
/// those of one of them (each once), and a range is done with when the
/// last submission that declared it is ([`Flights`]).
pub(crate) fn copy_back_done(&self, ranges: &[(usize, usize)]) {
    #[cfg(feature = "diagnostics")]
    crate::facewatch::landed(self.face_side(), ranges);
    if self.place.is_some() {
        return;
    }
    let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
    if relay() {
        let free = self.flights.lock().unwrap_or_else(|e| e.into_inner()).done(ranges);
        pending.retain(|r| free.binary_search(r).is_err());
    } else {
        pending.retain(|r| !ranges.contains(r));
    }
    self.has_pending.store(!pending.is_empty(), Ordering::Release);
    if !pending.is_empty() || self.card.is_some() {
        return;
    }
    if keeps() {
        // Kept for the next submission, if it is worth it (a megabyte
        // or more) and there is room.
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if !kept.1 && self.len >= 1 << 20 {
            if KEPT_BYTES.fetch_add(self.len, Ordering::Relaxed) + self.len <= kept_most() {
                kept.1 = true;
            } else {
                KEPT_BYTES.fetch_sub(self.len, Ordering::Relaxed);
            }
        }
        if kept.1 {
            return;
        }
        // Given back: nothing of it is current next time. (The lock
        // on the pieces ends here: `copy_back` takes it while it holds
        // the snapshot's.)
        kept.0.clear();
    }
    if let Some(bytes) = self.before.lock().unwrap_or_else(|e| e.into_inner()).take() {
        give_back(bytes);
    }
}

/// The 64 KiB pieces (cut at multiples of 64 KiB of title memory, as
/// [`Shadow::differing`] cuts them) that hold offsets `[from, to)` of
/// the copy; `from < to`.
pub(crate) fn pieces(&self, from: usize, to: usize) -> std::ops::Range<usize> {
    pieces_of(self.start as usize, from, to)
}

/// The offsets in the copy that piece `piece` holds.
pub(crate) fn piece(&self, piece: usize) -> (usize, usize) {
    piece_at(self.start as usize, self.len as usize, piece)
}

/// The copy's bytes at offsets `[from, to)` change: a kept snapshot is
/// not current there any more.
pub(crate) fn changed(&self, from: usize, to: usize) {
    if !keeps() || from >= to {
        return;
    }
    let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
    if kept.0.is_empty() {
        return;
    }
    for piece in self.pieces(from, to) {
        kept.0[piece] = false;
    }
}

pub(crate) fn changed_runs(&self, runs: impl IntoIterator<Item = (usize, usize)>) {
    if !keeps() {
        return;
    }
    let mut runs = runs.into_iter().filter(|r| r.0 < r.1).peekable();
    if runs.peek().is_none() {
        return;
    }
    let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
    if kept.0.is_empty() {
        return;
    }
    for (from, to) in runs {
        for piece in self.pieces(from, to) {
            kept.0[piece] = false;
        }
    }
}
}
