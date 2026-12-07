use super::*;

impl Shadow {
pub(super) fn graphics_copy(start: u64, len: u64) -> Option<Arc<Shadow>> {
    let buffer = card_room_for(len)?;
    let Some((staging, data)) = CardCpu::allocate(len) else {
        CARD_BYTES[0].fetch_sub(len, Ordering::Relaxed);
        return None;
    };
    crate::host::name(&buffer, || "shared title graphics heap".into());
    // SAFETY: this is a live D3D12 buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    let mut copy = Self::new(buffer, data, gpu, start, len);
    copy.heap_feed = true;
    copy.card = Some(Card {
        staging,
        before: std::sync::OnceLock::new(),
        before_lock: Mutex::new(()),
        dirty: Mutex::default(),
        sent: Mutex::default(),
        touched: Default::default(),
        me: std::sync::OnceLock::new(),
        size: len,
        counted: Some(&CARD_BYTES[0]),
    });
    let copy = Arc::new(copy);
    carded(&copy);
    Some(copy)
}

/// `[address, address + len)` cut to the buffer, as offsets in the copy.
pub(super) fn inside(&self, address: usize, len: usize) -> (usize, usize) {
    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
    let from = address.clamp(start, end);
    (from - start, (address + len).clamp(from, end) - start)
}

/// Acquires shared locks on every [`MERGE_STRIPES`] bucket covering
/// title pages `[first_page, last_page)`, in strictly ascending stripe order.
pub(super) fn merge_read_pages(&self, first_page: usize, last_page: usize) -> Vec<std::sync::RwLockReadGuard<'_, ()>> {
    let mut mask = merge_mask(first_page, last_page);
    let mut guards = Vec::with_capacity(mask.count_ones() as usize);
    while mask != 0 {
        let idx = mask.trailing_zeros() as usize;
        guards.push(self.merging[idx].read().unwrap_or_else(|e| e.into_inner()));
        mask &= mask - 1;
    }
    guards
}

/// Acquires exclusive locks on every [`MERGE_STRIPES`] bucket covering
/// title pages `[first_page, last_page)`, in strictly ascending stripe order.
pub(super) fn merge_write_pages(&self, first_page: usize, last_page: usize) -> Vec<std::sync::RwLockWriteGuard<'_, ()>> {
    let mut mask = merge_mask(first_page, last_page);
    let mut guards = Vec::with_capacity(mask.count_ones() as usize);
    while mask != 0 {
        let idx = mask.trailing_zeros() as usize;
        guards.push(self.merging[idx].write().unwrap_or_else(|e| e.into_inner()));
        mask &= mask - 1;
    }
    guards
}

/// Shaders of `list` may write `[address, address + len)` of the copy
/// (unordered access): after the list's submission has run, the range
/// is copied back into title memory, where the title reads it; until
/// then no refresh copies title memory over it. Call after the
/// [`Shadow::refresh`] that gives the shaders the title's data.
///
/// shortcut: what shaders wrote is found by keeping the range's bytes
/// before the submission (a copy per declared range and submission);
/// a GPU-side dirty mask would save that if big ranges make it slow.
pub(crate) fn gpu_writes(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
    crate::streamed::invalidate(address as usize, len as usize);
    // A slot made before a longer window took the place of this one's
    // window may be what the shaders write through.
    self.forward(address, len, |before, address, len| before.gpu_writes(list, address, len));
    #[cfg(feature = "diagnostics")]
    crate::facewatch::wrote(self.face_side(), address, len);
    // In place the shaders write title memory itself: no snapshot, no
    // compare, nothing to copy back, and no wait on its account.
    // shortcut: another host copy of the same bytes (a title buffer
    // inside this one with a copy of its own, a texture in it) is not
    // told: the card's writes are not seen by write watching.
    if self.place.is_some() {
        list.note_batch_write(address, len);
        // In place the shaders write title memory itself: no snapshot, no compare and nothing
        // to copy back. The range is still declared, so the copy machinery and the late waits
        // know a flight may write these title bytes: a CPU step that reads them (a refresh of
        // an overlapping copy, a fill of upload memory, a buffer copy) then waits for the
        // flight instead of reading ahead of the GPU's writes.
        // shortcut (pre-existing, not placement's): a host copy of the same bytes that a
        // shader writes through a *different* copy is not told: the card's writes are not
        // seen by write watching.
        self.written.store(true, Ordering::Relaxed);
        let len = len.min(self.left(address));
        list.defer_gpu_write(self, address as usize, len as usize);
        return;
    }
    // Only the WC size exclusion is waived for the diagnosed output.
    // Class exclusions and directly mapped copies retain their rules.
    let wc_cutoff = wc_no_back_cutoff().filter(|_| !self.needs_skin_writeback());
    // `VICTORY_UNIFIED_BACK`: the memory class of each piece decides.
    if unified_back().is_some() {
        self.written.store(true, Ordering::Relaxed);
        let wc_left = if wc_pieces_any() {
            wc_cutoff.is_some_and(|min| self.len >= min) || self.mapped && !self.window
        } else {
            (self.card.is_some() && wc_cutoff.is_some_and(|min| self.len >= min)
                || self.mapped && !self.window)
                && (wc_pieces() || self.write_combined())
        };
        if wc_left {
            self.back_tiled_write(address as usize, len.min(self.left(address)) as usize);
        }
        for (a, b) in unified_pieces(address, len.min(self.left(address)), false, wc_left, Some(self)) {
            list.defer_gpu_write(self, a as usize, (b - a) as usize);
        }
        return;
    }
    // Write-combined title memory, which the title's CPU does not read
    // (`VICTORY_WC_NO_BACK`, and always for `VICTORY_WC_BAR`'s copies,
    // which the CPU would read through the bus): what shaders write stays
    // on the card.
    if (self.card.is_some() && wc_cutoff.is_some_and(|min| self.len >= min)
        || wc_no_back_pc() && self.card.is_none() && !self.mapped && wc_cutoff.is_some_and(|min| self.len >= min)
        || self.mapped && !self.window)
        && self.write_combined()
    {
        let clamped = len.min(self.left(address));
        self.back_tiled_write(address as usize, clamped as usize);
        list.note_batch_write(address, clamped);
        self.written.store(true, Ordering::Relaxed);
        WC_LEFT.fetch_add(clamped, Ordering::Relaxed);
        if unified_stats() {
            unified_pieces(address, clamped, true, false, None);
        }
        return;
    }
    self.written.store(true, Ordering::Relaxed);
    let len = len.min(self.left(address));
    if unified_stats() {
        unified_pieces(address, len, false, false, None);
    }
    list.defer_gpu_write(self, address as usize, len as usize);
}

/// Shaders of `list` may write `[address, address + len)` through an
/// unordered-access view. Unlike [`Shadow::gpu_writes`] (which also serves
/// explicit host-recorded `CopyBufferRegion` destinations), this subtracts
/// sub-ranges whose title page protection forbids GPU writes
/// ([`title_memory_gpu_readonly`]) when `VICTORY_GPU_RO_SKIP` is enabled.
pub(crate) fn shader_writes(self: &Arc<Self>, list: &HostList, address: u64, len: u64, pipeline: usize) {
    let _ = pipeline;
    if self.place.is_some() {
        list.note_batch_write(address, len);
        return;
    }
    let wc_cutoff = wc_no_back_cutoff().filter(|_| !self.needs_skin_writeback());
    // `VICTORY_UNIFIED_BACK`: the memory class of each piece decides.
    if unified_back().is_some() {
        let len = len.min(self.left(address));
        if len == 0 {
            return;
        }
        self.written.store(true, Ordering::Relaxed);
        let wc_left = if wc_pieces_any() {
            wc_cutoff.is_some_and(|min| self.len >= min) || self.mapped && !self.window
        } else {
            (self.card.is_some() && wc_cutoff.is_some_and(|min| self.len >= min) || self.mapped && !self.window)
                && (wc_pieces() || self.write_combined())
        };
        if wc_left {
            self.back_tiled_write(address as usize, len as usize);
        }
        for (a, b) in unified_pieces(address, len, false, wc_left, Some(self)) {
            #[cfg(feature = "diagnostics")]
            crate::host::wide_write(a, b - a, pipeline);
            list.defer_gpu_write(self, a as usize, (b - a) as usize);
        }
        return;
    }
    if (self.card.is_some() && wc_cutoff.is_some_and(|min| self.len >= min)
        || wc_no_back_pc() && self.card.is_none() && !self.mapped && wc_cutoff.is_some_and(|min| self.len >= min)
        || self.mapped && !self.window)
        && self.write_combined()
    {
        let clamped = len.min(self.left(address));
        self.back_tiled_write(address as usize, clamped as usize);
        list.note_batch_write(address, clamped);
        self.written.store(true, Ordering::Relaxed);
        WC_LEFT.fetch_add(clamped, Ordering::Relaxed);
        if unified_stats() {
            unified_pieces(address, clamped, true, false, None);
        }
        return;
    }
    let len = len.min(self.left(address));
    if len == 0 {
        return;
    }
    if unified_stats() {
        unified_pieces(address, len, false, false, None);
    }
    if gpu_ro_skip()
        && let Some(ranges) = writable_subranges(address, len)
    {
        let kept: u64 = ranges.iter().map(|&(a, b)| b - a).sum();
        let clipped = len - kept;
        GPU_RO_LEFT.fetch_add(clipped, Ordering::Relaxed);
        {
            static LOGGED: Mutex<Option<std::collections::HashSet<(u64, u64)>>> = Mutex::new(None);
            let mut seen = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
            let set = seen.get_or_insert_with(Default::default);
            if set.len() < 64 && set.insert((address, len)) {
                let kept_desc: Vec<String> = ranges.iter().map(|&(a, b)| format!("{a:#x}..{b:#x}")).collect();
                tracing::info!(
                    declared = format_args!("{address:#x}..{:#x}", address + len),
                    clipped_mb = format_args!("{:.1}", clipped as f64 / 1e6),
                    kept = kept_desc.join(", "),
                    "shader UAV write clipped GPU-read-only prefix/sub-range (VICTORY_GPU_RO_SKIP=0 disables)"
                );
            }
        }
        if !ranges.is_empty() {
            self.written.store(true, Ordering::Relaxed);
            for (a, b) in ranges {
                #[cfg(feature = "diagnostics")]
                crate::host::wide_write(a, b - a, pipeline);
                list.defer_gpu_write(self, a as usize, (b - a) as usize);
            }
        }
        return;
    }
    self.written.store(true, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    crate::host::wide_write(address, len, pipeline);
    list.defer_gpu_write(self, address as usize, len as usize);
}

/// Whether all of the copy's title memory was asked for write-combined
/// ([`title_memory_write_combined`]); found once.
pub(super) fn write_combined(&self) -> bool {
    // 0 unknown, 1 no, 2 yes.
    match self.wc.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let wc = is_write_combined(self.start, self.len);
            self.wc.store(if wc { 2 } else { 1 }, Ordering::Relaxed);
            if wc {
                tracing::info!(
                    start = format_args!("{:#x}", self.start),
                    len = format_args!("{:#x}", self.len),
                    "write-combined title memory: what shaders write in its copy is not copied back (VICTORY_WC_NO_BACK)"
                );
            }
            wc
        }
    }
}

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
pub(super) fn check_gpu_ro_merge(&self, title_at: usize, len: usize, path: &'static str) {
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

/// Offsets `[from, to)` of the copy are compared with the snapshot: for
/// the frame line's counts.
pub(super) fn compared(&self, from: usize, to: usize) {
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
pub(super) fn differing(&self, from: usize, to: usize, before: &[u8]) -> Vec<(usize, usize)> {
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
pub(super) fn pieces(&self, from: usize, to: usize) -> std::ops::Range<usize> {
    pieces_of(self.start as usize, from, to)
}

/// The offsets in the copy that piece `piece` holds.
pub(super) fn piece(&self, piece: usize) -> (usize, usize) {
    piece_at(self.start as usize, self.len as usize, piece)
}

/// The copy's bytes at offsets `[from, to)` change: a kept snapshot is
/// not current there any more.
pub(super) fn changed(&self, from: usize, to: usize) {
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

pub(super) fn changed_runs(&self, runs: impl IntoIterator<Item = (usize, usize)>) {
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
pub(super) unsafe fn merge_page_under_writes(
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
