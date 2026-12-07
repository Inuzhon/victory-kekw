use super::*;

impl Slots {
pub(crate) fn new(count: usize) -> Self {
    let mut bits = Vec::new();
    bits.resize_with(count.div_ceil(64), Default::default);
    Slots(bits)
}

pub(crate) fn put(&self, slot: u32) {
    if let Some(bits) = self.0.get(slot as usize / 64) {
        let bit = 1u64 << (slot % 64);
        if bits.load(std::sync::atomic::Ordering::Acquire) & bit == 0 {
            bits.fetch_or(bit, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

pub(crate) fn contains(&self, slot: u32) -> bool {
    self.0.get(slot as usize / 64).is_some_and(|bits| {
        bits.load(Ordering::Acquire) & (1 << (slot % 64)) != 0
    })
}

/// Whether it was there.
pub(crate) fn remove(&self, slot: u32) -> bool {
    use std::sync::atomic::Ordering::{AcqRel, Acquire};
    let bit = 1 << (slot % 64);
    self.0.get(slot as usize / 64).is_some_and(|bits| {
        bits.load(Acquire) & bit != 0 && bits.fetch_and(!bit, AcqRel) & bit != 0
    })
}

pub(crate) fn of(n: usize, mut bits: u64, out: &mut Vec<u32>, which: &impl Fn(u32) -> bool) {
    while bits != 0 {
        let slot = n as u32 * 64 + bits.trailing_zeros();
        bits &= bits - 1;
        if which(slot) {
            out.push(slot);
        }
    }
}

/// Those selected by the word mask and predicate, in slot order.
pub(crate) fn selected(&self, mask: u64, which: impl Fn(u32) -> bool) -> Vec<u32> {
    let mut out = Vec::new();
    for (n, bits) in self.0.iter().enumerate() {
        Self::of(n, bits.load(std::sync::atomic::Ordering::Acquire) & mask, &mut out, &which);
    }
    out
}

pub(crate) fn partition(&self, part: u32, parts: u32) -> Vec<u32> {
    if parts.is_power_of_two() && parts <= 64 && part < parts {
        // The same positions belong to this partition in every 64-slot word.
        let mask = (part..64).step_by(parts as usize).fold(0, |bits, i| bits | (1u64 << i));
        return self.selected(mask, |_| true);
    }
    self.selected(u64::MAX, |slot| slot % parts == part)
}

pub(crate) fn all(&self, which: impl Fn(u32) -> bool) -> Vec<u32> {
    self.selected(u64::MAX, which)
}

/// All of them, and none is left.
pub(crate) fn take(&self) -> Vec<u32> {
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
pub(crate) fn new(count: usize) -> Self {
    let mut keys = Vec::new();
    keys.resize_with(count, Default::default);
    Made { keys, locks: [const { Mutex::new(()) }; Self::LOCKS] }
}

/// The lock slot `index` is made under. Neighbours have different ones.
pub(crate) fn lock(&self, index: u32) -> std::sync::MutexGuard<'_, ()> {
    self.locks[index as usize % Self::LOCKS].lock().unwrap_or_else(|e| e.into_inner())
}

/// [`Made::lock`] if no other thread holds it now; `None` if one does.
pub(crate) fn try_lock(&self, index: u32) -> Option<std::sync::MutexGuard<'_, ()>> {
    match self.locks[index as usize % Self::LOCKS].try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

pub(crate) fn get(&self, index: u32) -> Option<u64> {
    Some(self.keys.get(index as usize)?.load(std::sync::atomic::Ordering::Acquire))
}

/// Under the slot's lock.
pub(crate) fn set(&self, index: u32, key: u64) {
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
pub(crate) fn bytes(&mut self, desc: &[u32; 14]) -> Option<u64> {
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
pub(crate) fn overlapping(&self, start: u64, end: u64) -> Vec<u64> {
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
pub(crate) fn note(&mut self, index: u32, start: u64, end: u64, newer: bool) -> Vec<u32> {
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
pub(crate) fn shows(&mut self, index: u32, first: u32, end: u64) {
    self.first.insert(index, (first, end));
}

/// Whether slot `index`'s view is read from memory at or past `start`.
pub(crate) fn reaches(&self, index: u32, start: u64) -> bool {
    self.first.get(&index).is_none_or(|&(_, end)| end > start)
}

/// The lowest level a view of the texture at `start` starts at.
pub(crate) fn first_viewed(&self, start: u64) -> Option<u32> {
    self.by_start.get(&start)?.1.iter().filter_map(|slot| self.first.get(slot)).map(|&(first, _)| first).min()
}

/// The first span that starts inside `[start, end)` past the first
/// [`HEAD`] bytes of it.
pub(crate) fn next_start(&self, start: u64, end: u64) -> Option<u64> {
    self.by_start.range(start.saturating_add(HEAD)..end).next().map(|(at, _)| *at)
}

/// The slots that hold a view of the texture at `start`.
pub(crate) fn slots_at(&self, start: u64) -> Vec<u32> {
    self.by_start.get(&start).map(|span| span.1.iter().copied().collect()).unwrap_or_default()
}

/// Slot `index` holds no placed texture view any more.
pub(crate) fn forget(&mut self, index: u32) {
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
pub(crate) fn slots_in(&self, start: u64, end: u64) -> Vec<u32> {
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
pub(crate) fn slots_holding(&self, start: u64, end: u64) -> Vec<u32> {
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
