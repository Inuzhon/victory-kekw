use super::*;

impl HostHeap {
/// Up to `max` title slots whose texture view is due at `frame`, each
/// with its write number, in the order to serve them
/// ([`TextureQueue::due`]), and the queue's counts
/// ([`TextureQueue::census`]).
#[cfg(test)]
pub(crate) fn texture_slots_due(&self, frame: u64, max: usize) -> (Vec<(u32, u64)>, [u64; 6]) {
    let (order, _, census) = self.texture_slots_due_known(frame, max);
    (order, census)
}

/// Up to `max` title slots whose texture view is due at `frame`, each
/// with its write number, in the order to serve them
/// ([`TextureQueue::due`]); beside each slot what
/// [`TextureQueue::checked`] said of it then, read in the same take of
/// the lock (the pass asked it slot by slot, under the lock each time);
/// and the queue's counts ([`TextureQueue::census`]).
pub(crate) fn texture_slots_due_known(&self, frame: u64, max: usize) -> (Vec<(u32, u64)>, Vec<Option<Checked>>, [u64; 6]) {
    if max == 0 {
        let census = self.queue(super::super::super::super::queue_site::DUE).census(frame);
        return (Vec::new(), Vec::new(), census);
    }
    let hints = self.due_hints.each_ref().map(|h| h.load(Ordering::Relaxed));
    let mut due = Due::with_capacity(hints[0], hints[1], hints[2]);
    let census = {
        let textures = self.queue(super::super::super::super::queue_site::DUE);
        textures.collect_due_and_census(frame, &mut due)
    };
    let next_hint = |n: usize| if n == 0 { 0 } else { n.saturating_add((n >> 3).max(16)) };
    self.due_hints[0].store(next_hint(due.again.len()), Ordering::Relaxed);
    self.due_hints[1].store(next_hint(due.fresh.len()), Ordering::Relaxed);
    self.due_hints[2].store(next_hint(due.checked.len()), Ordering::Relaxed);
    let (order, known) = due.ordered(max);
    (order, known, census)
}

/// The write of the entry the queue holds for title slot `index`, by its
/// marks (0: none; [`QueueMarks`]); `None`: not known so (ask the queue).
pub(crate) fn texture_slot_write(&self, index: u32) -> Option<u64> {
    if !queue_marks() {
        return None;
    }
    self.marks.get(index)
}

/// A due snapshot may outlive both another pass and a mapping change.
/// Check the current write, fingerprint and due time after claiming it.
pub(crate) fn claim_texture_recheck(
    &self,
    index: u32,
    write: u64,
    frame: u64,
    expected: Checked,
) -> Option<TextureRecheck<'_>> {
    if !self.checking.lock().unwrap_or_else(|e| e.into_inner()).insert(index) {
        return None;
    }
    let claim = TextureRecheck { checking: &self.checking, index };
    let textures = self.queue(super::super::super::super::queue_site::DUE);
    // (Through `entry`, which also finds it with `VICTORY_DUE_INDEX=1`.)
    let entry = textures.entry(index).filter(|e| e.write == write)?;
    let current = entry.due <= frame && textures.checked(index) == Some(expected);
    drop(textures);
    current.then_some(claim)
}

/// Batched form of [`HostHeap::claim_texture_recheck`]: claims up to
/// `candidates.len()` recheck slots under a single `checking` lock and a
/// single [`TextureQueue`] (`DUE`) lock acquisition.
pub(crate) fn claim_texture_rechecks(
    &self,
    candidates: &[(u32, u64, Checked)],
    frame: u64,
) -> Vec<Option<TextureRecheck<'_>>> {
    struct ReleaseRejected<'a> {
        checking: &'a Mutex<std::collections::HashSet<u32>>,
        slots: Vec<u32>,
    }
    impl Drop for ReleaseRejected<'_> {
        fn drop(&mut self) {
            if !self.slots.is_empty() {
                let mut checking = self.checking.lock().unwrap_or_else(|e| e.into_inner());
                for index in self.slots.drain(..) {
                    checking.remove(&index);
                }
            }
        }
    }

    let mut out: Vec<Option<TextureRecheck<'_>>> = (0..candidates.len()).map(|_| None).collect();
    if candidates.is_empty() {
        return out;
    }
    let mut inserted: Vec<(usize, u32, u64, Checked)> = Vec::with_capacity(candidates.len());
    {
        let mut checking = self.checking.lock().unwrap_or_else(|e| e.into_inner());
        for (pos, &(index, write, expected)) in candidates.iter().enumerate() {
            if checking.insert(index) {
                inserted.push((pos, index, write, expected));
            }
        }
    }
    if inserted.is_empty() {
        return out;
    }
    // Declared before `textures` so rejected indices release only after
    // the `TextureQueue` mutex is dropped (preserving lock order).
    let mut rejected = ReleaseRejected { checking: &self.checking, slots: Vec::new() };
    let mut pending: Vec<(usize, TextureRecheck<'_>, u64, Checked)> = inserted
        .into_iter()
        .map(|(pos, index, write, expected)| (pos, TextureRecheck { checking: &self.checking, index }, write, expected))
        .collect();
    {
        let textures = self.queue(super::super::super::super::queue_site::DUE);
        for (pos, claim, write, expected) in pending.drain(..) {
            let current = textures
                .entry(claim.index)
                .filter(|e| e.write == write)
                .is_some_and(|e| e.due <= frame && textures.checked(claim.index) == Some(expected));
            if current {
                out[pos] = Some(claim);
            } else {
                rejected.slots.push(claim.index);
                std::mem::forget(claim);
            }
        }
    }
    drop(rejected);
    out
}

/// What the pass found of slots it took, each with the write it was
/// handed and the frame it was found in, told under one take of the
/// lock, as [`HostHeap::texture_slot_done`], `_recheck`, `_later` and
/// `_held` tell it one at a time. Leaves `told` empty.
pub(crate) fn texture_slots_told(&self, told: &mut Vec<(u32, u64, u64, Told)>) {
    if told.is_empty() {
        return;
    }
    let mut textures = self.queue(super::super::super::super::queue_site::TELL);
    for (index, write, frame, what) in told.drain(..) {
        match what {
            Told::Done(again) => {
                textures.note_served(index, write, frame);
                match again {
                    Some((due, mapped)) => textures.partly(index, write, due, mapped),
                    None => textures.done(index, write),
                }
            }
            Told::Recheck(due, at, print, looks, uploaded) => {
                textures.note_served(index, write, frame);
                textures.recheck(index, write, due, at, print, looks, uploaded);
            }
            Told::Later(at, most) => textures.later(index, write, at, most),
            Told::Held(due) => textures.hold(index, write, due),
        }
    }
}

/// A number that changes when a slot is written or made due anew, and
/// whether memory was noted since this heap's pass last took the notes.
pub(crate) fn texture_news(&self) -> (u64, bool) {
    let writes = if queue_marks() {
        self.marks.writes()
    } else {
        self.queue(super::super::super::super::queue_site::OTHER).writes
    };
    let noted = |ranges: &Mutex<Vec<(u64, u64)>>| !ranges.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
    // This heap's cursor, then the history under one lock in that order
    // (`refresh_remapped` does the same): a range another heap took is
    // still news here.
    let cursor = *self.remap_cursor.lock().unwrap_or_else(|e| e.into_inner());
    let remapped = {
        let history = REMAPPED.lock().unwrap_or_else(|e| e.into_inner());
        history.latest != cursor
    };
    (writes, remapped || noted(&PAGE_WRITTEN) || noted(&BAKE_PAGE_WRITTEN))
}

/// Every title slot of the queue that is due at `frame`, and whether
/// it was uploaded before (in part, or whole and waiting for another
/// look): for the card accounting line
/// (`crate::resource::card_accounting`).
pub(crate) fn texture_slots_all_due(&self, frame: u64) -> Vec<(u32, bool)> {
    let mut out = self.queue(super::super::super::super::queue_site::OTHER).all_due(frame);
    out.sort_unstable_by_key(|&(index, _)| index);
    out
}

/// The texture view of title slot `index` (as handed out with `write`)
/// was brought up to date: due again from frame `again` (uploaded with
/// that many bytes of its memory there, not all), or not until the
/// slot is written again.
pub(crate) fn texture_slot_done(&self, index: u32, write: u64, again: Option<(u64, u64)>) {
    let mut textures = self.queue(super::super::super::super::queue_site::TELL);
    textures.note_served(index, write, crate::frame::current());
    match again {
        Some((frame, mapped)) => textures.partly(index, write, frame, mapped),
        None => textures.done(index, write),
    }
}

/// Title slot `index` was uploaded whole: see [`TextureQueue::recheck`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn texture_slot_recheck(
    &self,
    index: u32,
    write: u64,
    due: u64,
    at: (u64, u64),
    print: u64,
    looks: u8,
    uploaded: u64,
) {
    let mut textures = self.queue(super::super::super::super::queue_site::TELL);
    textures.note_served(index, write, crate::frame::current());
    textures.recheck(index, write, due, at, print, looks, uploaded);
}

/// See [`TextureQueue::checked`].
pub(crate) fn texture_slot_checked(&self, index: u32) -> Option<(u64, u64, u64, u8, u64)> {
    self.queue(super::super::super::super::queue_site::TELL).checked(index)
}

/// Nothing to upload at title slot `index` now (its memory is not
/// mapped, or no more of it than before): looked at again after 1, 2,
/// 4, ... frames, at most `most`.
pub(crate) fn texture_slot_later(&self, index: u32, write: u64, frame: u64, most: u64) {
    let mut textures = self.queue(super::super::super::super::queue_site::TELL);
    textures.later(index, write, frame, most);
}

/// See [`TextureQueue::hold`].
pub(crate) fn texture_slot_held(&self, index: u32, write: u64, due: u64) {
    self.queue(super::super::super::super::queue_site::TELL).hold(index, write, due);
}

/// See [`TextureQueue::room`].
pub(crate) fn texture_slots_room(&self, frame: u64) -> usize {
    if queue_marks() && !self.marks.has_held() {
        return 0;
    }
    self.queue(super::super::super::super::queue_site::MADE_DUE).room(frame)
}

/// Bytes of title slot `index`'s memory that were mapped when it was
/// last uploaded in part (0: not uploaded, or whole).
pub(crate) fn texture_slot_mapped(&self, index: u32) -> u64 {
    self.queue(super::super::super::super::queue_site::TELL).mapped(index)
}

/// Takes the ranges of title memory the runtime mapped, unmapped or
/// wrote since the last call ([`remapped`]) and makes the slots whose
/// placed texture lies there due from the next frame (by when a write
/// under way has landed): memory that arrived is uploaded, memory that
/// went makes the slot null ([`HostHeap::texture_slot_gone`]), and a
/// texture streamed into the place of another of the same description
/// is uploaded although no descriptor says so. Slots tables read are
/// left to their draws. A heap that lags behind the retained ranges
/// rescans its placed slots once. Returns how many slots it made due.
pub(crate) fn texture_slots_remapped(&self, frame: u64) -> usize {
    self.texture_slots_page_written(frame);
    self.refresh_remapped(&REMAPPED, frame)
}

pub(crate) fn refresh_remapped(&self, history: &Mutex<RemapQueue>, frame: u64) -> usize {
    use std::sync::atomic::Ordering::Relaxed;
    let mut cursor = self.remap_cursor.lock().unwrap_or_else(|e| e.into_inner());
    let (latest, mut ranges) = {
        let mut remapped = history.lock().unwrap_or_else(|e| e.into_inner());
        if remapped.latest == *cursor {
            return 0;
        }
        (remapped.latest, remapped.snapshot(*cursor))
    };
    // The history coalesces pages mapped one after the other, but what a
    // heap takes can still touch or overlap: one lookup each.
    if let Some(ranges) = ranges.as_mut() {
        join(ranges);
    }
    let mut slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ranges) = ranges {
            ranges.into_iter().flat_map(|(start, end)| placed.slots_in(start, end)).collect()
        } else {
            placed.by_slot.keys().copied().collect()
        }
    };
    slots.sort_unstable();
    slots.dedup();
    slots.retain(|&slot| !self.tabled_lately(slot, frame));
    *cursor = latest;
    if slots.is_empty() {
        return 0;
    }
    let mut gone = self.gone_slots.lock().unwrap_or_else(|e| e.into_inner());
    let mut textures = self.queue(super::super::super::super::queue_site::MADE_DUE);
    for &slot in &slots {
        if !gone.is_empty() && gone.remove(&slot) {
            textures.changed_soon(slot, frame, frame + 1);
            GONE_NEUTRAL[1].fetch_add(1, Relaxed);
        } else {
            textures.changed(slot, frame, frame + 1);
        }
    }
    drop(gone);
    STALE[3].fetch_add(slots.len() as u64, Relaxed);
    slots.len()
}
}
