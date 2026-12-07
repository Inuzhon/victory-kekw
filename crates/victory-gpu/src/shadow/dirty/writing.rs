use super::*;

impl Shadow {
/// At submission, after the range's refresh: a submitted list's shaders
/// write this range. Its bytes are kept to tell later what the GPU wrote:
/// one snapshot per copy and submission, each byte taken once, when the
/// first range holding it is declared (the world declares overlapping
/// views of its 174 MB heap dozens of times, from different offsets: a
/// snapshot grown to cover each was copied whole every time), in reused
/// memory (fresh snapshots cost ~2.3 million page faults per world
/// frame).
pub(crate) fn writing(&self, address: usize, len: usize) {
    if self.place.is_some() {
        return;
    }
    let range = (address, address + len);
    let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
    // With the copy-back on its own thread: counted for this submission
    // (once), whether or not an earlier one still holds the range.
    if relay() {
        self.flights.lock().unwrap_or_else(|e| e.into_inner()).declare(range, PREPARED.load(Ordering::Relaxed));
    }
    // Dispatches declare the same ranges thousands of times.
    if pending.contains(&range) {
        return;
    }
    // In the card's memory: no snapshot. What shaders wrote is found on
    // the card (`Host::card_before` reads the declared ranges from the
    // lists).
    if self.card.is_some() {
        pending.push(range);
        self.has_pending.store(true, Ordering::Release);
        return;
    }
    self.back_tiled_write(address, len);
    // The parts no declared range holds yet: their bytes are taken now,
    // just after the range's refresh (a part declared earlier has not
    // been refreshed since, and keeps the bytes taken then).
    let mut parts = vec![self.inside(address, len)];
    for &(a, e) in pending.iter() {
        let (a, e) = self.inside(a, e - a);
        let mut rest = Vec::with_capacity(parts.len() + 1);
        for (from, to) in parts {
            if e <= from || a >= to {
                rest.push((from, to));
                continue;
            }
            if from < a {
                rest.push((from, a));
            }
            if e < to {
                rest.push((e, to));
            }
        }
        parts = rest;
    }
    pending.push(range);
    self.has_pending.store(true, Ordering::Release);
    let taken: usize = parts.iter().map(|&(from, to)| to.saturating_sub(from)).sum();
    BACK_CLASS[usize::from(!self.window)].fetch_add(taken as u64, Ordering::Relaxed);
    let total = self.len as usize;
    let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
    let snapshot = before.get_or_insert_with(|| pooled(total));
    if keeps() {
        // Piece by piece, and only the pieces not known current. A
        // piece the part holds whole is current from now on; of a
        // piece it holds partly only the part's bytes are taken, as
        // without the switch, and it is taken again next time (the
        // rest of it may belong to a range declared earlier, whose
        // bytes stay as they were taken).
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if kept.0.is_empty() {
            kept.0 = vec![false; self.pieces(0, total.max(1)).end];
        }
        for (from, to) in parts {
            if from >= to {
                continue;
            }
            for piece in self.pieces(from, to) {
                if kept.0[piece] {
                    continue;
                }
                let (lo, hi) = self.piece(piece);
                let whole = from <= lo && hi <= to;
                let (lo, hi) = (lo.max(from), hi.min(to));
                // SAFETY: as below; `hi <= total`.
                unsafe {
                    self.read_copy(lo, snapshot.as_mut_ptr().add(lo), hi - lo);
                }
                kept.0[piece] = whole;
            }
        }
        return;
    }
    if wide_back() {
        // Noted, and taken with the submission's other snapshots when
        // its refreshes are done (`take_snapshots`): the range is
        // declared from here on, so nothing changes its bytes before
        // then. The snapshot's memory stays where it is until the
        // range is done with (`copy_back_done`).
        let mut snaps = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = snapshot.as_mut_ptr() as usize;
        for (from, to) in parts.into_iter().filter(|&(from, to)| from < to) {
            if self.tiled.is_some() {
                for_pieces_of(from, to, |a, b| snaps.push((self.held_at(a) as usize, snapshot + a, b - a)));
            } else {
                snaps.push((self.data as usize + from, snapshot + from, to - from));
            }
        }
        return;
    }
    for (from, to) in parts {
        if from < to {
            // SAFETY: the copy's mapping and the snapshot's allocation
            // (`pooled`) both hold `total` bytes, and `to <= total`.
            unsafe {
                let out = snapshot.as_mut_ptr().add(from);
                if self.tiled.is_some() {
                    self.read_copy(from, out, to - from);
                } else {
                    copy_wide(self.data.add(from), out, to - from);
                }
            }
        }
    }
}

/// After the submission ran: copies the bytes its shaders wrote back
/// into title memory (unmapped pages left alone), and only those: the
/// title's threads write the same buffers while the GPU runs (its
/// command memory shares the big GPU heap with what shaders write), and
/// putting back the copy's older bytes there broke the title's own
/// records (a fence list read as -1, title+0x4e9b54a). Returns the bytes
/// written. The range must lie in ranges declared with
/// [`Shadow::writing`] and not yet done: `Host::execute` passes the
/// union of a submission's ranges, each byte once, then calls
/// [`Shadow::copy_back_done`].
pub(crate) fn copy_back(&self, address: usize, len: usize) -> usize {
    self.copy_back_with(address, len, None)
}

/// Verification mode (`VICTORY_GPU_RO_CHECK=1`): warns if any GPU-to-title
/// copy-back/merge writes changed bytes inside a GPU-read-only region.
/// Covers card and non-card copies, compared and uncompared ranges, and
/// both relay and synchronous paths.
pub(crate) fn check_gpu_ro_merge(&self, title_at: usize, len: usize, path: &'static str) {
    if !gpu_ro_check() || len == 0 {
        return;
    }
    let at = title_at as u64;
    let len = len as u64;
    if overlaps_gpu_readonly(at, len) {
        static WARNED: AtomicU64 = AtomicU64::new(0);
        let n = WARNED.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 16 || n.is_power_of_two() {
            tracing::warn!(
                hit = n,
                path,
                range = format_args!("{at:#x}..{:#x}", at + len),
                shadow = format_args!("{:#x}+{:#x}", self.start, self.len),
                card = self.card.is_some(),
                "VICTORY_GPU_RO_CHECK: GPU write merged into a GPU-read-only region"
            );
        }
    }
}

/// [`Shadow::copy_back`]; `found`, if given, is the pieces of the range
/// that differ from the snapshot, found beforehand ([`find_all`]).
pub(crate) fn copy_back_with(&self, address: usize, len: usize, found: Option<Vec<(usize, usize)>>) -> usize {
    if self.place.is_some() {
        return 0;
    }
    let snapshot = self.before.lock().unwrap_or_else(|e| e.into_inner());
    let mut written = 0;
    let (from, to) = self.inside(address, len);
    let start = self.start as usize;
    self.compared(from, to);
    if let Some(before) = &*snapshot
        && from < to
    {
        // SAFETY: `writing` set the snapshot's bytes of every declared
        // range, at the copy's offsets.
        let before = unsafe { std::slice::from_raw_parts(before.as_ptr().add(from), to - from) };
        // By 64 KiB piece: the copy compared with its bytes before the
        // submission (on several threads: gigabytes a frame, bound by
        // memory speed), title memory read only where the GPU wrote.
        #[cfg(feature = "diagnostics")]
        let scanning = std::time::Instant::now();
        let differing = match found {
            Some(found) => found,
            None => self.differing(from, to, before),
        };
        #[cfg(feature = "diagnostics")]
        let syncing = {
            use crate::copystat::{C, add};
            add(C::BackScanUs, scanning.elapsed().as_micros() as u64);
            add(C::BackDiffer, differing.len() as u64);
            std::time::Instant::now()
        };
        // Where the copy changes (the GPU wrote, and below the title's
        // bytes come in), a kept snapshot is no longer current.
        for &(at, n) in &differing {
            self.changed(at, at + n);
        }
        // Sized to each stretch read (`back_piece`): a zeroed 64 KiB per
        // range, most of whose ranges differ nowhere, was most of the
        // work for small ranges.
        let (mut title, mut mask, mut runs) = (Vec::new(), Vec::new(), Vec::new());
        for (at, n) in differing {
            let Some(data) = self.cpu_at(at) else { continue };
            // SAFETY: inside the mapping; only the submitting thread
            // writes it. A piece fits in one page of a tiled copy.
            let host = unsafe { std::slice::from_raw_parts_mut(data, n) };
            let old = &before[at - from..at - from + n];
            let read = |first: usize, title: &mut [u8]| crate::host::read_into((start + at + first) as *const u8, title);
            let Some((first, n)) = back_piece(host, old, &mut title, &mut mask, &mut runs, read) else {
                continue;
            };
            // Title memory as read, beside it with the card's bytes put
            // in: only the dwords that differ are written.
            let was: Vec<u8> = title.iter().zip(&mask).map(|(now, changed)| now ^ changed).collect();
            if !runs.is_empty() {
                let put = put_changed(start + at + first, &was[..n], &title[..n]);
                if put > 0 {
                    self.check_gpu_ro_merge(start + at + first, n, "copy_back");
                }
                written += put;
            }
        }
        // Our write shows as a title write at the copy's next refresh,
        // which copies those pages once more (some dozens of MB a
        // frame). Asking about the whole range here, to note them
        // current, cost more: 19-31 askings a frame over 110-174 MB of
        // view memory, each a walk of its guards.
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackSyncUs, syncing.elapsed().as_micros() as u64);
    }
    written
}
}
