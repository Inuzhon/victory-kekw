use super::*;

impl Shadow {
/// Diagnostic (`VICTORY_REFRESH_CHECK=1`; off by default): after a
/// refresh of `[from, to)` that trusted the write watch or the guards,
/// the first 256 bytes of every 64 KiB block of it are read from title
/// memory and compared with the copy. A block that differs on three
/// refreshes in a row was changed with nothing to tell of it (a write
/// through another view of its pages, as DirectStorage's page
/// destinations make) and the card reads old bytes there: said with
/// the copy and the address. One that differs once is a write of the
/// title's that arrived between the refresh and the look.
pub(super) fn refresh_check(&self, from: usize, to: usize) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_REFRESH_CHECK").is_some_and(|v| v == "1")) {
        return;
    }
    const SAMPLE: usize = 256;
    // Blocks found differing: how many refreshes in a row.
    static DIFFERING: Mutex<Option<std::collections::HashMap<usize, u32>>> = Mutex::new(None);
    static SAID: AtomicU64 = AtomicU64::new(0);
    let start = self.start as usize;
    let mut title = [0u8; SAMPLE];
    let mut at = from;
    while at < to {
        let n = if self.tiled.is_some() { SAMPLE.min(TILE - (at - start) % TILE) } else { SAMPLE }.min(to - at);
        if crate::host::read_into(at as *const u8, &mut title[..n]) {
            // SAFETY: `[from, to)` lies inside the buffer (`update`),
            // so these bytes are inside the copy's mapping.
            let copy = unsafe { std::slice::from_raw_parts(self.held_at(at - start), n) };
            let mut map = DIFFERING.lock().unwrap_or_else(|e| e.into_inner());
            let map = map.get_or_insert_with(Default::default);
            if copy == &title[..n] {
                map.remove(&at);
            } else {
                let times = map.entry(at).or_insert(0);
                *times += 1;
                if *times == 3 {
                    let said = SAID.fetch_add(1, Ordering::Relaxed) + 1;
                    if said <= 64 || said.is_power_of_two() {
                        tracing::warn!(
                            said,
                            copy = self.id,
                            copy_start = format_args!("{start:#x}"),
                            copy_bytes = self.len,
                            address = format_args!("{at:#x}"),
                            refreshed = format_args!("{from:#x}..{to:#x}"),
                            on_the_card = self.card.is_some(),
                            window = self.window,
                            "a host copy of title memory is stale after its refresh, three times in a row:                                  the memory changed with nothing to tell of it (VICTORY_REFRESH_CHECK=1)"
                        );
                    }
                }
            }
        }
        // The first bytes of the next 64 KiB block.
        at = (at / PAGE + 1) * PAGE;
    }
}

/// Copies the pages of `[from, to)` written after their last copy
/// (`written`: last writes by page, in page order; `now`: this
/// asking), whole pages within the buffer.
pub(super) fn copy_stale(&self, from: usize, to: usize, now: u64, written: &[(usize, u64)]) -> usize {
    let base = self.start as usize / PAGE;
    let _lock = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut writes = written.iter().peekable();
    // Pages the range holds in part are never noted in `copied`, and
    // were copied again at every refresh of the range, written or not:
    // of the heap's buffer views alone two ends for each of 4,400
    // copies, every frame. A range that was taken whole, and not written
    // since, is as it was.
    let (ranged, ranged_slots) = if crate::watch::light() {
        let (slots, memo) = self.ranged_parts(from, to);
        (slots.max(memo), slots)
    } else {
        (0, 0)
    };
    // Bytes the memo keeps from being copied in this refresh: of pages
    // the two slots alone would have had copied ([`MEMO_SAVED`]).
    let mut memo_kept = 0usize;
    let (mut runs, mut run) = (Vec::new(), None::<(usize, bool)>);
    // Pages taken before and written since: in the order of their runs.
    let mut again_at: Vec<(usize, u64)> = Vec::new();
    // Whole pages whose copied epoch becomes `now` once `take_all` finishes:
    // lock-free `nothing_new_with` / `nothing_new_single` readers load `copied`
    // without `copy_lock`, so stamps must be published only after their bytes land.
    let mut stamp: Vec<usize> = Vec::new();
    let last = (to - 1) / PAGE;
    for page in from / PAGE..=last {
        let write = match writes.peek() {
            Some(&&(p, w)) if p == page => {
                writes.next();
                w
            }
            _ => 0,
        };
        let cur = self.copied[page - base].load(Ordering::Relaxed);
        let taken = cur.max(ranged);
        if ranged > ranged_slots && !(taken == 0 || write > taken) {
            let without = cur.max(ranged_slots);
            if without == 0 || write > without {
                memo_kept += ((page + 1) * PAGE).min(to) - (page * PAGE).max(from);
            }
        }
        if taken == 0 || write > taken {
            // A page only partly in the range is copied in part: it
            // stays stale for the rest.
            let (start, end) = (self.start as usize, (self.start + self.len) as usize);
            if (page * PAGE).max(start) >= from && ((page + 1) * PAGE).min(end) <= to {
                stamp.push(page - base);
            }
            // Cut where pages taken before meet pages never taken.
            let again = taken != 0;
            if again {
                again_at.push((page, taken));
            }
            if let Some((first, known)) = run
                && known != again
            {
                runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
                run = None;
            }
            run.get_or_insert((page, again));
        } else if let Some((first, known)) = run.take() {
            runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
        }
    }
    // Cut to the range: next to it shaders may be writing the copy.
    if let Some((first, known)) = run {
        runs.push(((first * PAGE).max(from), ((last + 1) * PAGE).min(to), known));
    }
    let bytes = if runs.is_empty() {
        0
    } else {
        let runs = if again_at.is_empty() {
            runs
        } else {
            let parts = crate::watch::parts_written(&again_at);
            by_parts(runs, &again_at, &parts)
        };
        self.take_all(runs)
    };
    for i in stamp {
        self.copied[i].store(now, Ordering::Release);
    }
    if crate::watch::light() {
        // All of the range is in the copy as of this asking.
        let prev1_len = self.ranged[1].1.load(Ordering::Relaxed).saturating_sub(self.ranged[1].0.load(Ordering::Relaxed));
        let update_longest = to - from >= prev1_len;
        let seq = self.ranged_seq.load(Ordering::Relaxed);
        self.ranged_seq.store(seq + 1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.ranged[0].0.store(from, Ordering::Relaxed);
        self.ranged[0].1.store(to, Ordering::Relaxed);
        self.ranged[0].2.store(now, Ordering::Relaxed);
        if update_longest {
            self.ranged[1].0.store(from, Ordering::Relaxed);
            self.ranged[1].1.store(to, Ordering::Relaxed);
            self.ranged[1].2.store(now, Ordering::Relaxed);
        }
        // And in the memo, in the range's own slot: the range the next
        // submission's draws ask for again is found there whatever
        // other ranges of the copy were taken since.
        if let Some(slot) = self.memo.get(memo_slot(from, to, self.memo.len())) {
            slot.0.store(from, Ordering::Relaxed);
            slot.1.store(to, Ordering::Relaxed);
            slot.2.store(now, Ordering::Relaxed);
        }
        self.ranged_seq.store(seq + 2, Ordering::Release);
    }
    if memo_kept != 0 {
        MEMO_SAVED[2].fetch_add(memo_kept as u64, Ordering::Relaxed);
    }
    bytes
}

/// [`Shadow::take`] of `runs` (from, to, known), on several threads if
/// they are long: the big heap's copy has some 4 MB of them in each of
/// 14 refreshes a frame, on one thread while the others had nothing.
pub(super) fn take_all(&self, runs: Vec<(usize, usize, bool)>) -> usize {
    const LONG: usize = 1 << 20;
    const PART: usize = 256 << 10;
    let bytes = runs.iter().map(|r| r.1 - r.0).sum();
    if bytes < LONG || !crate::watch::light() {
        for (from, to, known) in runs {
            self.take(from, to, known);
        }
        return bytes;
    }
    let mut parts = Vec::with_capacity(bytes / PART + runs.len());
    for (from, to, known) in runs {
        let mut at = from;
        while at < to {
            // Whole pages to a part.
            let next = ((at / PAGE) * PAGE + PART).min(to);
            parts.push((at, next, known));
            at = next;
        }
    }
    wide_each_scoped(parts.len(), 1, &|lo, hi| {
        for &(from, to, known) in &parts[lo..hi] {
            self.take(from, to, known);
        }
    });
    bytes
}

/// What shaders wrote in `[from, to)` (offsets) was put into title memory.
pub(super) fn note_landing(&self, from: usize, to: usize) {
    let first = self.start as usize / KERNEL_PAGE;
    let pages = (self.start as usize + from) / KERNEL_PAGE - first..(self.start as usize + to).div_ceil(KERNEL_PAGE) - first;
    let mut bits = self.landings.lock().unwrap_or_else(|e| e.into_inner());
    if bits.is_empty() {
        let all = (self.start + self.len).div_ceil(KERNEL_PAGE as u64) as usize - first;
        bits.resize(all.div_ceil(64), 0);
    }
    for page in pages {
        bits[page / 64] |= 1 << (page % 64);
    }
    self.landing.store(true, Ordering::Release);
}

/// [`Shadow::take`] of `[from, to)`, which the copy held before and which
/// is written since: where it may be only the landing that wrote it, the
/// 4 KiB that title memory and the CPU's side have alike are left as they
/// are, and nothing of them is sent ([`land_echo`]). `all` compares
/// every block of a known copy in the same way ([`take_blocks`], graphics heap feed).
pub(super) fn take_landed(&self, from: usize, to: usize, all: bool) -> usize {
    thread_local! {
        static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let start = self.start as usize;
    let first = start / KERNEL_PAGE;
    // Runs of pages noted, and not noted (any more).
    let mut runs: Vec<(usize, usize, bool)> = Vec::new();
    {
        let mut bits = self.landings.lock().unwrap_or_else(|e| e.into_inner());
        let mut at = from;
        while at < to {
            let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(to);
            let page = at / KERNEL_PAGE - first;
            let landed = bits.get(page / 64).is_some_and(|word| word >> (page % 64) & 1 != 0);
            // (A page looked at in part is looked at again.)
            if landed && next - at == KERNEL_PAGE {
                bits[page / 64] &= !(1 << (page % 64));
            }
            let noted = all || landed;
            match runs.last_mut() {
                Some(last) if last.2 == noted && next - last.0 <= PAGE => last.1 = next,
                _ => runs.push((at, next, noted)),
            }
            at = next;
        }
    }
    let mut dirty_runs: Vec<(usize, usize)> = Vec::new();
    let (mut echo_same, mut echo_diff) = (0u64, 0u64);
    TITLE.with_borrow_mut(|title| {
        for (from, to, noted) in runs {
            if !noted {
                self.copy(from, to);
                continue;
            }
            title.resize(to - from, 0);
            // (Pages that are not there read as zeros.)
            crate::host::copy_mapped(title.as_mut_ptr(), from as *const u8, to - from, false);
            let mut at = from;
            while at < to {
                let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(to);
                let title = &title[at - from..next - from];
                // SAFETY: inside the mapping of the copy's CPU side, which
                // nothing else reads or writes there: no shader's range
                // holds it, and the parts of a refresh lie apart.
                let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at - start), next - at) };
                if title == held {
                    echo_same += (next - at) as u64;
                } else {
                    echo_diff += (next - at) as u64;
                    held.copy_from_slice(title);
                    let (lo, hi) = (at - start, next - start);
                    match dirty_runs.last_mut() {
                        Some((_, end)) if *end == lo => *end = hi,
                        _ => dirty_runs.push((lo, hi)),
                    }
                }
                at = next;
            }
        }
    });
    let counts = if all { &TAKE_BLOCKS[..2] } else { &ECHO };
    if echo_same != 0 {
        counts[0].fetch_add(echo_same, Ordering::Relaxed);
    }
    if echo_diff != 0 {
        counts[1].fetch_add(echo_diff, Ordering::Relaxed);
    }
    if self.heap_feed && all {
        HEAP_FEED_SEND[1].fetch_add(echo_diff, Ordering::Relaxed);
        HEAP_FEED_SEND[2].fetch_add(dirty_runs.len() as u64, Ordering::Relaxed);
        HEAP_FEED_SEND[0].fetch_add(echo_same + echo_diff, Ordering::Release);
    }
    if !dirty_runs.is_empty() {
        if all {
            TAKE_BLOCKS[2].fetch_add(dirty_runs.len() as u64, Ordering::Relaxed);
        }
        self.changed_runs(dirty_runs.iter().copied());
        self.card_changed_runs(dirty_runs.into_iter());
    }
    to - from
}

/// Copies title memory `[from, to)` (inside the buffer) into the copy;
/// `known`: the copy held it before ([`send_changed`]).
pub(super) fn take(&self, from: usize, to: usize, known: bool) -> usize {
    thread_local! {
        /// A page of title memory, as read.
        static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    // The heap's CPU-owned ranges hold many interleaved writes. Compare
    // 4 KiB blocks so sparse dwords do not produce millions of tiny sends.
    // GPU-writable ranges keep the regular refresh once shaders can write.
    if self.heap_feed && known && !crate::host::upcheck::on()
        && (self.blocks_match_card() || wholly_gpu_readonly(from, to))
    {
        return self.take_landed(from, to, true);
    }
    let Some(card) = self.card.as_ref().filter(|_| self.changes_only.load(Ordering::Relaxed) || send_changed()) else {
        if known && self.card.is_some() && !crate::host::upcheck::on() {
            let blocks = take_blocks() && self.blocks_match_card();
            if blocks || (self.landing.load(Ordering::Acquire) && land_echo()) {
                return self.take_landed(from, to, blocks);
            }
        }
        return self.copy(from, to);
    };
    let whole = !known && card.before.get().is_none();
    let start = self.start as usize;
    let upcheck = crate::host::upcheck::on();
    let (mut send_total, mut send_unchanged, mut send_bytes, mut send_runs) = (0u64, 0u64, 0u64, 0u64);
    let mut all_runs: Vec<(usize, usize)> = Vec::new();
    TITLE.with_borrow_mut(|title| {
        title.resize(PAGE, 0);
        let mut at = from;
        while at < to {
            let n = (PAGE - at % PAGE).min(to - at);
            let title = &mut title[..n];
            // (Pages that are not there read as zeros.)
            crate::host::copy_mapped(title.as_mut_ptr(), at as *const u8, n, false);
            // SAFETY: inside the mapping of the copy's CPU side, which
            // nothing else reads or writes there (the card copies from
            // it): no shader's range holds it, and the parts of a
            // refresh lie apart.
            let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at - start), n) };
            let was = upcheck.then(|| held.to_vec());
            if whole {
                held.copy_from_slice(title);
                send_bytes += n as u64;
                send_runs += 1;
            } else {
                let runs = word_runs_and_update(at, title, held);
                if runs.is_empty() {
                    send_unchanged += n as u64;
                } else {
                    send_runs += runs.len() as u64;
                    let base = at - start;
                    for (a, len) in runs {
                        send_bytes += len as u64;
                        all_runs.push((base + a, base + a + len));
                    }
                }
            }
            if let Some(was) = was {
                crate::host::upcheck::note(self.id, at - start, &was, held);
            }
            send_total += n as u64;
            at += n;
        }
    });
    if whole {
        self.changed(from - start, to - start);
        self.card_changed(from - start, to - start);
    } else if !all_runs.is_empty() {
        self.changed_runs(all_runs.iter().copied());
        self.card_changed_runs(all_runs.into_iter());
    }
    if send_total != 0 {
        SEND[0].fetch_add(send_total, Ordering::Relaxed);
    }
    if send_unchanged != 0 {
        SEND[1].fetch_add(send_unchanged, Ordering::Relaxed);
    }
    if send_bytes != 0 {
        SEND[2].fetch_add(send_bytes, Ordering::Relaxed);
    }
    if send_runs != 0 {
        SEND[3].fetch_add(send_runs, Ordering::Relaxed);
    }
    to - from
}

/// Copies title memory `[from, to)`, cut to the buffer, into the copy.
pub(super) fn copy(&self, from: usize, to: usize) -> usize {
    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
    let (from, to) = (from.max(start), to.min(end));
    if let Some(tiled) = &self.tiled {
        for_pieces_of(from - start, to - start, |a, b| {
            let data = tiled.ensure_at(&self.buffer, a);
            crate::host::copy_mapped(data, (start + a) as *const u8, b - a, false);
        });
        self.changed(from - start, to - start);
        return to - from;
    }
    // SAFETY: inside the mapping (`from` and `to` are within the buffer).
    let at = unsafe { self.data.add(from - start) };
    if self.card.is_some() && from < to && crate::host::upcheck::on() {
        for_pieces_of(from - start, to - start, |a, b| {
            let was = self.card_held(a, b - a);
            // SAFETY: inside the mapping, as above.
            crate::host::copy_mapped(unsafe { self.data.add(a) }, (start + a) as *const u8, b - a, false);
            crate::host::upcheck::note(self.id, a, &was, &self.card_held(a, b - a));
        });
    } else {
        crate::host::copy_mapped(at, from as *const u8, to - from, false);
    }
    // After the bytes are in: a snapshot taken meanwhile is not current.
    self.changed(from - start, to - start);
    self.card_changed(from - start, to - start);
    to - from
}

/// Valid to the end of the current page if this backing is tiled.
pub(super) fn cpu_at(&self, offset: usize) -> Option<*mut u8> {
    match &self.tiled {
        Some(tiled) => tiled.cpu_at(offset),
        None => Some(self.data.wrapping_add(offset)),
    }
}

/// As `cpu_at`, reading an unbacked page as zeros.
pub(super) fn held_at(&self, offset: usize) -> *const u8 {
    self.tiled.as_ref().map_or_else(|| self.data.wrapping_add(offset).cast_const(), |tiled| tiled.held_at(offset))
}

/// # Safety
/// The window contains `[at, at + len)` and `out` has room for `len`
/// bytes that do not overlap its backing.
pub(super) unsafe fn read_copy(&self, at: usize, out: *mut u8, len: usize) {
    if self.tiled.is_some() {
        for_pieces_of(at, at + len, |a, b| {
            // SAFETY: the caller's and a piece lies in one tile.
            unsafe { std::ptr::copy_nonoverlapping(self.held_at(a), out.add(a - at), b - a) };
        });
    } else {
        // SAFETY: the caller's. The dense mapping contains the whole range.
        unsafe { std::ptr::copy_nonoverlapping(self.data.add(at), out, len) };
    }
}

pub(super) fn back_tiled_write(&self, address: usize, len: usize) {
    if let Some(tiled) = &self.tiled {
        let (from, to) = self.inside(address, len);
        for_pieces_of(from, to, |a, _| { tiled.ensure_at(&self.buffer, a); });
    }
}

/// Whether shaders read and write this copy in the card's own memory
/// ([`cards`]).
pub(crate) fn carded(&self) -> bool {
    self.card.is_some()
}

/// Shaders store in it what is not declared: from here on only the dwords
/// the title changes go up ([`by_address`]).
pub(crate) fn keep_stores(&self) {
    self.changes_only.store(true, Ordering::Relaxed);
}

/// Mark once per live copy, so the caller can log its identity and size.
/// This does not change CPU uploads or override non-WC memory classes.
#[cfg(feature = "diagnostics")]
pub(crate) fn require_skin_writeback(&self) -> bool {
    !self.skin_writeback.swap(true, Ordering::Relaxed)
}

pub(super) fn needs_skin_writeback(&self) -> bool {
    #[cfg(feature = "diagnostics")]
    { self.skin_writeback.load(Ordering::Relaxed) }
    #[cfg(not(feature = "diagnostics"))]
    { false }
}

/// Whether shaders store in it by address what is not declared
/// ([`Shadow::keep_stores`], a window by address).
pub(crate) fn stores_kept(&self) -> bool {
    self.changes_only.load(Ordering::Relaxed)
}

/// Offsets `[from, to)` go up again whole, as the CPU's side has them.
pub(crate) fn resend(&self, from: usize, to: usize) {
    self.card_changed(from, to);
}

/// The CPU side's bytes at offsets `[from, to)` changed: they go to the
/// card's side before the next submission.
pub(super) fn card_changed(&self, from: usize, to: usize) {
    self.card_changed_runs(std::iter::once((from, to)));
}

/// [`Shadow::card_changed`] of each of `runs`.
pub(super) fn card_changed_runs(&self, runs: impl Iterator<Item = (usize, usize)>) {
    let Some(card) = &self.card else {
        return;
    };
    let mut runs = runs.filter(|r| r.0 < r.1).peekable();
    if runs.peek().is_none() {
        return;
    }
    let mut dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
    push_dirty_runs(&mut dirty, runs);
    // (Under the lock: what takes the list sees it or finds it set.)
    if !card.touched.swap(true, Ordering::AcqRel)
        && let Some(me) = card.me.get()
    {
        TOUCHED.lock().unwrap_or_else(|e| e.into_inner()).push(me.clone());
    }
}

/// Whether shaders were ever declared to write it.
pub(crate) fn written(&self) -> bool {
    self.written.load(Ordering::Relaxed)
}

/// Keep a full refresh wherever the card could hold bytes newer than the CPU mirror.
pub(super) fn blocks_match_card(&self) -> bool {
    !self.written() && !self.gpu_write_view.load(Ordering::Acquire)
}

/// Called before exposing a shader-writable view, including views selected by an index.
pub(crate) fn expose_gpu_write(&self) {
    if self.card.is_some() && !self.gpu_write_view.load(Ordering::Relaxed) {
        self.gpu_write_view.store(true, Ordering::Release);
    }
}

/// `bytes` were put into title memory at `address`, and the submission
/// being prepared copies the same to the copy at that copy's place in its
/// list: the reference (the CPU's side of a copy in the card's memory, the
/// snapshot) takes them and nothing is sent. What the card makes of them
/// is then what differs from them when the submission has run. The range
/// is declared written by it, and its sends are taken.
pub(crate) fn placed_copy(&self, address: usize, bytes: &[u8]) {
    crate::streamed::invalidate(address, bytes.len());
    let (from, to) = self.inside(address, bytes.len());
    if from >= to || self.place.is_some() {
        return;
    }
    let bytes = &bytes[self.start as usize + from - address..][..to - from];
    let _merging = self.merge_write_pages(
        (self.start as usize + from) / PAGE,
        (self.start as usize + to).div_ceil(PAGE),
    );
    if self.card.is_some() {
        // SAFETY: inside the mapping of the CPU's side, in a range no
        // refresh writes; the lock keeps the landing out.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.data.add(from), bytes.len()) };
    } else if let Some(snapshot) = self.before.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        // SAFETY: the snapshot's allocation holds the copy's length.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), snapshot.as_mut_ptr().add(from), bytes.len()) };
    }
    self.changed(from, to);
}
}
