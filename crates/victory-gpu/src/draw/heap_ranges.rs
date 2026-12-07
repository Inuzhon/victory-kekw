use super::*;

impl<T> HeapRanges<T> {
pub(super) fn clear(&mut self) {
    self.index.fill(u32::MAX);
    self.dense.clear();
}

pub(super) fn remove(&mut self, slot: usize) {
    let Some(idx) = self.position(slot) else {
        return;
    };
    self.index[slot] = u32::MAX;
    self.dense.swap_remove(idx);
    if let Some((moved_slot, _)) = self.dense.get(idx) {
        self.index[*moved_slot as usize] = idx as u32;
    }
}

pub(super) fn position(&mut self, slot: usize) -> Option<usize> {
    let idx = *self.index.get(slot)?;
    if idx == u32::MAX {
        return None;
    }
    let position = idx as usize;
    if self.dense.get(position).is_some_and(|(owner, _)| *owner as usize == slot) {
        Some(position)
    } else {
        self.rebuild_index(slot, idx)
    }
}

/// The dense entries also carry their slots, so a bad position can be
/// repaired without discarding the other buffer ranges.
#[cold]
pub(super) fn rebuild_index(&mut self, slot: usize, invalid: u32) -> Option<usize> {
    static REBUILDS: AtomicU64 = AtomicU64::new(0);
    if REBUILDS.fetch_add(1, Ordering::Relaxed) < 8 {
        tracing::warn!(slot, position = invalid, ranges = self.dense.len(), "rebuilding buffer view index");
    }
    self.index.fill(u32::MAX);
    for (position, (owner, _)) in self.dense.iter().enumerate() {
        self.index[*owner as usize] = position as u32;
    }
    let repaired = self.index[slot];
    (repaired != u32::MAX).then_some(repaired as usize)
}

pub(super) fn set(&mut self, slot: u32, range: Option<(T, u64, u64)>) {
    let slot_idx = slot as usize;
    let Some(range) = range else {
        self.remove(slot_idx);
        return;
    };
    if slot_idx >= self.index.len() {
        self.index.resize(slot_idx + 1, u32::MAX);
    }
    if let Some(idx) = self.position(slot_idx) {
        self.dense[idx].1 = range;
    } else {
        self.index[slot_idx] = self.dense.len() as u32;
        self.dense.push((slot, range));
    }
}

/// Forgets the slots of one of `parts` parts
/// (`HostHeap::buffer_slots_of`).
pub(super) fn forget_part(&mut self, part: u32, parts: u32) {
    let mut slot = part as usize;
    let step = parts as usize;
    while slot < self.index.len() {
        self.remove(slot);
        slot += step;
    }
}

pub(super) fn ranges(&self) -> impl Iterator<Item = &(T, u64, u64)> {
    self.dense.iter().map(|(_, r)| r)
}

#[cfg(test)]
pub(super) fn is_none(&self, slot: u32) -> bool {
    self.index.get(slot as usize).is_none_or(|&idx| idx == u32::MAX)
}

/// The slots whose kept copy `f` picks.
pub(super) fn slots_where(&self, f: impl Fn(&T) -> bool) -> Vec<u32> {
    let mut slots: Vec<u32> = self.dense.iter().filter(|(_, (copy, ..))| f(copy)).map(|&(slot, _)| slot).collect();
    // (`dense` is in no order once a slot was removed.)
    slots.sort_unstable();
    slots
}
}
