use super::*;

impl Shadow {
/// At submission: copies what changed of `[address, address + len)`
/// since it was last copied (all of it if the memory is not
/// write-watched). Returns the bytes copied.
pub(crate) fn update(&self, address: usize, len: usize) -> usize {
    let n = self.update_ranges(address, len);
    #[cfg(feature = "diagnostics")]
    if self.tiled.is_none() {
        crate::facewatch::looked(self.face_side(), address as u64, len as u64, self.data.cast_const());
    }
    n
}

pub(super) fn update_ranges(&self, address: usize, len: usize) -> usize {
    // In place: the card reads title memory itself.
    if self.place.is_some() {
        return 0;
    }
    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
    let (from, to) = (address.max(start), (address + len).min(end));
    if from >= to {
        return 0;
    }
    if self.has_pending.load(Ordering::Acquire) {
        let mut busy: Vec<(usize, usize)> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .filter(|&(a, e)| a < to && e > from)
            .collect();
        if !busy.is_empty() {
            // Around ranges shaders are writing: collect the free gaps and
            // ask `watch::writes` ONCE for their whole span instead of once
            // per gap (a large heap like 174 MB `0x28aa0000` can have 20+
            // pending ranges), then copy only the free gaps.
            busy.sort_unstable();
            let mut gaps: Vec<(usize, usize)> = Vec::with_capacity(busy.len() + 1);
            let mut at = from;
            for (a, e) in busy {
                if a > at {
                    gaps.push((at, a));
                }
                at = at.max(e);
            }
            if at < to {
                gaps.push((at, to));
            }
            return match gaps.as_slice() {
                [] => 0,
                &[(a, b)] => self.update_free(a, b),
                _ => self.update_free_gaps(&gaps),
            };
        }
    }
    self.update_free(from, to)
}

/// Whether [`Shadow::update`] of `[address, address + len)` would copy
/// nothing, and knows it without asking anything
/// (`crate::watch::nothing_new`). `false` if it would have to ask.
pub(crate) fn nothing_new(&self, address: usize, len: usize) -> bool {
    if self.place.is_some() {
        return true;
    }
    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
    let (from, to) = (address.max(start), (address + len).min(end));
    if from >= to {
        return true;
    }
    if !matches!(self.watched.load(Ordering::Relaxed), 1 | GUARDED) {
        return false;
    }
    if self.has_pending.load(Ordering::Acquire)
        && self.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, e)| a < to && e > from)
    {
        return false;
    }
    let (slots, memo) = self.ranged_lockfree_parts(from, to);
    let same = crate::watch::nothing_new_single(from, to, start / PAGE, &self.copied, slots.max(memo));
    // Diagnostics only: the count looks again with the slots alone.
    #[cfg(feature = "diagnostics")]
    if same {
        self.memo_answered(from, to, slots, memo, |slots| {
            crate::watch::nothing_new_single(from, to, start / PAGE, &self.copied, slots)
        });
    }
    #[cfg(feature = "diagnostics")]
    if same {
        use crate::copystat::{C, add};
        add(C::Checked, (to - from) as u64);
        add(C::Unchanged, (to - from) as u64);
    }
    same
}

/// What [`Shadow::nothing_new`] of `[from, to)` reads under this copy's
/// locks: the answer, or the range cut to the buffer with its pages'
/// notes from `copied`, for [`nothing_new_all`] to answer
/// with others'. Notes copied out can only be older than the copy's, so
/// the answer can only be `false` more often.
pub(super) fn new_look(&self, from: usize, to: usize) -> Result<(usize, usize, Vec<u64>, u64), bool> {
    if self.place.is_some() {
        return Err(true);
    }
    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
    let (from, to) = (from.max(start), to.min(end));
    if from >= to {
        return Err(true);
    }
    if !matches!(self.watched.load(Ordering::Relaxed), 1 | GUARDED) {
        return Err(false);
    }
    if self.has_pending.load(Ordering::Acquire)
        && self.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, e)| a < to && e > from)
    {
        return Err(false);
    }
    let (first, last, base) = (from / PAGE, to.div_ceil(PAGE), start / PAGE);
    // The notes as the lock-free readers take them ([`Shadow::nothing_new_with`]).
    let Some(taken) = first.checked_sub(base).and_then(|at| self.copied.get(at..last - base)) else {
        return Err(false);
    };
    Ok((from, to, taken.iter().map(|at| at.load(Ordering::Acquire)).collect(), self.ranged_lockfree(from, to)))
}

/// Lock-free [`Shadow::nothing_new`] using a pre-snapshotted `ahead` list
/// from [`crate::watch::ahead_snapshot_into`]. Acquires zero locks on the
/// common (no pending shader writes) path.
#[allow(dead_code)] // the lock-free ask, not wired into the sweep yet
pub(crate) fn nothing_new_with(&self, ahead: &[(usize, usize)], address: usize, len: usize) -> bool {
    if self.place.is_some() {
        return true;
    }
    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
    let (from, to) = (address.max(start), (address + len).min(end));
    if from >= to {
        return true;
    }
    if !matches!(self.watched.load(Ordering::Relaxed), 1 | GUARDED) {
        return false;
    }
    // Around ranges shaders are writing the refresh asks gap by gap.
    if self.has_pending.load(Ordering::Acquire)
        && self.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, e)| a < to && e > from)
    {
        return false;
    }
    let (slots, memo) = self.ranged_lockfree_parts(from, to);
    let same = crate::watch::nothing_new_with(ahead, from, to, start / PAGE, &self.copied, slots.max(memo));
    // Diagnostics only: the count looks again with the slots alone.
    #[cfg(feature = "diagnostics")]
    if same {
        self.memo_answered(from, to, slots, memo, |slots| {
            crate::watch::nothing_new_with(ahead, from, to, start / PAGE, &self.copied, slots)
        });
    }
    #[cfg(feature = "diagnostics")]
    if same {
        use crate::copystat::{C, add};
        add(C::Checked, (to - from) as u64);
        add(C::Unchanged, (to - from) as u64);
    }
    same
}

/// Lock-free SeqLock read of `ranged` (and the memo) for
/// [`Shadow::nothing_new_with`].
pub(super) fn ranged_lockfree(&self, from: usize, to: usize) -> u64 {
    let (slots, memo) = self.ranged_lockfree_parts(from, to);
    slots.max(memo)
}

/// [`Shadow::ranged_lockfree`] as the two slots of `ranged` say it and
/// as the memo's slot of the range says it.
pub(super) fn ranged_lockfree_parts(&self, from: usize, to: usize) -> (u64, u64) {
    loop {
        let s1 = self.ranged_seq.load(Ordering::Acquire);
        if s1 & 1 != 0 {
            std::hint::spin_loop();
            continue;
        }
        let found = self.ranged_parts(from, to);
        std::sync::atomic::fence(Ordering::Acquire);
        if self.ranged_seq.load(Ordering::Relaxed) == s1 {
            return found;
        }
    }
}

/// The latest time a range holding `[from, to)` was taken whole, from
/// the two recent slots and the memo respectively (0: none is known).
pub(super) fn ranged_parts(&self, from: usize, to: usize) -> (u64, u64) {
    let held = |slot: &(AtomicUsize, AtomicUsize, AtomicU64)| {
        let a = slot.0.load(Ordering::Relaxed);
        let b = slot.1.load(Ordering::Relaxed);
        let t = slot.2.load(Ordering::Relaxed);
        if a <= from && to <= b { t } else { 0 }
    };
    let slots = self.ranged.iter().map(held).max().unwrap_or(0);
    let memo = self.memo.get(memo_slot(from, to, self.memo.len())).map_or(0, held);
    (slots, memo)
}

/// Counts a look that found `[from, to)` as it was ([`Shadow::nothing_new`])
/// only by the memo: with the two slots alone (`slots`) it would have
/// been refreshed, and copied ([`MEMO_SAVED`]).
#[cfg(feature = "diagnostics")]
pub(super) fn memo_answered(&self, from: usize, to: usize, slots: u64, memo: u64, same_without: impl FnOnce(u64) -> bool) {
    if memo > slots && !same_without(slots) {
        MEMO_SAVED[0].fetch_add(1, Ordering::Relaxed);
        MEMO_SAVED[1].fetch_add((to - from) as u64, Ordering::Relaxed);
    }
}

/// Coalesced [`Shadow::update_free`] over multiple non-overlapping gaps
/// around pending shader-write ranges: asks [`crate::watch::writes`] ONCE
/// for `[gaps[0].0, gaps.last().1)` and slices the returned page list per
/// gap, avoiding dozens of redundant `GUARDS`/`ASKING`/`JOURNAL` lock
/// round-trips on large heaps with many pending shader writes.
pub(super) fn update_free_gaps(&self, gaps: &[(usize, usize)]) -> usize {
    if self.watched.load(Ordering::Relaxed) == NOT_WATCHED {
        return gaps.iter().map(|&(a, b)| self.update_free(a, b)).sum();
    }
    let span_from = gaps[0].0;
    let span_to = gaps[gaps.len() - 1].1;
    let Some((now, written)) = crate::watch::writes(span_from, span_to, true) else {
        return gaps.iter().map(|&(a, b)| self.update_free(a, b)).sum();
    };
    let guarded = crate::watch::guarded(span_from, span_to) || self.watched.load(Ordering::Relaxed) == GUARDED;
    self.watched.store(if guarded { GUARDED } else { 1 }, Ordering::Relaxed);
    let mut total_copied = 0;
    for &(g_from, g_to) in gaps {
        let (first, last) = (g_from / PAGE, g_to.div_ceil(PAGE));
        let lo = written.partition_point(|&(p, _)| p < first);
        let hi = written.partition_point(|&(p, _)| p < last);
        let copied = self.copy_stale(g_from, g_to, now, &written[lo..hi]);
        total_copied += copied;
        self.refresh_check(g_from, g_to);
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            add(C::Checked, (g_to - g_from) as u64);
            add(C::Unchanged, (g_to - g_from).saturating_sub(copied) as u64);
        }
    }
    total_copied
}

/// [`Shadow::update`] of `[from, to)` (inside the buffer) where no
/// shader writes.
pub(super) fn update_free(&self, from: usize, to: usize) -> usize {
    if let Some(copied) = self.refresh_placed_span(from, to) {
        return copied;
    }
    let prev = self.watched.load(Ordering::Relaxed);
    if prev != NOT_WATCHED {
        if let Some((now, written)) = crate::watch::writes(from, to, true) {
            // (A range whose blocks rest after a write has no guard now.)
            let next = if prev == GUARDED || crate::watch::guarded(from, to) { GUARDED } else { 1 };
            if next != prev {
                self.watched.store(next, Ordering::Relaxed);
            }
            let copied = self.copy_stale(from, to, now, &written);
            self.refresh_check(from, to);
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                add(C::Checked, (to - from) as u64);
                add(C::Unchanged, (to - from).saturating_sub(copied) as u64);
            }
            return copied;
        }
        self.watched.store(NOT_WATCHED, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        say_not_watched(from, to);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::WholeBytes, (to - from) as u64);
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    self.copy(from, to);
    #[cfg(feature = "diagnostics")]
    crate::copystat::whole(from, to - from, started.elapsed().as_micros() as u64);
    to - from
}

/// The pager has announced this range complete. Mutable and sparse copies
/// keep the ordinary refresh path. Snapshot before publishing so an
/// unreadable page cannot turn into a cached copy of partial data.
pub(super) fn refresh_placed_span(&self, from: usize, to: usize) -> Option<usize> {
    let len = to - from;
    if len > 2 << 20 || self.tiled.is_some() || self.stores_kept() || !self.blocks_match_card() {
        return None;
    }
    let claim = crate::streamed::read(self.id, from, to)?;
    let crate::streamed::Read::Fill { at, generation } = claim else { return Some(0) };
    let _zone = victory_trace::tracy_zone!("Geometry read and fill announced span");
    let _copy = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
    thread_local! {
        static SPAN: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    SPAN.with_borrow_mut(|bytes| {
        bytes.resize(len, 0);
        if !crate::host::read_into(from as *const u8, bytes) {
            return None;
        }
        let offset = from - self.start as usize;
        crate::streamed::fill(at, generation, self.id, from..to, || {
            // SAFETY: update_ranges clipped this span to the dense CPU
            // mapping, and the staging bytes are private to this thread.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.data.add(offset), len) };
            self.changed(offset, offset + len);
            self.card_changed(offset, offset + len);
        }).then_some(len)
    })
}
}
