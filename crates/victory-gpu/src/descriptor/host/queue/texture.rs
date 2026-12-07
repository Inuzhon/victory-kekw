use super::*;

impl TextureQueue {
/// An empty queue whose marks are `marks` (default flat storage).
#[cfg(test)]
pub(crate) fn with_marks(marks: std::sync::Arc<QueueMarks>) -> Self {
    Self::with_marks_and_index(marks, false)
}

/// An empty queue whose marks are `marks`, optionally indexed by `due`
/// frame (`VICTORY_DUE_INDEX=1`).
pub(crate) fn with_marks_and_index(marks: std::sync::Arc<QueueMarks>, indexed: bool) -> Self {
    TextureQueue {
        marks,
        due_buckets: indexed.then(DueBuckets::default),
        ..Default::default()
    }
}

pub(crate) fn entry(&self, index: u32) -> Option<&Entry> {
    if let Some(buckets) = &self.due_buckets {
        return buckets.entry(index);
    }
    let &pos = self.by_slot.get(&index)?;
    Some(&self.entries[pos as usize])
}

pub(crate) fn contains(&self, index: u32) -> bool {
    if let Some(buckets) = &self.due_buckets {
        buckets.contains(index)
    } else {
        self.by_slot.contains_key(&index)
    }
}

/// Slot `index` holds fresh `entry` (`flags == 0`) now.
pub(crate) fn put(&mut self, index: u32, entry: Entry) {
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
pub(crate) fn take_out(&mut self, index: u32) -> bool {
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
pub(crate) fn written(&mut self, index: u32, frame: u64, due: u64, seen: bool) {
    let _ = self.written_returning(index, frame, due, seen);
}

pub(crate) fn written_returning(&mut self, index: u32, frame: u64, due: u64, seen: bool) -> Option<u64> {
    if seen && self.contains(index) {
        return None;
    }
    self.writes += 1;
    let write = self.writes;
    self.marks.note_write(write);
    self.put(index, Entry { due, written: frame, write, index, looks: 0, flags: 0 });
    Some(write)
}

pub(crate) fn remove(&mut self, index: u32) {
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
pub(crate) fn due(&self, frame: u64, max: usize) -> Vec<(u32, u64)> {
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
pub(crate) fn collect_due_and_census(&self, frame: u64, due: &mut Due) -> [u64; 6] {
    self.collect_due_and_census_with(frame, due, |index| {
        crate::sampled::sampled_lately(index, 30) == Some(true)
    })
}

pub(crate) fn collect_due_and_census_with(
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
pub(crate) fn due_and_census(&self, frame: u64) -> (Due, [u64; 6]) {
    let mut due = Due::default();
    let c = self.collect_due_and_census(frame, &mut due);
    (due, c)
}

/// Every queued slot due at `frame`, and whether it was already uploaded
/// (in part, or whole and waiting for another look).
pub(crate) fn all_due(&self, frame: u64) -> Vec<(u32, bool)> {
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
pub(crate) fn was_uploaded(&self, index: u32) -> bool {
    self.entry(index).is_none_or(|e| e.flags & (FLAG_MAPPED | FLAG_CHECKED) != 0)
}

/// Diagnostic description of slot `index` at `frame`.
#[cfg(feature = "diagnostics")]
pub(crate) fn slot_state(&self, index: u32, frame: u64) -> String {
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
pub(crate) fn same_pos(&self, index: u32, write: u64) -> Option<usize> {
    let &pos = self.by_slot.get(&index)?;
    (self.entries[pos as usize].write == write).then_some(pos as usize)
}

/// Mutates slot `index` if its write matches `write`, in either flat or
/// `due_buckets` storage. Returns whether the slot matched.
pub(crate) fn update_same(&mut self, index: u32, write: u64, f: impl FnOnce(&mut Entry)) -> bool {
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
pub(crate) fn done(&mut self, index: u32, write: u64) {
    let _ = self.done_if(index, write);
}

pub(crate) fn done_if(&mut self, index: u32, write: u64) -> bool {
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
pub(crate) fn later(&mut self, index: u32, write: u64, frame: u64, most: u64) {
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
pub(crate) fn hold(&mut self, index: u32, write: u64, due: u64) {
    if self.update_same(index, write, |e| e.due = e.due.max(due)) {
        self.held.insert(index, write);
        self.marks.set_held(true);
    }
}

/// The card has room again at `frame`: the slots held back for lack of
/// it are due now, as if they had never been held. Returns how many.
pub(crate) fn room(&mut self, frame: u64) -> usize {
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
pub(crate) fn partly(&mut self, index: u32, write: u64, due: u64, mapped: u64) {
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
pub(crate) fn recheck(&mut self, index: u32, write: u64, due: u64, at: (u64, u64), print: u64, looks: u8, uploaded: u64) {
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
pub(crate) fn checked(&self, index: u32) -> Option<(u64, u64, u64, u8, u64)> {
    self.checked.get(&index).copied()
}

/// The memory slot `index`'s texture lies in was mapped, unmapped or
/// written in `frame`: the slot is looked at from frame `due` as one
/// written now, whatever was known of it (a pass at work on it does
/// not take it out).
pub(crate) fn changed(&mut self, index: u32, frame: u64, due: u64) {
    self.writes += 1;
    let write = self.writes;
    self.marks.note_write(write);
    let due = self.entry(index).map_or(due, |e| e.due.min(due));
    self.put(index, Entry { due, written: frame, write, index, looks: 0, flags: 0 });
}

/// [`TextureQueue::changed`] of a slot given up as streamed out whose
/// memory came back: taken first by the next pass that has it due.
pub(crate) fn changed_soon(&mut self, index: u32, frame: u64, due: u64) {
    self.changed(index, frame, due);
    let write = self.writes;
    self.update_same(index, write, |e| e.flags |= FLAG_SOON);
}

/// Bytes of slot `index`'s memory that were mapped at its last upload
/// (0: not uploaded, or all of it was).
pub(crate) fn mapped(&self, index: u32) -> u64 {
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
pub(crate) fn census(&self, frame: u64) -> [u64; 6] {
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
pub(crate) fn note_served(&self, index: u32, write: u64, frame: u64) {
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
