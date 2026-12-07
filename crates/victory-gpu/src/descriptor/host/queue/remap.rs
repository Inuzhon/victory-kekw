use super::*;

impl RemapQueue {
pub(crate) const fn new() -> Self {
    Self {
        ranges: VecDeque::new(),
        latest: 0,
        evicted: 0,
        published: 0,
        compact_after: 0,
        #[cfg(test)]
        compactions: 0,
    }
}

/// Coalesce overlapping or touching unpublished ranges until a heap takes
/// a snapshot of the queue. When full, compact the unpublished suffix
/// before evicting published history so multi-threaded bursts over the
/// same texture regions do not force spurious full-heap rescans, while
/// backing off compaction after non-shrinking passes so disjoint write
/// storms stay amortized O(log N) instead of sorting `REMAP_LIMIT` entries
/// on every record under `REMAPPED`.
pub(crate) fn record(&mut self, start: u64, end: u64, limit: usize) -> bool {
    self.latest += 1;
    if limit == 0 {
        self.evicted = self.latest;
        return true;
    }
    if let Some((sequence, (last_start, last_end))) = self.ranges.back_mut()
        && *sequence > self.published
        && start <= *last_end
        && end >= *last_start
    {
        *sequence = self.latest;
        *last_start = (*last_start).min(start);
        *last_end = (*last_end).max(end);
        return false;
    }
    if self.ranges.len() == limit {
        if self.latest >= self.compact_after {
            let first_unpub = self.ranges.partition_point(|(seq, _)| *seq <= self.published);
            let unpub_len = self.ranges.len() - first_unpub;
            // When `unpub_len == 1`, the back-entry fast path above already
            // checked overlap with the sole unpublished range, so sorting
            // two guaranteed-disjoint ranges can never shrink the queue.
            if unpub_len >= 2 {
                #[cfg(test)]
                {
                    self.compactions += 1;
                }
                let mut unpub: Vec<(u64, u64)> = Vec::with_capacity(unpub_len + 1);
                for (_, range) in self.ranges.drain(first_unpub..) {
                    unpub.push(range);
                }
                unpub.push((start, end));
                join(&mut unpub);
                let needed = first_unpub + unpub.len();
                let mut overflow = false;
                if needed > limit {
                    let drop_n = needed - limit;
                    for _ in 0..drop_n.min(self.ranges.len()) {
                        self.evicted = self.evicted.max(self.ranges.pop_front().unwrap().0);
                        overflow = true;
                    }
                    let room = limit.saturating_sub(self.ranges.len());
                    if unpub.len() > room {
                        self.evicted = self.latest;
                        overflow = true;
                        let keep_from = unpub.len() - room;
                        unpub.drain(..keep_from);
                    }
                }
                if overflow || unpub.len() * 4 > unpub_len * 3 {
                    let cooldown = unpub.len().max(2) as u64;
                    self.compact_after = self.latest.saturating_add(cooldown);
                } else {
                    self.compact_after = 0;
                }
                for range in unpub {
                    self.ranges.push_back((self.latest, range));
                }
                return overflow;
            }
        }
        self.evicted = self.evicted.max(self.ranges.pop_front().unwrap().0);
        self.ranges.push_back((self.latest, (start, end)));
        return true;
    }
    self.ranges.push_back((self.latest, (start, end)));
    false
}

/// `None` means the heap missed an evicted range and must rescan.
pub(crate) fn snapshot(&mut self, cursor: u64) -> Option<Vec<(u64, u64)>> {
    self.published = self.latest;
    self.compact_after = 0;
    if cursor < self.evicted {
        return None;
    }
    let first = self.ranges.partition_point(|(sequence, _)| *sequence <= cursor);
    Some(self.ranges.iter().skip(first).map(|&(_, range)| range).collect())
}
}


impl QueueMarks {
pub(crate) fn new(count: usize) -> Self {
    QueueMarks {
        slots: (0..count).map(|_| std::sync::atomic::AtomicU64::new(0)).collect(),
        writes: std::sync::atomic::AtomicU64::new(0),
        has_held: std::sync::atomic::AtomicBool::new(false),
    }
}

/// Under the queue's lock: slot `index` holds the entry of write
/// `write` (0: none).
pub(crate) fn set(&self, index: u32, write: u64) {
    if let Some(mark) = self.slots.get(index as usize) {
        mark.store(write, std::sync::atomic::Ordering::Release);
    }
}

/// The write of slot `index`'s entry (0: none); `None`: not known here
/// (past the marks), the queue knows.
pub(crate) fn get(&self, index: u32) -> Option<u64> {
    Some(self.slots.get(index as usize)?.load(std::sync::atomic::Ordering::Acquire))
}

/// Under the queue's lock: records the latest write counter.
pub(crate) fn note_write(&self, write: u64) {
    self.writes.store(write, std::sync::atomic::Ordering::Release);
}

/// The queue's write counter, read without its lock.
pub(crate) fn writes(&self) -> u64 {
    self.writes.load(std::sync::atomic::Ordering::Acquire)
}

/// Under the queue's lock: records whether any slots are held back.
pub(crate) fn set_held(&self, held: bool) {
    toggle_held_counter(&self.has_held, &HELD_HEAPS, held);
}

/// Whether any slots are currently held back for lack of card room.
pub(crate) fn has_held(&self) -> bool {
    self.has_held.load(std::sync::atomic::Ordering::Acquire)
}
}


impl DueBuckets {
#[inline]
pub(crate) fn add_count(&mut self, e: &Entry) {
    if let Some(k) = entry_census_kind(e) {
        self.counts[k] += 1;
    }
}

#[inline]
pub(crate) fn sub_count(&mut self, e: &Entry) {
    if let Some(k) = entry_census_kind(e) {
        self.counts[k] -= 1;
    }
}

pub(crate) fn recycle_bucket(&mut self, mut bucket: Vec<Entry>) {
    if bucket.capacity() > 0 && bucket.capacity() <= Self::MAX_SPARE_CAP {
        bucket.clear();
        let replace = self.spare.as_ref().is_none_or(|cur| bucket.capacity() > cur.capacity());
        if replace {
            self.spare = Some(bucket);
        }
    }
}

pub(crate) fn push_into_due(&mut self, due: u64, entry: Entry) {
    let index = entry.index;
    let spare = &mut self.spare;
    let bucket = self
        .by_due
        .entry(due)
        .or_insert_with(|| spare.take().unwrap_or_default());
    let pos = bucket.len() as u32;
    bucket.push(entry);
    self.by_slot.insert(index, (due, pos));
}

pub(crate) fn remove_from_due(&mut self, due: u64, pos: u32) -> Entry {
    let bucket = self.by_due.get_mut(&due).expect("by_slot points to existing due bucket");
    let removed = bucket.swap_remove(pos as usize);
    if let Some(moved) = bucket.get(pos as usize) {
        self.by_slot.insert(moved.index, (due, pos));
    }
    if bucket.is_empty()
        && let Some(empty) = self.by_due.remove(&due)
    {
        self.recycle_bucket(empty);
    }
    removed
}

pub(crate) fn entry(&self, index: u32) -> Option<&Entry> {
    let &(due, pos) = self.by_slot.get(&index)?;
    Some(&self.by_due.get(&due)?[pos as usize])
}

pub(crate) fn contains(&self, index: u32) -> bool {
    self.by_slot.contains_key(&index)
}

pub(crate) fn has_same(&self, index: u32, write: u64) -> bool {
    self.entry(index).is_some_and(|e| e.write == write)
}

/// Inserts or overwrites `entry` for `index`. Returns the previous entry's
/// flags (`0` if newly inserted) so the caller can clear cold side maps.
pub(crate) fn put(&mut self, index: u32, entry: Entry) -> u8 {
    debug_assert_eq!(entry.index, index);
    if let Some(&(old_due, old_pos)) = self.by_slot.get(&index) {
        if old_due == entry.due {
            let old = {
                let bucket = self.by_due.get_mut(&old_due).expect("by_slot points to due bucket");
                std::mem::replace(&mut bucket[old_pos as usize], entry)
            };
            self.sub_count(&old);
            self.add_count(&entry);
            old.flags
        } else {
            let old = self.remove_from_due(old_due, old_pos);
            self.sub_count(&old);
            self.push_into_due(entry.due, entry);
            self.add_count(&entry);
            old.flags
        }
    } else {
        self.push_into_due(entry.due, entry);
        self.len += 1;
        self.add_count(&entry);
        0
    }
}

pub(crate) fn take_out(&mut self, index: u32) -> Option<Entry> {
    let (due, pos) = self.by_slot.remove(&index)?;
    let removed = self.remove_from_due(due, pos);
    debug_assert_eq!(removed.index, index);
    self.len -= 1;
    self.sub_count(&removed);
    Some(removed)
}

/// Mutates slot `index` in place if its write matches `write`, keeping
/// `counts` and its `by_due` bucket consistent if flags, `looks` or `due`
/// changed. Returns whether the slot matched.
pub(crate) fn update_same(&mut self, index: u32, write: u64, f: impl FnOnce(&mut Entry)) -> bool {
    let Some(&(old_due, pos)) = self.by_slot.get(&index) else {
        return false;
    };
    let (old_kind, new_kind, new_due) = {
        let bucket = self.by_due.get_mut(&old_due).expect("by_slot points to due bucket");
        let e = &mut bucket[pos as usize];
        if e.write != write {
            return false;
        }
        let old_kind = entry_census_kind(e);
        f(e);
        (old_kind, entry_census_kind(e), e.due)
    };
    if old_kind != new_kind {
        if let Some(k) = old_kind {
            self.counts[k] -= 1;
        }
        if let Some(k) = new_kind {
            self.counts[k] += 1;
        }
    }
    if new_due != old_due {
        let moved = self.remove_from_due(old_due, pos);
        self.push_into_due(new_due, moved);
    }
    true
}

pub(crate) fn collect_due_and_census(
    &self,
    frame: u64,
    checked_map: &FastMap<u32, Checked>,
    held: &FastMap<u32, u64>,
    due: &mut Due,
    mut sampled_wake: impl FnMut(u32) -> bool,
) -> [u64; 6] {
    let mut c = [self.len as u64, 0, self.counts[0], self.counts[1], 0, self.counts[2]];
    let mut push_entry = |e: &Entry| {
        let mapped = e.flags & FLAG_MAPPED != 0;
        let again = e.flags & FLAG_CHECKED != 0;
        c[1] += 1;
        if !again {
            c[4] = c[4].max(frame.saturating_sub(e.written));
        }
        if e.looks > 0 || mapped || e.flags & FLAG_SOON != 0 {
            let checked_pos = if again {
                if let Some(&checked) = checked_map.get(&e.index) {
                    let pos = due.checked.len() as u32;
                    due.checked.push(checked);
                    pos
                } else {
                    NO_CHECKED
                }
            } else {
                NO_CHECKED
            };
            due.again.push((e.index, e.write, checked_pos));
        } else {
            due.fresh.push((e.index, e.write));
        }
    };
    for (_, bucket) in self.by_due.range(..=frame) {
        for e in bucket {
            push_entry(e);
        }
    }
    // Wake held slots with `e.due > frame` that a shader sampled recently.
    for (&index, &write) in held {
        if let Some(e) = self.entry(index)
            && e.write == write
            && e.due > frame
            && sampled_wake(index)
        {
            push_entry(e);
        }
    }
    c
}

pub(crate) fn census(&self, frame: u64) -> [u64; 6] {
    let mut c = [self.len as u64, 0, self.counts[0], self.counts[1], 0, self.counts[2]];
    for (_, bucket) in self.by_due.range(..=frame) {
        c[1] += bucket.len() as u64;
        for e in bucket {
            if e.flags & FLAG_CHECKED == 0 {
                c[4] = c[4].max(frame.saturating_sub(e.written));
            }
        }
    }
    c
}

pub(crate) fn all_due(&self, frame: u64) -> Vec<(u32, bool)> {
    let mut out = Vec::new();
    for (_, bucket) in self.by_due.range(..=frame) {
        out.reserve(bucket.len());
        for e in bucket {
            out.push((e.index, e.flags & (FLAG_MAPPED | FLAG_CHECKED) != 0));
        }
    }
    out
}
}
