use super::*;

impl Slots {
pub(super) fn new(count: usize) -> Self {
    let mut bits = Vec::new();
    bits.resize_with(count.div_ceil(64), Default::default);
    Slots(bits)
}

pub(super) fn put(&self, slot: u32) {
    if let Some(bits) = self.0.get(slot as usize / 64) {
        let bit = 1u64 << (slot % 64);
        if bits.load(std::sync::atomic::Ordering::Acquire) & bit == 0 {
            bits.fetch_or(bit, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

pub(super) fn contains(&self, slot: u32) -> bool {
    self.0.get(slot as usize / 64).is_some_and(|bits| {
        bits.load(Ordering::Acquire) & (1 << (slot % 64)) != 0
    })
}

/// Whether it was there.
pub(super) fn remove(&self, slot: u32) -> bool {
    use std::sync::atomic::Ordering::{AcqRel, Acquire};
    let bit = 1 << (slot % 64);
    self.0.get(slot as usize / 64).is_some_and(|bits| {
        bits.load(Acquire) & bit != 0 && bits.fetch_and(!bit, AcqRel) & bit != 0
    })
}

pub(super) fn of(n: usize, mut bits: u64, out: &mut Vec<u32>, which: &impl Fn(u32) -> bool) {
    while bits != 0 {
        let slot = n as u32 * 64 + bits.trailing_zeros();
        bits &= bits - 1;
        if which(slot) {
            out.push(slot);
        }
    }
}

/// Those selected by the word mask and predicate, in slot order.
pub(super) fn selected(&self, mask: u64, which: impl Fn(u32) -> bool) -> Vec<u32> {
    let mut out = Vec::new();
    for (n, bits) in self.0.iter().enumerate() {
        Self::of(n, bits.load(std::sync::atomic::Ordering::Acquire) & mask, &mut out, &which);
    }
    out
}

pub(super) fn partition(&self, part: u32, parts: u32) -> Vec<u32> {
    if parts.is_power_of_two() && parts <= 64 && part < parts {
        // The same positions belong to this partition in every 64-slot word.
        let mask = (part..64).step_by(parts as usize).fold(0, |bits, i| bits | (1u64 << i));
        return self.selected(mask, |_| true);
    }
    self.selected(u64::MAX, |slot| slot % parts == part)
}

pub(super) fn all(&self, which: impl Fn(u32) -> bool) -> Vec<u32> {
    self.selected(u64::MAX, which)
}

/// All of them, and none is left.
pub(super) fn take(&self) -> Vec<u32> {
    use std::sync::atomic::Ordering::{AcqRel, Acquire};
    let mut out = Vec::new();
    for (n, bits) in self.0.iter().enumerate() {
        if bits.load(Acquire) != 0 {
            Self::of(n, bits.swap(0, AcqRel), &mut out, &|_| true);
        }
    }
    out
}
}


impl Made {
pub(super) fn new(count: usize) -> Self {
    let mut keys = Vec::new();
    keys.resize_with(count, Default::default);
    Made { keys, locks: [const { Mutex::new(()) }; Self::LOCKS] }
}

/// The lock slot `index` is made under. Neighbours have different ones.
pub(super) fn lock(&self, index: u32) -> std::sync::MutexGuard<'_, ()> {
    self.locks[index as usize % Self::LOCKS].lock().unwrap_or_else(|e| e.into_inner())
}

/// [`Made::lock`] if no other thread holds it now; `None` if one does.
pub(super) fn try_lock(&self, index: u32) -> Option<std::sync::MutexGuard<'_, ()>> {
    match self.locks[index as usize % Self::LOCKS].try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

pub(super) fn get(&self, index: u32) -> Option<u64> {
    Some(self.keys.get(index as usize)?.load(std::sync::atomic::Ordering::Acquire))
}

/// Under the slot's lock.
pub(super) fn set(&self, index: u32, key: u64) {
    if let Some(k) = self.keys.get(index as usize) {
        k.store(key, std::sync::atomic::Ordering::Release);
    }
}
}


impl PendingListFlip {
pub(crate) fn index(&self) -> u32 {
    self.flip.index
}

pub(crate) fn handle(&self) -> u64 {
    self.flip.handle
}

pub(crate) fn key(&self) -> u64 {
    self.flip.key
}
}


impl Spans {
/// The bytes of title memory a placed texture with the resource
/// description `desc` takes (`crate::resource::placed_bytes`).
pub(super) fn bytes(&mut self, desc: &[u32; 14]) -> Option<u64> {
    if let Some(&known) = self.sizes.get(desc) {
        return known;
    }
    let bytes = crate::resource::placed_bytes(desc);
    self.sizes.insert(*desc, bytes);
    bytes
}

/// The starts of the spans that overlap `[start, end)`, each taken to
/// end where the next one starts: the last span that starts before
/// `start`, if it reaches past it at full size, and every span that
/// starts inside.
pub(super) fn overlapping(&self, start: u64, end: u64) -> Vec<u64> {
    let before = self
        .by_start
        .range(..start)
        .next_back()
        .filter(|(_, span)| span.0 > start)
        .map(|(at, _)| *at);
    before.into_iter().chain(self.by_start.range(start..end).map(|(at, _)| *at)).collect()
}

/// Slot `index` holds a view of a texture in `[start, end)`. `newer`:
/// the title wrote it now, so the slots whose views cannot be there
/// with it ([`Rule`]) are stale: they are returned, and forgotten.
/// Otherwise (a draw made the slot from what it held), and under
/// [`Rule::Never`], a view that clashes with other spans is left out.
pub(super) fn note(&mut self, index: u32, start: u64, end: u64, newer: bool) -> Vec<u32> {
    let same = |span: Option<&(u64, std::collections::BTreeSet<u32>)>| span.is_some_and(|s| s.0 == end);
    if self.by_slot.get(&index) == Some(&start) && same(self.by_start.get(&start)) {
        return Vec::new();
    }
    self.forget(index);
    // A view at address 0 describes no memory (the title writes views of
    // nothing, each with its own size): nothing can be there with it,
    // and it takes no other view's place.
    if end <= start || start == 0 {
        return Vec::new();
    }
    let rule = self.rule;
    // The spans the view cannot be there with.
    let clashing: Vec<u64> = match rule {
        Rule::Start => self
            .by_start
            .range(start.saturating_sub(HEAD - 1)..start.saturating_add(HEAD))
            .filter(|&(&at, span)| heads_meet(at, span.0, start, end))
            .map(|(at, _)| *at)
            .collect(),
        Rule::Overlap | Rule::Never => self.overlapping(start, end),
    };
    let mut stale = Vec::new();
    for at in clashing {
        if at == start && same(self.by_start.get(&at)) {
            continue;
        }
        if !newer || rule == Rule::Never {
            return stale;
        }
        if let Some((old_end, slots)) = self.by_start.remove(&at) {
            // The first of them are said with both spans, to tell a
            // replacement from a neighbour in one launch's log.
            static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 48 {
                tracing::info!(
                    slot = index,
                    start = format_args!("{start:#x}"),
                    end = format_args!("{end:#x}"),
                    stale_start = format_args!("{at:#x}"),
                    stale_end = format_args!("{old_end:#x}"),
                    stale_slots = slots.len(),
                    rule = ?rule,
                    "a placed texture view makes older views of other memory stale"
                );
            }
            for slot in slots {
                self.by_slot.remove(&slot);
                stale.push(slot);
            }
        }
    }
    self.by_start.entry(start).or_insert_with(|| (end, Default::default())).1.insert(index);
    self.by_slot.insert(index, start);
    stale
}

/// The view in slot `index` starts at level `first` of its texture; the
/// memory of that and the smaller levels ends at `end`.
pub(super) fn shows(&mut self, index: u32, first: u32, end: u64) {
    self.first.insert(index, (first, end));
}

/// Whether slot `index`'s view is read from memory at or past `start`.
pub(super) fn reaches(&self, index: u32, start: u64) -> bool {
    self.first.get(&index).is_none_or(|&(_, end)| end > start)
}

/// The lowest level a view of the texture at `start` starts at.
pub(super) fn first_viewed(&self, start: u64) -> Option<u32> {
    self.by_start.get(&start)?.1.iter().filter_map(|slot| self.first.get(slot)).map(|&(first, _)| first).min()
}

/// The first span that starts inside `[start, end)` past the first
/// [`HEAD`] bytes of it.
pub(super) fn next_start(&self, start: u64, end: u64) -> Option<u64> {
    self.by_start.range(start.saturating_add(HEAD)..end).next().map(|(at, _)| *at)
}

/// The slots that hold a view of the texture at `start`.
pub(super) fn slots_at(&self, start: u64) -> Vec<u32> {
    self.by_start.get(&start).map(|span| span.1.iter().copied().collect()).unwrap_or_default()
}

/// Slot `index` holds no placed texture view any more.
pub(super) fn forget(&mut self, index: u32) {
    self.first.remove(&index);
    let Some(start) = self.by_slot.remove(&index) else {
        return;
    };
    if let Some(span) = self.by_start.get_mut(&start) {
        span.1.remove(&index);
        if span.1.is_empty() {
            self.by_start.remove(&start);
        }
    }
}

/// The slots whose texture's memory overlaps `[start, end)`.
pub(super) fn slots_in(&self, start: u64, end: u64) -> Vec<u32> {
    self.overlapping(start, end)
        .iter()
        .filter_map(|at| self.by_start.get(at))
        .flat_map(|span| span.1.iter().copied())
        .filter(|&slot| self.reaches(slot, start))
        .collect()
}

/// The slots of the textures that hold bytes of `[start, end)`, for a
/// write there: as [`Spans::slots_in`], but when a texture starts at
/// `start` itself the one before it is left out (it ends where that
/// one starts, and a request that fills a texture begins at its first
/// byte: `slots_in` would name its neighbour with every such write).
pub(super) fn slots_holding(&self, start: u64, end: u64) -> Vec<u32> {
    if end <= start {
        return Vec::new();
    }
    let before = if self.by_start.contains_key(&start) {
        None
    } else {
        self.by_start.range(..start).next_back().filter(|(_, span)| span.0 > start).map(|(_, span)| span)
    };
    before
        .into_iter()
        .chain(self.by_start.range(start..end).map(|(_, span)| span))
        .flat_map(|span| span.1.iter().copied())
        .filter(|&slot| self.reaches(slot, start))
        .collect()
}
}


impl RemapQueue {
pub(super) const fn new() -> Self {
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
pub(super) fn record(&mut self, start: u64, end: u64, limit: usize) -> bool {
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
pub(super) fn snapshot(&mut self, cursor: u64) -> Option<Vec<(u64, u64)>> {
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
pub(super) fn new(count: usize) -> Self {
    QueueMarks {
        slots: (0..count).map(|_| std::sync::atomic::AtomicU64::new(0)).collect(),
        writes: std::sync::atomic::AtomicU64::new(0),
        has_held: std::sync::atomic::AtomicBool::new(false),
    }
}

/// Under the queue's lock: slot `index` holds the entry of write
/// `write` (0: none).
pub(super) fn set(&self, index: u32, write: u64) {
    if let Some(mark) = self.slots.get(index as usize) {
        mark.store(write, std::sync::atomic::Ordering::Release);
    }
}

/// The write of slot `index`'s entry (0: none); `None`: not known here
/// (past the marks), the queue knows.
pub(super) fn get(&self, index: u32) -> Option<u64> {
    Some(self.slots.get(index as usize)?.load(std::sync::atomic::Ordering::Acquire))
}

/// Under the queue's lock: records the latest write counter.
pub(super) fn note_write(&self, write: u64) {
    self.writes.store(write, std::sync::atomic::Ordering::Release);
}

/// The queue's write counter, read without its lock.
pub(super) fn writes(&self) -> u64 {
    self.writes.load(std::sync::atomic::Ordering::Acquire)
}

/// Under the queue's lock: records whether any slots are held back.
pub(super) fn set_held(&self, held: bool) {
    toggle_held_counter(&self.has_held, &HELD_HEAPS, held);
}

/// Whether any slots are currently held back for lack of card room.
pub(super) fn has_held(&self) -> bool {
    self.has_held.load(std::sync::atomic::Ordering::Acquire)
}
}


impl DueBuckets {
#[inline]
pub(super) fn add_count(&mut self, e: &Entry) {
    if let Some(k) = entry_census_kind(e) {
        self.counts[k] += 1;
    }
}

#[inline]
pub(super) fn sub_count(&mut self, e: &Entry) {
    if let Some(k) = entry_census_kind(e) {
        self.counts[k] -= 1;
    }
}

pub(super) fn recycle_bucket(&mut self, mut bucket: Vec<Entry>) {
    if bucket.capacity() > 0 && bucket.capacity() <= Self::MAX_SPARE_CAP {
        bucket.clear();
        let replace = self.spare.as_ref().is_none_or(|cur| bucket.capacity() > cur.capacity());
        if replace {
            self.spare = Some(bucket);
        }
    }
}

pub(super) fn push_into_due(&mut self, due: u64, entry: Entry) {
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

pub(super) fn remove_from_due(&mut self, due: u64, pos: u32) -> Entry {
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

pub(super) fn entry(&self, index: u32) -> Option<&Entry> {
    let &(due, pos) = self.by_slot.get(&index)?;
    Some(&self.by_due.get(&due)?[pos as usize])
}

pub(super) fn contains(&self, index: u32) -> bool {
    self.by_slot.contains_key(&index)
}

pub(super) fn has_same(&self, index: u32, write: u64) -> bool {
    self.entry(index).is_some_and(|e| e.write == write)
}

/// Inserts or overwrites `entry` for `index`. Returns the previous entry's
/// flags (`0` if newly inserted) so the caller can clear cold side maps.
pub(super) fn put(&mut self, index: u32, entry: Entry) -> u8 {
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

pub(super) fn take_out(&mut self, index: u32) -> Option<Entry> {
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
pub(super) fn update_same(&mut self, index: u32, write: u64, f: impl FnOnce(&mut Entry)) -> bool {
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

pub(super) fn collect_due_and_census(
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

pub(super) fn census(&self, frame: u64) -> [u64; 6] {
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

pub(super) fn all_due(&self, frame: u64) -> Vec<(u32, bool)> {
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


impl TextureQueue {
/// An empty queue whose marks are `marks` (default flat storage).
#[cfg(test)]
pub(super) fn with_marks(marks: std::sync::Arc<QueueMarks>) -> Self {
    Self::with_marks_and_index(marks, false)
}

/// An empty queue whose marks are `marks`, optionally indexed by `due`
/// frame (`VICTORY_DUE_INDEX=1`).
pub(super) fn with_marks_and_index(marks: std::sync::Arc<QueueMarks>, indexed: bool) -> Self {
    TextureQueue {
        marks,
        due_buckets: indexed.then(DueBuckets::default),
        ..Default::default()
    }
}

pub(super) fn entry(&self, index: u32) -> Option<&Entry> {
    if let Some(buckets) = &self.due_buckets {
        return buckets.entry(index);
    }
    let &pos = self.by_slot.get(&index)?;
    Some(&self.entries[pos as usize])
}

pub(super) fn contains(&self, index: u32) -> bool {
    if let Some(buckets) = &self.due_buckets {
        buckets.contains(index)
    } else {
        self.by_slot.contains_key(&index)
    }
}

/// Slot `index` holds fresh `entry` (`flags == 0`) now.
pub(super) fn put(&mut self, index: u32, entry: Entry) {
    debug_assert_eq!(entry.index, index);
    debug_assert_eq!(entry.flags, 0);
    self.marks.set(index, entry.write);
    if let Some(buckets) = &mut self.due_buckets {
        let old_flags = buckets.put(index, entry);
        if old_flags & FLAG_CHECKED != 0 {
            self.checked.remove(&index);
        }
        if old_flags & FLAG_MAPPED != 0 {
            self.mapped.remove(&index);
        }
        return;
    }
    if let Some(&pos) = self.by_slot.get(&index) {
        let slot = &mut self.entries[pos as usize];
        let old_flags = slot.flags;
        *slot = entry;
        if old_flags & FLAG_CHECKED != 0 {
            self.checked.remove(&index);
        }
        if old_flags & FLAG_MAPPED != 0 {
            self.mapped.remove(&index);
        }
    } else {
        let pos = self.entries.len() as u32;
        self.entries.push(entry);
        self.by_slot.insert(index, pos);
    }
}

/// Slot `index` leaves the queue; whether it was there.
pub(super) fn take_out(&mut self, index: u32) -> bool {
    let removed = if let Some(buckets) = &mut self.due_buckets {
        let Some(removed) = buckets.take_out(index) else {
            return false;
        };
        removed
    } else {
        let Some(pos) = self.by_slot.remove(&index) else {
            return false;
        };
        let removed = self.entries.swap_remove(pos as usize);
        debug_assert_eq!(removed.index, index);
        if let Some(moved) = self.entries.get(pos as usize) {
            self.by_slot.insert(moved.index, pos);
        }
        removed
    };
    if removed.flags & FLAG_CHECKED != 0 {
        self.checked.remove(&index);
    }
    if removed.flags & FLAG_MAPPED != 0 {
        self.mapped.remove(&index);
    }
    self.marks.set(index, 0);
    true
}

/// A texture view was written into slot `index` in `frame`, due from
/// frame `due`. `seen`: it was not written, a draw or the pass made
/// the host slot from a view the queue may hold already, which then
/// stays as it is.
pub(super) fn written(&mut self, index: u32, frame: u64, due: u64, seen: bool) {
    let _ = self.written_returning(index, frame, due, seen);
}

pub(super) fn written_returning(&mut self, index: u32, frame: u64, due: u64, seen: bool) -> Option<u64> {
    if seen && self.contains(index) {
        return None;
    }
    self.writes += 1;
    let write = self.writes;
    self.marks.note_write(write);
    self.put(index, Entry { due, written: frame, write, index, looks: 0, flags: 0 });
    Some(write)
}

pub(super) fn remove(&mut self, index: u32) {
    self.take_out(index);
}

/// Up to `max` slots due at `frame`, each with its write number, in
/// the order to serve them:
/// - first the ones looked at before (their memory was not mapped, or
///   only part of it): the look is a query, and memory that has
///   arrived since is what the title streamed in last;
/// - then the others, the newest write first and the oldest next, in
///   turns: slot order served the low slots of a backlog of
///   25,000-40,000 while the textures of the shot on screen waited
///   (run 52: 98% of the drawn pixels had no colour texture in the
///   first 3D frames).
#[cfg(test)]
pub(super) fn due(&self, frame: u64, max: usize) -> Vec<(u32, u64)> {
    let (due, _) = self.due_and_census(frame);
    due.order(max)
}

/// [`TextureQueue::due`]'s slots, not in order yet, and
/// [`TextureQueue::census`], in one look at every slot: what the queue's
/// lock is held for. The order is made after it is let go
/// ([`Due::ordered`]). Ordered under the lock, the queue of some 40,000
/// slots in the first gameplay area kept it 1-5 ms a pass, and the
/// title's recording threads, whose every descriptor copy notes its slot
/// here, waited that long behind it (run timeline, 2026-11-26).
pub(super) fn collect_due_and_census(&self, frame: u64, due: &mut Due) -> [u64; 6] {
    self.collect_due_and_census_with(frame, due, |index| {
        crate::sampled::sampled_lately(index, 30) == Some(true)
    })
}

pub(super) fn collect_due_and_census_with(
    &self,
    frame: u64,
    due: &mut Due,
    mut sampled_wake: impl FnMut(u32) -> bool,
) -> [u64; 6] {
    if let Some(buckets) = &self.due_buckets {
        return buckets.collect_due_and_census(frame, &self.checked, &self.held, due, sampled_wake);
    }
    let mut c = [self.entries.len() as u64, 0, 0, 0, 0, 0];
    for e in &self.entries {
        let mapped = e.flags & FLAG_MAPPED != 0;
        let again = e.flags & FLAG_CHECKED != 0;
        if mapped {
            c[3] += 1;
        } else if again {
            c[5] += 1;
        } else if e.looks > 0 {
            c[2] += 1;
        }
        let wake = e.due > frame
            && self.held.get(&e.index) == Some(&e.write)
            && sampled_wake(e.index);
        if e.due <= frame || wake {
            c[1] += 1;
            if !again {
                c[4] = c[4].max(frame.saturating_sub(e.written));
            }
            if e.looks > 0 || mapped || e.flags & FLAG_SOON != 0 {
                // (Only these can wait for a look again: `recheck`
                // leaves a look, `partly` some bytes mapped; and slots
                // given up as streamed out go first when they come back.)
                let checked_pos = if again {
                    if let Some(&checked) = self.checked.get(&e.index) {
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
        }
    }
    c
}

#[cfg(test)]
pub(super) fn due_and_census(&self, frame: u64) -> (Due, [u64; 6]) {
    let mut due = Due::default();
    let c = self.collect_due_and_census(frame, &mut due);
    (due, c)
}

/// Every queued slot due at `frame`, and whether it was already uploaded
/// (in part, or whole and waiting for another look).
pub(super) fn all_due(&self, frame: u64) -> Vec<(u32, bool)> {
    if let Some(buckets) = &self.due_buckets {
        return buckets.all_due(frame);
    }
    self.entries
        .iter()
        .filter(|e| e.due <= frame)
        .map(|e| (e.index, e.flags & (FLAG_MAPPED | FLAG_CHECKED) != 0))
        .collect()
}

/// Whether slot `index` was already uploaded before (out of the queue, or
/// queued after an upload in part or whole).
pub(super) fn was_uploaded(&self, index: u32) -> bool {
    self.entry(index).is_none_or(|e| e.flags & (FLAG_MAPPED | FLAG_CHECKED) != 0)
}

/// Diagnostic description of slot `index` at `frame`.
#[cfg(feature = "diagnostics")]
pub(super) fn slot_state(&self, index: u32, frame: u64) -> String {
    match self.entry(index) {
        None => "not queued".into(),
        Some(e) => format!(
            "queued due={} written@{} looks={} part_mapped={} recheck={}",
            if e.due <= frame { "now".to_string() } else { format!("@{}", e.due) },
            e.written,
            e.looks,
            self.mapped(index),
            e.flags & FLAG_CHECKED != 0
        ),
    }
}

/// Position of `index` in `self.entries` if it is still the write the pass
/// was handed (flat storage path).
pub(super) fn same_pos(&self, index: u32, write: u64) -> Option<usize> {
    let &pos = self.by_slot.get(&index)?;
    (self.entries[pos as usize].write == write).then_some(pos as usize)
}

/// Mutates slot `index` if its write matches `write`, in either flat or
/// `due_buckets` storage. Returns whether the slot matched.
pub(super) fn update_same(&mut self, index: u32, write: u64, f: impl FnOnce(&mut Entry)) -> bool {
    if let Some(buckets) = &mut self.due_buckets {
        return buckets.update_same(index, write, f);
    }
    let Some(pos) = self.same_pos(index, write) else {
        return false;
    };
    f(&mut self.entries[pos]);
    true
}

/// Slot `index` is up to date: out of the queue until written again.
pub(super) fn done(&mut self, index: u32, write: u64) {
    let _ = self.done_if(index, write);
}

pub(super) fn done_if(&mut self, index: u32, write: u64) -> bool {
    let matched = if let Some(buckets) = &self.due_buckets {
        buckets.has_same(index, write)
    } else {
        self.same_pos(index, write).is_some()
    };
    if matched {
        self.take_out(index);
        true
    } else {
        false
    }
}

/// Nothing to upload at slot `index` now: looked at again after 1, 2,
/// 4, ... frames, at most `most`.
pub(super) fn later(&mut self, index: u32, write: u64, frame: u64, most: u64) {
    let mut clear_checked = false;
    self.update_same(index, write, |e| {
        if e.flags & FLAG_CHECKED != 0 {
            e.flags &= !FLAG_CHECKED;
            clear_checked = true;
        }
        e.due = frame + (1u64 << e.looks.min(16)).min(most.max(1));
        e.looks = e.looks.saturating_add(1);
    });
    if clear_checked {
        self.checked.remove(&index);
    }
}

/// The card has no room for the host copy slot `index` needs: it is
/// not handed out again before frame `due`, or before the card has
/// room again ([`TextureQueue::room`]). Nothing else of it changes: it
/// is not a slot "waiting for its memory", and when it is due it has
/// its old place among the slots never looked at. (It stayed due, so
/// every pass on a full card looked at the same few hundred slots
/// again and stopped there, and the slots behind them were never
/// reached: the ones whose host copy exists and only wants bringing up
/// to date, and the ones whose memory went, which is what lets host
/// copies go and makes room.)
pub(super) fn hold(&mut self, index: u32, write: u64, due: u64) {
    if self.update_same(index, write, |e| e.due = e.due.max(due)) {
        self.held.insert(index, write);
        self.marks.set_held(true);
    }
}

/// The card has room again at `frame`: the slots held back for lack of
/// it are due now, as if they had never been held. Returns how many.
pub(super) fn room(&mut self, frame: u64) -> usize {
    if self.held.is_empty() {
        return 0;
    }
    let held = std::mem::take(&mut self.held);
    self.marks.set_held(false);
    let mut back = 0;
    for (index, write) in held {
        if self.update_same(index, write, |e| e.due = e.due.min(frame)) {
            back += 1;
        }
    }
    back
}

/// Slot `index` was uploaded with `mapped` bytes of its memory there,
/// not all of it: looked at again from frame `due`.
pub(super) fn partly(&mut self, index: u32, write: u64, due: u64, mapped: u64) {
    // A whole-upload fingerprint cannot describe a partial upload.
    let mut clear_checked = false;
    if self.update_same(index, write, |e| {
        if e.flags & FLAG_CHECKED != 0 {
            e.flags &= !FLAG_CHECKED;
            clear_checked = true;
        }
        e.due = due;
        e.looks = 0;
        e.flags |= FLAG_MAPPED;
    }) {
        self.mapped.insert(index, mapped.max(1));
    }
    if clear_checked {
        self.checked.remove(&index);
    }
}

/// Slot `index` was uploaded whole from memory `at` (address, bytes)
/// with fingerprint `print`: looked at again from frame `due`, for a
/// title that fills a texture's memory after it wrote the view (the
/// `looks`-th such look; `uploaded` is the upload's frame).
#[allow(clippy::too_many_arguments)]
pub(super) fn recheck(&mut self, index: u32, write: u64, due: u64, at: (u64, u64), print: u64, looks: u8, uploaded: u64) {
    let mut clear_mapped = false;
    let mut clear_checked = false;
    if self.update_same(index, write, |e| {
        e.due = due;
        e.looks = 1;
        if e.flags & FLAG_MAPPED != 0 {
            e.flags &= !FLAG_MAPPED;
            clear_mapped = true;
        }
        if print != 0 {
            e.flags |= FLAG_CHECKED;
        } else if e.flags & FLAG_CHECKED != 0 {
            e.flags &= !FLAG_CHECKED;
            clear_checked = true;
        }
    }) {
        if clear_mapped {
            self.mapped.remove(&index);
        }
        if print != 0 {
            self.checked.insert(index, (at.0, at.1, print, looks, uploaded));
        } else if clear_checked {
            self.checked.remove(&index);
        }
    }
}

/// What [`TextureQueue::recheck`] noted of slot `index`, if it is
/// waiting for such a look.
pub(super) fn checked(&self, index: u32) -> Option<(u64, u64, u64, u8, u64)> {
    self.checked.get(&index).copied()
}

/// The memory slot `index`'s texture lies in was mapped, unmapped or
/// written in `frame`: the slot is looked at from frame `due` as one
/// written now, whatever was known of it (a pass at work on it does
/// not take it out).
pub(super) fn changed(&mut self, index: u32, frame: u64, due: u64) {
    self.writes += 1;
    let write = self.writes;
    self.marks.note_write(write);
    let due = self.entry(index).map_or(due, |e| e.due.min(due));
    self.put(index, Entry { due, written: frame, write, index, looks: 0, flags: 0 });
}

/// [`TextureQueue::changed`] of a slot given up as streamed out whose
/// memory came back: taken first by the next pass that has it due.
pub(super) fn changed_soon(&mut self, index: u32, frame: u64, due: u64) {
    self.changed(index, frame, due);
    let write = self.writes;
    self.update_same(index, write, |e| e.flags |= FLAG_SOON);
}

/// Bytes of slot `index`'s memory that were mapped at its last upload
/// (0: not uploaded, or all of it was).
pub(super) fn mapped(&self, index: u32) -> u64 {
    self.mapped.get(&index).copied().unwrap_or(0)
}

/// For the frame line (made with the slots due, by
/// [`TextureQueue::collect_due_and_census`]): slots in the queue; of them due at `frame`;
/// waiting for their memory (looked at, never uploaded); uploaded in
/// part; the frames the oldest due one not uploaded yet has waited
/// since its write; and the slots uploaded whole that wait for a look
/// again ([`TextureQueue::recheck`]). (Those were counted as waiting
/// for their memory, and their writes as the oldest: 19,023 of a
/// cutscene's 19,277 "waiting for their memory" were such slots,
/// coolfox-20261126-223059 17:02:04, where 1,700 looks in all had found
/// memory not there.)
pub(super) fn census(&self, frame: u64) -> [u64; 6] {
    if let Some(buckets) = &self.due_buckets {
        return buckets.census(frame);
    }
    let mut c = [self.entries.len() as u64, 0, 0, 0, 0, 0];
    for e in &self.entries {
        let mapped = e.flags & FLAG_MAPPED != 0;
        let again = e.flags & FLAG_CHECKED != 0;
        if mapped {
            c[3] += 1;
        } else if again {
            c[5] += 1;
        } else if e.looks > 0 {
            c[2] += 1;
        }
        if e.due <= frame {
            c[1] += 1;
            if !again {
                c[4] = c[4].max(frame.saturating_sub(e.written));
            }
        }
    }
    c
}

/// The pass serves slot `index` (as handed out with `write`) in
/// `frame`: if it was not served before (not uploaded in part, not
/// waiting for a look again), counted in [`SERVED`]: at its first look,
/// by the frames it was due and not taken; after looks that found its
/// memory not there, by the frames since its write.
pub(super) fn note_served(&self, index: u32, write: u64, frame: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(e) = self.entry(index).filter(|e| e.write == write) else {
        return;
    };
    if e.flags & (FLAG_MAPPED | FLAG_CHECKED) != 0 {
        return;
    }
    let (which, frames) = if e.looks == 0 {
        (0, frame.saturating_sub(e.due.max(e.written)))
    } else {
        (3, frame.saturating_sub(e.written))
    };
    SERVED[which].fetch_add(1, Relaxed);
    SERVED[which + 1].fetch_add(frames, Relaxed);
    SERVED[which + 2].fetch_max(frames, Relaxed);
}
}


impl Due {
pub(super) fn with_capacity(again: usize, fresh: usize, checked: usize) -> Self {
    Due {
        again: Vec::with_capacity(again),
        fresh: Vec::with_capacity(fresh),
        checked: Vec::with_capacity(checked),
    }
}

/// Up to `max` of them, in the order [`TextureQueue::due`] serves them.
#[cfg(test)]
pub(super) fn order(self, max: usize) -> Vec<(u32, u64)> {
    self.ordered(max).0
}

/// [`Due::order`], and beside it what [`TextureQueue::checked`] said of
/// each when they were taken.
pub(super) fn ordered(self, max: usize) -> (Vec<(u32, u64)>, Vec<Option<Checked>>) {
    self.ordered_with(max, |index| crate::sampled::sampled_lately(index, 60) == Some(true))
}

pub(super) fn ordered_with(
    self,
    max: usize,
    mut hot_slot: impl FnMut(u32) -> bool,
) -> (Vec<(u32, u64)>, Vec<Option<Checked>>) {
    if max == 0 {
        return (Vec::new(), Vec::new());
    }
    let Due { mut again, mut fresh, checked } = self;
    let cap = (again.len() + fresh.len()).min(max);
    let mut order: Vec<(u32, u64)> = Vec::with_capacity(cap);
    let mut known: Vec<Option<Checked>> = Vec::with_capacity(cap);

    // Missing or un-uploaded textures that shaders sampled recently go
    // first so speculative fingerprint rechecks (`FLAG_CHECKED`) never
    // starve visible scene textures out of a time-bounded pass.
    let mut hot = Vec::new();
    fresh.retain(|&(index, write)| {
        if hot_slot(index) {
            hot.push((index, write));
            false
        } else {
            true
        }
    });
    again.retain(|&(index, write, checked_pos)| {
        if checked_pos == NO_CHECKED && hot_slot(index) {
            hot.push((index, write));
            false
        } else {
            true
        }
    });
    if !hot.is_empty() {
        if hot.len() > max {
            hot.select_nth_unstable_by_key(max, |e| std::cmp::Reverse(e.1));
            hot.truncate(max);
        }
        hot.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
        order.extend(hot);
        known.resize(order.len(), None);
    }

    let need = max - order.len();
    if need > 0 && !again.is_empty() {
        // By the number of the write, counted over the run.
        if again.len() > need {
            again.select_nth_unstable_by_key(need, |e| std::cmp::Reverse(e.1));
            again.truncate(need);
        }
        again.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
        for &(index, write, checked_pos) in &again {
            order.push((index, write));
            known.push((checked_pos != NO_CHECKED).then(|| checked[checked_pos as usize]));
        }
    }

    let need = max - order.len();
    if need > 0 && !fresh.is_empty() {
        if fresh.len() > need {
            // Only select the `top_n` newest and `bot_n` oldest entries
            // instead of sorting the entire fresh backlog.
            let top_n = need.div_ceil(2);
            let bot_n = need / 2;
            fresh.select_nth_unstable_by_key(top_n, |e| std::cmp::Reverse(e.1));
            let (top, rest) = fresh.split_at_mut(top_n);
            top.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
            if bot_n > 0 {
                rest.select_nth_unstable_by_key(bot_n, |e| e.1);
                let bot = &mut rest[..bot_n];
                bot.sort_unstable_by_key(|e| e.1);
                for i in 0..bot_n {
                    order.push(top[i]);
                    order.push(bot[i]);
                }
            }
            if top_n > bot_n {
                order.push(top[bot_n]);
            }
        } else {
            fresh.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
            let (mut new, mut old) = (0, fresh.len());
            while new < old && order.len() < max {
                order.push(fresh[new]);
                new += 1;
                if new < old && order.len() < max {
                    old -= 1;
                    order.push(fresh[old]);
                }
            }
        }
    }
    known.resize(order.len(), None);
    (order, known)
}
}


impl QueueOp {
pub(super) fn index(self) -> u32 {
    match self {
        QueueOp::Write { index, .. } | QueueOp::RemoveIf { index, .. } => index,
    }
}
}


impl QueueBatch {
pub(super) fn has_slot(&self, index: u32) -> bool {
    let bit = 1u64 << (index & 63);
    self.seen_bits & bit != 0 && self.ops.iter().any(|op| op.index() == index)
}

pub(super) fn push(&mut self, host: &HostHeap, op: QueueOp) {
    self.seen_bits |= 1u64 << (op.index() & 63);
    self.ops.push(op);
    if self.ops.len() >= queue_batch_max() {
        self.flush(host);
    }
}

pub(super) fn apply(&mut self, textures: &mut TextureQueue, slot_state: &[std::sync::atomic::AtomicU32]) {
    use std::sync::atomic::Ordering::{Acquire, SeqCst};
    #[derive(Clone, Copy)]
    enum Applied {
        Write { index: u32, state: u32, write: u64 },
        Remove { index: u32, state: u32, frame: u64 },
    }
    let verify = |applied: &mut [Option<Applied>; Self::LIMIT], count: &mut usize, textures: &mut TextureQueue| {
        if *count == 0 {
            return;
        }
        std::sync::atomic::fence(SeqCst);
        for item in applied[..*count].iter().flatten().copied() {
            match item {
                Applied::Write { index, state, write } => {
                    if let Some(a) = slot_state.get(index as usize) {
                        let after = a.load(Acquire);
                        if after != state && after & 1 == 0 {
                            textures.done(index, write);
                        }
                    }
                }
                Applied::Remove { index, state, frame } => {
                    if let Some(a) = slot_state.get(index as usize) {
                        let after = a.load(Acquire);
                        if after != state && after & 1 != 0 {
                            textures.written(index, frame, 0, false);
                        }
                    }
                }
            }
        }
        *count = 0;
    };
    self.seen_bits = 0;
    let mut applied = [None; Self::LIMIT];
    let mut count = 0usize;
    for op in self.ops.drain(..) {
        let atom = slot_state.get(op.index() as usize);
        match op {
            QueueOp::Write { index, state, frame, due, seen } => {
                if atom.is_some_and(|a| a.load(Acquire) != state) {
                    continue;
                }
                if let Some(write) = textures.written_returning(index, frame, due, seen)
                    && atom.is_some()
                {
                    applied[count] = Some(Applied::Write { index, state, write });
                    count += 1;
                }
            }
            QueueOp::RemoveIf { index, state, write, frame } => {
                if atom.is_some_and(|a| a.load(Acquire) != state) {
                    continue;
                }
                if textures.done_if(index, write) && atom.is_some() {
                    applied[count] = Some(Applied::Remove { index, state, frame });
                    count += 1;
                }
            }
        }
        if count == Self::LIMIT {
            verify(&mut applied, &mut count, textures);
        }
    }
    verify(&mut applied, &mut count, textures);
}

pub(crate) fn flush(&mut self, host: &HostHeap) {
    if self.ops.is_empty() {
        return;
    }
    let mut textures = host.queue(super::super::queue_site::WRITE);
    self.apply(&mut textures, &host.slot_state);
}
}


impl<'a> QueueFlusher<'a> {
pub(crate) fn new(host: &'a HostHeap) -> Self {
    QueueFlusher { host, batch: QueueBatch::default() }
}

pub(crate) fn same_host(&self, host: &HostHeap) -> bool {
    std::ptr::eq(self.host, host)
}

pub(crate) fn mirror(&mut self, index: u32, handle: u64, for_draw: bool) -> Option<View> {
    self.host.mirror_batched(index, handle, for_draw, &mut self.batch)
}

pub(crate) fn mirror_tabled(&mut self, index: u32, handle: u64) -> Option<(View, bool)> {
    self.host.mirror_tabled_batched(index, handle, &mut self.batch)
}

/// [`HostHeap::mirror_for_pass`], batched as [`QueueFlusher::mirror`].
pub(crate) fn mirror_for_pass(&mut self, index: u32, handle: u64) -> Option<View> {
    if !crate::asked_for!("VICTORY_HEAP_LOOK_QUIET") {
        return self.mirror(index, handle, true);
    }
    FOR_PASS.set(true);
    let view = self.mirror(index, handle, true);
    FOR_PASS.set(false);
    view
}
}
