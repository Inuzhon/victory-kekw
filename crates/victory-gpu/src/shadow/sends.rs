use super::*;

impl Flights {
/// Submission `number` declares `range`: counted once for it, however
/// often it declares it.
pub(super) fn declare(&mut self, range: (usize, usize), number: u64) {
    let f = self.0.entry(range).or_insert((0, number));
    if f.0 == 0 || f.1 != number {
        *f = (f.0 + 1, number);
    }
}

/// One submission that declared `ranges` (each once) is copied back:
/// the ranges no other submission still holds, in order.
pub(super) fn done(&mut self, ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut free = Vec::new();
    for range in ranges {
        match self.0.get_mut(range) {
            Some(f) if f.0 > 1 => f.0 -= 1,
            Some(_) => {
                self.0.remove(range);
                free.push(*range);
            }
            // Not counted (declared before anything counted): free.
            None => free.push(*range),
        }
    }
    free.sort_unstable();
    free
}
}


impl SentRuns {
#[cfg(test)]
pub(super) fn note(&mut self, number: u64, ranges: Vec<(usize, usize)>) {
    self.note_joined(number, Arc::new(joined(ranges)));
}

/// `ranges` are in order and joined.
pub(super) fn note_joined(&mut self, number: u64, ranges: DirtyRanges) {
    if ranges.is_empty() {
        return;
    }
    match self.0.iter_mut().find(|s| s.0 == number) {
        Some((_, all)) => {
            let mut merged = Vec::with_capacity(all.len() + ranges.len());
            merged.extend_from_slice(all);
            merged.extend_from_slice(&ranges);
            *all = Arc::new(joined(merged));
        }
        None => self.0.push((number, ranges)),
    }
}

/// Sends up to `number` are of no use any more.
pub(super) fn forget(&mut self, number: u64) {
    self.0.retain(|s| s.0 > number);
}

/// Adds to `out` what sends after `number` took of `[from, to)`.
pub(super) fn near(&self, number: u64, from: usize, to: usize, out: &mut Vec<(usize, usize)>) {
    for (_, ranges) in self.0.iter().filter(|s| s.0 > number) {
        let first = ranges.partition_point(|r| r.1 <= from);
        out.extend(ranges[first..].iter().take_while(|r| r.0 < to).copied());
    }
}

#[cfg(test)]
pub(super) fn of(all: &[(usize, usize, u64)]) -> SentRuns {
    let mut sent = SentRuns::default();
    for &(a, b, number) in all {
        sent.note(number, vec![(a, b)]);
    }
    sent
}
}


impl SnapshotPool {
pub(super) fn take_fit(&mut self, n: usize) -> Option<Vec<u8>> {
    let most = n.saturating_mul(4).max(1 << 20);
    let (index, _) = self.idle
        .iter()
        .enumerate()
        .filter(|(_, v)| v.bytes.capacity() >= n && v.bytes.capacity() <= most)
        .min_by_key(|(_, v)| v.bytes.capacity())?;
    Some(self.idle.swap_remove(index).bytes)
}

/// Returns buffers to release once the caller has unlocked the pool.
pub(super) fn sweep(&mut self, now: u64, pressured: bool, critical: bool) -> Vec<IdleSnapshot> {
    self.critical = critical;
    if critical {
        return std::mem::take(&mut self.idle);
    }
    if !pressured || self.idle.iter().map(|v| v.bytes.capacity()).sum::<usize>() <= SNAPSHOT_WARM_BYTES {
        return Vec::new();
    }

    // Checkout uses swap_remove, so recompute smallest-first order here.
    // Prefer the recent buffer when two capacities match.
    self.idle.sort_unstable_by_key(|v| (v.bytes.capacity(), std::cmp::Reverse(v.returned_ms)));
    let mut warm_bytes = 0usize;
    self.idle.extract_if(.., |v| {
        let next = warm_bytes.saturating_add(v.bytes.capacity());
        if next <= SNAPSHOT_WARM_BYTES {
            warm_bytes = next;
            false
        } else {
            now.saturating_sub(v.returned_ms) >= SNAPSHOT_IDLE_MS
        }
    }).collect()
}
}
