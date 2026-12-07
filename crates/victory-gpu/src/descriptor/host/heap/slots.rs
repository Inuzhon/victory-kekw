use super::super::*;

impl HostHeap {
#[cfg(feature = "diagnostics")]
pub(crate) fn slot_binding(&self, index: u32, key: u64) -> slot_history::Binding {
    use windows::core::Interface;

    let guest = slot_guest_view(key);
    let Some(resource) = self.kept_in(index) else {
        return slot_history::Binding { key, kind: "null", guest, host: slot_history::HostView::default() };
    };
    // SAFETY: this live resource is the one the slot held before or after
    // publication, retained while its descriptor is read.
    let desc = unsafe { resource.GetDesc() };
    let is_neutral = NEUTRAL_TEXTURES.iter().filter_map(|cell| cell.get()?.as_ref())
        .any(|candidate| candidate.as_raw() == resource.as_raw());
    let kind = if is_neutral {
        "neutral"
    } else if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        "other"
    } else {
        "real"
    };
    let host = slot_history::HostView {
        resource: resource.as_raw() as u64,
        dimension: desc.Dimension.0,
        width: desc.Width,
        height: desc.Height,
        format: desc.Format.0,
        layers: desc.DepthOrArraySize,
        levels: desc.MipLevels,
    };
    slot_history::Binding { key, kind, guest, host }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn before_slot_publish(&self, index: u32, shown: u64) -> Option<slot_history::Binding> {
    if self.sampler || index >= self.count || slot_history::active().is_none() {
        return None;
    }
    Some(self.slot_binding(index, shown))
}

#[cfg(feature = "diagnostics")]
pub(crate) fn after_slot_publish(
    &self, index: u32, old: Option<slot_history::Binding>, [handle, guest_key]: [u64; 2], reason: &'static str, after: u64,
) {
    self.record_slot_publish(index, old, [handle, guest_key], reason, after, None);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn record_slot_publish(
    &self, index: u32, old: Option<slot_history::Binding>, [handle, guest_key]: [u64; 2], reason: &'static str, after: u64,
    old_mip_resource: Option<&ID3D12Resource>,
) {
    let (Some(old), Some(near_present)) = (old, slot_history::active()) else { return };
    let new = self.slot_binding(index, self.made.get(index).unwrap_or(0));
    // These decisions keep the old binding, so record them even though
    // there was no shader-visible descriptor write.
    let kept_visible = matches!(reason, "mirror_keep_visible_mips"
        | "show_ahead_keep_visible_mips" | "show_after_keep_visible_mips"
        | "show_ahead_reuse_visible_mips" | "show_after_reuse_visible_mips"
        | "older_submits_keep_visible_mips" | "older_submits_reuse_visible_mips");
    if !(old.matches_journal() || new.matches_journal())
        || (!kept_visible && old.key == new.key && old.host.resource == new.host.resource && old.kind == new.kind)
    {
        return;
    }
    let guest = if guest_key == new.key { new.guest } else { slot_guest_view(guest_key) };
    let (started, finished) = crate::host::submissions();
    let ms = crate::host::now_ms();
    let new_upload = new_upload_facts(new.key, &new.guest, after, finished);
    let mip_compare = if reason == "mirror_wait_table" && new.kind == "neutral" {
        old_mip_resource.and_then(|held| compare_moved_mips(old.key, guest_key, held, near_present))
    } else {
        None
    };
    slot_history::record(slot_history::Event {
        heap_id: self.id, slot: index, handle, near_present, ms,
        started, finished, after, reason, guest_key, guest, old, new, mip_compare, new_upload,
    });
}

/// The queue of textures picked by index, locked by place `site`
/// (`super::super::super::queue_site`); the lock taken, a wait for it, and how long
/// the places that hold it for many slots held it are counted
/// (`super::super::LOCK_WAITS`, `super::super::super::QUEUE_LOCK`).
pub(crate) fn queue(&self, site: usize) -> QueueGuard<'_> {
    use super::super::super::queue_site::{DUE, MADE_DUE, STALE};
    use std::sync::atomic::Ordering::Relaxed;
    let queue = match self.textures.try_lock() {
        Ok(queue) => queue,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let started = std::time::Instant::now();
            let queue = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            super::super::super::QUEUE_LOCK[1][site].fetch_add(super::super::super::waited(0, started), Relaxed);
            queue
        }
    };
    super::super::super::QUEUE_LOCK[0][site].fetch_add(1, Relaxed);
    let held = matches!(site, DUE | MADE_DUE | STALE).then(|| (site, std::time::Instant::now()));
    QueueGuard { queue, held }
}

/// Whether the queue holds title slot `index`, by its marks
/// ([`QueueMarks`]), without its lock; `None`: ask the queue (the marks
/// are not used, or do not reach the slot).
pub(crate) fn queued(&self, index: u32) -> Option<bool> {
    if !queue_marks() {
        return None;
    }
    self.marks.get(index).map(|write| write != 0)
}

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
        let census = self.queue(super::super::super::queue_site::DUE).census(frame);
        return (Vec::new(), Vec::new(), census);
    }
    let hints = self.due_hints.each_ref().map(|h| h.load(Ordering::Relaxed));
    let mut due = Due::with_capacity(hints[0], hints[1], hints[2]);
    let census = {
        let textures = self.queue(super::super::super::queue_site::DUE);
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
    let textures = self.queue(super::super::super::queue_site::DUE);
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
        let textures = self.queue(super::super::super::queue_site::DUE);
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
    let mut textures = self.queue(super::super::super::queue_site::TELL);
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
        self.queue(super::super::super::queue_site::OTHER).writes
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
    let mut out = self.queue(super::super::super::queue_site::OTHER).all_due(frame);
    out.sort_unstable_by_key(|&(index, _)| index);
    out
}

/// The texture view of title slot `index` (as handed out with `write`)
/// was brought up to date: due again from frame `again` (uploaded with
/// that many bytes of its memory there, not all), or not until the
/// slot is written again.
pub(crate) fn texture_slot_done(&self, index: u32, write: u64, again: Option<(u64, u64)>) {
    let mut textures = self.queue(super::super::super::queue_site::TELL);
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
    let mut textures = self.queue(super::super::super::queue_site::TELL);
    textures.note_served(index, write, crate::frame::current());
    textures.recheck(index, write, due, at, print, looks, uploaded);
}

/// See [`TextureQueue::checked`].
pub(crate) fn texture_slot_checked(&self, index: u32) -> Option<(u64, u64, u64, u8, u64)> {
    self.queue(super::super::super::queue_site::TELL).checked(index)
}

/// Nothing to upload at title slot `index` now (its memory is not
/// mapped, or no more of it than before): looked at again after 1, 2,
/// 4, ... frames, at most `most`.
pub(crate) fn texture_slot_later(&self, index: u32, write: u64, frame: u64, most: u64) {
    let mut textures = self.queue(super::super::super::queue_site::TELL);
    textures.later(index, write, frame, most);
}

/// See [`TextureQueue::hold`].
pub(crate) fn texture_slot_held(&self, index: u32, write: u64, due: u64) {
    self.queue(super::super::super::queue_site::TELL).hold(index, write, due);
}

/// See [`TextureQueue::room`].
pub(crate) fn texture_slots_room(&self, frame: u64) -> usize {
    if queue_marks() && !self.marks.has_held() {
        return 0;
    }
    self.queue(super::super::super::queue_site::MADE_DUE).room(frame)
}

/// Bytes of title slot `index`'s memory that were mapped when it was
/// last uploaded in part (0: not uploaded, or whole).
pub(crate) fn texture_slot_mapped(&self, index: u32) -> u64 {
    self.queue(super::super::super::queue_site::TELL).mapped(index)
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
    let mut textures = self.queue(super::super::super::queue_site::MADE_DUE);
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

/// Makes the slots of the textures filled with less than was mapped
/// ([`read_short`]) due from the next frame on. Returns how many.
pub(crate) fn texture_slots_short(&self, frame: u64) -> usize {
    if self.sampler {
        return 0;
    }
    let starts = std::mem::take(&mut SHORT.lock().unwrap_or_else(|e| e.into_inner()).0);
    if starts.is_empty() {
        return 0;
    }
    let mut slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
    };
    slots.sort_unstable();
    slots.dedup();
    slots.retain(|&slot| !self.tabled_lately(slot, frame));
    if slots.is_empty() {
        return 0;
    }
    let mut textures = self.queue(super::super::super::queue_site::MADE_DUE);
    for &slot in &slots {
        textures.changed(slot, frame, frame + 1);
    }
    slots.len()
}

/// Takes the ranges of title memory written behind the guards' back
/// since the last call ([`page_written`]) and finds the slots whose
/// placed texture holds bytes of them ([`Spans::slots_holding`]). A
/// slot whose texture was uploaded before the write shows the bytes
/// from before: with `VICTORY_PAGE_WRITES` (`crate::watch::page_writes`,
/// bit 2) it is due again [`PAGE_WRITE_AFTER`] frames on, as memory
/// mapped under it would make it ([`HostHeap::texture_slots_remapped`]);
/// its host copy exists, so the upload needs no room on the card. A
/// slot still waiting for its first upload is left as it is: that
/// upload takes the bytes that are there by then. Slots tables read
/// are left to their draws. Counted either way; returns how many slots
/// it made due.
pub(crate) fn texture_slots_page_written(&self, frame: u64) -> usize {
    let ranges = std::mem::take(&mut *PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()));
    if ranges.is_empty() {
        return 0;
    }
    let due = crate::watch::page_writes() & 2 != 0;
    let made_due = self.slots_written_under(&ranges, frame, due)[2];
    if !due {
        let mut kept = BAKE_PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
        kept.extend(ranges);
        if kept.len() > 256 {
            join(&mut kept);
            const MOST: usize = 1 << 14;
            if kept.len() > MOST {
                let drop_n = kept.len() - MOST;
                kept.drain(..drop_n);
            }
        }
    }
    made_due
}

/// Wakes uploaded placed-texture slots touched by recent physical-page
/// writes (DirectStorage completions) immediately (`due = frame`) right
/// before a one-shot ped/decoration bake draw.
pub(crate) fn texture_slots_bake_written(&self, frame: u64) -> usize {
    let mut ranges = std::mem::take(&mut *BAKE_PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()));
    if ranges.is_empty() {
        return 0;
    }
    join(&mut ranges);
    let mut slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        ranges.iter().flat_map(|&(start, end)| placed.slots_holding(start, end)).collect()
    };
    if slots.is_empty() {
        return 0;
    }
    slots.sort_unstable();
    slots.dedup();
    slots.retain(|&slot| !self.tabled_lately(slot, frame));
    if slots.is_empty() {
        return 0;
    }
    let mut textures = self.queue(super::super::super::queue_site::MADE_DUE);
    slots.retain(|&slot| textures.was_uploaded(slot));
    for &slot in &slots {
        textures.changed(slot, frame, frame);
    }
    slots.len()
}

/// [`HostHeap::texture_slots_page_written`] for `ranges` (start, end):
/// the slots that held bytes of them, those of them uploaded before,
/// and those made due (the latter, if `due`).
pub(crate) fn slots_written_under(&self, ranges: &[(u64, u64)], frame: u64, due: bool) -> [usize; 3] {
    use std::sync::atomic::Ordering::Relaxed;
    let mut slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        ranges.iter().flat_map(|&(start, end)| placed.slots_holding(start, end)).collect()
    };
    slots.sort_unstable();
    slots.dedup();
    slots.retain(|&slot| !self.tabled_lately(slot, frame));
    let held = slots.len();
    if held == 0 {
        return [0, 0, 0];
    }
    let mut textures = self.queue(super::super::super::queue_site::MADE_DUE);
    // Uploaded before: out of the queue, or in it after an upload (in
    // part, or whole and being looked at again).
    slots.retain(|&slot| textures.was_uploaded(slot));
    PAGE_WRITES[2].fetch_add(held as u64, Relaxed);
    PAGE_WRITES[3].fetch_add(slots.len() as u64, Relaxed);
    if !due {
        return [held, slots.len(), 0];
    }
    for &slot in &slots {
        textures.changed(slot, frame, frame + PAGE_WRITE_AFTER);
    }
    [held, slots.len(), slots.len()]
}

/// Whether host slot `index` is made from the very record the title
/// has at `handle` now. Its host texture then exists (a slot keeps what
/// it views), so bringing that texture up to date takes no memory of
/// the card.
pub(crate) fn texture_slot_made_from(&self, index: u32, handle: u64) -> bool {
    if index >= self.count {
        return false;
    }
    // SAFETY: the handle is a descriptor slot in title memory.
    let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
    let key = u64::from(generation) << 32 | u64::from(i);
    if tag != VIEW_TAG {
        return false;
    }
    // And the slot holds a host resource: a slot is also noted as made
    // from a view the host could not make (`make` gave nothing, the
    // slot is null and keeps nothing). The host copy of such a
    // texture is held by no slot, may have been let go, and would be
    // made anew here, with the card full.
    if key == 0 || self.made.get(index) != Some(key) {
        return false;
    }
    let _made = self.made.lock(index);
    self.made.get(index) == Some(key) && self.kept_in(index).is_some()
}

/// Levels on demand (`crate::tiles`): makes again the host slots of the
/// placed textures whose first level with memory changed since the
/// last call ([`levels_changed`]), each from the view it was made
/// from, so that it shows the texture from that level ([`make`]). Only
/// slots that are made; a slot draws read through a table is made by
/// its draw. Returns how many it made.
/// shortcut: the starts are kept in one place for all heaps; the heap
/// whose pass runs first takes them (a title has one view heap).
/// Levels on demand (`crate::tiles`): the card has room, so the slots
/// of up to [`Self::WAITING_A_PASS`] placed textures whose upload left
/// a held level without tiles at least a second ago
/// ([`levels_waiting`]) are due again from the next frame, as memory
/// mapped under them would make them
/// ([`HostHeap::texture_slots_remapped`]): the upload then gives the
/// level its tiles. To be called only while the card has room: without
/// it the upload would give nothing again. Slots tables read are left
/// to their draws (`texture.rs` `upload` asks again for those). Returns
/// how many slots it made due.
/// shortcut: kept in one place for all heaps, as the starts below.
pub(crate) fn texture_slots_waiting(&self, frame: u64) -> usize {
    if self.sampler {
        return 0;
    }
    let starts: Vec<u64> = {
        let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
        if waiting.is_empty() {
            return 0;
        }
        let starts: Vec<u64> = waiting
            .iter()
            .filter(|&(_, &since)| crate::host::long_ago(since, 1000, 2))
            .map(|(&start, _)| start)
            .take(Self::WAITING_A_PASS)
            .collect();
        for start in &starts {
            waiting.remove(start);
        }
        starts
    };
    if starts.is_empty() {
        return 0;
    }
    let mut slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
    };
    slots.sort_unstable();
    slots.dedup();
    slots.retain(|&slot| !self.tabled_lately(slot, frame));
    if slots.is_empty() {
        return 0;
    }
    let mut textures = self.queue(super::super::super::queue_site::MADE_DUE);
    for &slot in &slots {
        textures.changed(slot, frame, frame + 1);
    }
    crate::tiles::STATS[10].fetch_add(slots.len() as u64, std::sync::atomic::Ordering::Relaxed);
    slots.len()
}

pub(crate) fn texture_views_remade(&self) -> usize {
    if self.sampler {
        return 0;
    }
    {
        let mut after = RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner());
        if !after.is_empty() {
            let finished = crate::host::submissions().1;
            let mut now = RESHOWN.lock().unwrap_or_else(|e| e.into_inner());
            after.retain(|&(at, start)| {
                if at <= finished {
                    now.push(start);
                }
                at > finished
            });
        }
    }
    let starts = std::mem::take(&mut *RESHOWN.lock().unwrap_or_else(|e| e.into_inner()));
    if starts.is_empty() {
        return 0;
    }
    let slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
    };
    let mut remade = 0;
    for slot in slots {
        let _made = self.made.lock(slot);
        let Some(key) = self.made.get(slot).filter(|&key| key != 0) else {
            continue;
        };
        let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
            continue;
        };
        #[cfg(feature = "diagnostics")]
        let before = self.before_slot_publish(slot, key);
        if let Some(kept) = make(&view, self.at(slot)) {
            self.put(slot);
            self.keep(slot, kept);
            #[cfg(feature = "diagnostics")]
            self.after_slot_publish(slot, before, [0, key], "reshow", 0);
            remade += 1;
        }
    }
    remade
}

/// The memory of the texture title slot `index` views is not mapped
/// (any more): a host slot made from it becomes null again, so that
/// the host copy can be let go (`crate::resource::let_go_idle`; a slot
/// keeps what it views). True if the slot was made.
///
/// Not at the first look: a title that moves a texture in its streaming
/// memory unmaps it before it maps it again, and what was shown went
/// black for the pictures in between (session play-1125-0127: faces,
/// books, posters and sleeves for 0.3 to 2 s). Only when it is still
/// away `AWAY_MS` after it was first found away
/// (`VICTORY_TEXTURE_AWAY_MS`; 0: at once, as before).
pub(crate) fn texture_slot_gone(&self, index: u32) -> bool {
    const AWAY_MS: u64 = 3000;
    static WAIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let wait = *WAIT.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_AWAY_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(AWAY_MS)
    });
    let _made = self.made.lock(index);
    let Some(key) = self.made.get(index).filter(|&key| key != 0) else {
        return false;
    };
    let now = crate::host::now_ms();
    {
        let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
        match away.get(&index) {
            Some(&(was, since)) if was == key && now.saturating_sub(since) < wait => return false,
            Some(&(was, _)) if was == key => {
                away.remove(&index);
            }
            _ if wait == 0 => {}
            _ => {
                away.insert(index, (key, now));
                return false;
            }
        }
    }
    if gone_neutral_on() {
        self.unmake_neutral(index);
        self.gone_slots.lock().unwrap_or_else(|e| e.into_inner()).insert(index);
        GONE_NEUTRAL[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    } else {
        self.unmake(index, "stream_gone");
    }
    STALE[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    true
}

/// Whether host slot `index` shows the placed texture the title's record
/// at `handle` views, by an earlier view of it.
pub(crate) fn texture_slot_shows_other(&self, index: u32, handle: u64) -> bool {
    let key = record_key(handle);
    let Some(shown) = self.made.get(index) else {
        return false;
    };
    if key == 0 || shown == 0 || shown == key {
        return false;
    }
    let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
    matches!((view(shown), view(key)), (Some(a), Some(b)) if same_placed_texture(&a, &b))
}

/// Slot `index` is made from the record `key` at `handle`
/// when `list`, which holds the upload of what that view shows, has run:
/// until then it shows what it showed. (Made at once, the frames on the
/// card read the new view before its levels were filled.)
pub(crate) fn texture_slot_flip(&self, list: &crate::host::HostList, index: u32, handle: u64, key: u64) {
    self.flip(list, index, handle, key, None);
}

/// The same of a slot that shows nothing of the texture the record at
/// `handle` views, or something else: until then it shows the neutral
/// texture ([`show_after`]).
pub(crate) fn texture_slot_show_after(&self, list: &crate::host::HostList, index: u32, handle: u64, key: u64) {
    if self.show_later(index, handle, key, "show_after_wait") {
        self.flip(list, index, handle, key, Some(crate::frame::current()));
    }
}

/// What slot `index` shows until the uploaded record `key` is shown.
/// A changed record leaves the slot and its pending work alone.
pub(crate) fn show_later(&self, index: u32, handle: u64, key: u64, reason: &'static str) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let view = view_at(key as u32, (key >> 32) as u32);
    let (true, Some(view)) = (key != 0, view) else {
        return false;
    };
    let stale = {
        let _made = self.made.lock(index);
        let Some(shown) = self.made.get(index) else {
            return false;
        };
        if shown == key || record_key(handle) != key {
            return false;
        }
        // Capture the write cycle before this stage marks the texture
        // seen. That bookkeeping can advance the state for the same key.
        let stage = if keep_visible_mips() && !self.sampler {
            let state = self.visible_mip_state(index);
            match reason {
                "show_ahead_wait" => Some(MipKeepStage::Ahead(state)),
                "show_after_wait" => Some(MipKeepStage::After(state)),
                _ => None,
            }
        } else {
            None
        };
        // (As `mirror`.)
        let stale = self.note_buffer(index, Some(&view), true);
        let old = view_at(shown as u32, (shown >> 32) as u32);
        let replaced_texture = streaming::active() && is_texture_view(&view)
            && old.as_ref().is_some_and(is_texture_view);
        let kept = old.is_some_and(|old| {
            if let Some(stage) = stage {
                self.keep_delayed_visible_mips(index, handle, [shown, key], &old, &view, stage)
            } else {
                kept_meanwhile(&old, &view)
            }
        });
        if replaced_texture {
            streaming::add(if kept { Count::TextureHeld } else { Count::TexturePlaceholder }, 1);
        }
        if shown == 0 || !kept {
            #[cfg(feature = "diagnostics")]
            let before = self.before_slot_publish(index, shown);
            #[cfg(feature = "diagnostics")]
            note_before(index, shown, "neutral");
            self.quick_is(index, 0);
            self.made.set(index, 0);
            let kept = neutral_for(&view, self.at(index));
            self.put(index);
            self.clear_twin(index);
            LATE[3].fetch_add(u64::from(kept.is_some()), Relaxed);
            self.keep(index, kept);
            #[cfg(feature = "diagnostics")]
            self.after_slot_publish(index, before, [handle, key], reason, 0);
        }
        stale
    };
    self.unmake_stale(index, stale);
    true
}

/// [`HostHeap::texture_slot_show_after`] of a texture whose upload `job`
/// makes: shown when that has run.
pub(crate) fn texture_slot_show_ahead(&self, job: &crate::texture::ahead::Job, index: u32, handle: u64, key: u64) {
    if !self.show_later(index, handle, key, "show_ahead_wait") {
        return;
    }
    let heap = std::ptr::from_ref(self) as usize;
    let late = Some(crate::frame::current());
    job.then(move || {
        let flip = Flip { after: 0, heap, index, handle, key, late };
        FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
    });
}

/// [`HostHeap::mirror`] of a slot whose table a draw read: a texture made
/// a moment ago is shown after the draw's list ([`show_after`]; the draw
/// reads the table's dynamic slots).
pub(crate) fn mirror_after(&self, list: &crate::host::HostList, index: u32, handle: u64) {
    if show_after()
        && !crate::texture::BAKING.get()
        && index < self.count
        && !self.texture_slot_made_from(index, handle)
        && let Some((view, key)) = self.prepare_texture_slot(index, handle)
        && let Some(View::Shader(resource, _)) = placed_texture(&view).or(Some(view))
        && crate::resource::buffer_bytes(resource as crate::object::This).is_none()
        && crate::resource::host_resource(resource as crate::object::This).is_some_and(crate::pool::fresh)
        && !crate::texture::ahead::there(resource as crate::object::This)
    {
        return self.texture_slot_show_after(list, index, handle, key);
    }
    self.mirror(index, handle, true);
}

pub(crate) fn flip(&self, list: &crate::host::HostList, index: u32, handle: u64, key: u64, late: Option<u64>) {
    use std::sync::atomic::Ordering::{Relaxed, Release};
    let heap = std::ptr::from_ref(self) as usize;
    let id = NEXT_PENDING_FLIP.fetch_add(1, Relaxed);
    let origin = (std::ptr::from_ref(list) as usize, list.epoch());
    {
        let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        pending.push(PendingListFlip {
            id,
            origin,
            flip: Flip { after: 0, heap, index, handle, key, late },
        });
        PENDING_LIST_COUNT.store(pending.len(), Release);
    }
    struct PendingGuard(u64);
    impl PendingGuard {
        fn id(&self) -> u64 {
            self.0
        }
    }
    impl Drop for PendingGuard {
        fn drop(&mut self) {
            remove_pending_list_flip(self.0);
        }
    }
    let guard = PendingGuard(id);
    list.defer_host(move || {
        // Call a `&self` method so Rust 2021+ moves the whole `guard`
        // into this closure rather than copying `guard.0` and dropping
        // `guard` immediately at the end of `flip()`.
        let Some(mut flip) = take_pending_list_flip(guard.id()) else {
            return;
        };
        flip.after = crate::host::submissions().0;
        FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
    });
}

/// Whether any deferred slot flip or view remake for this heap requires
/// settling in-flight GPU submissions before exposing real textures to a
/// one-shot decoration bake draw.
pub(crate) fn needs_gpu_settle_for_bake(&self) -> bool {
    let own = std::ptr::from_ref(self) as usize;
    let finished = crate::host::submissions().1;
    if PENDING_LIST_COUNT.load(std::sync::atomic::Ordering::Acquire) > 0 {
        let pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        if pending.iter().any(|p| p.flip.heap == own) {
            return true;
        }
    }
    {
        let flips = FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        if flips.iter().any(|f| f.heap == own && f.after > finished) {
            return true;
        }
    }
    let after = RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner());
    after.iter().any(|&(at, _)| at > finished)
}

/// Drains deferred flips still sitting in unsubmitted command lists for
/// this heap so a decoration bake can mirror them out of `neutral()`.
/// Entries that cannot be promoted yet (unmapped memory or deferred
/// staging) must be returned via [`HostHeap::restore_pending_list_flip`].
pub(crate) fn take_pending_list_flips(&self) -> Vec<PendingListFlip> {
    if PENDING_LIST_COUNT.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return Vec::new();
    }
    let own = std::ptr::from_ref(self) as usize;
    let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
    let (mine, rest): (Vec<PendingListFlip>, Vec<PendingListFlip>) =
        pending.drain(..).partition(|p| p.flip.heap == own);
    *pending = rest;
    PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    mine
}

/// Re-queues an unpromoted deferred flip drained by
/// [`HostHeap::take_pending_list_flips`] so its originating command list
/// still flips it out of `neutral()` once submitted.
pub(crate) fn restore_pending_list_flip(&self, item: PendingListFlip) {
    let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
    pending.push(item);
    PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
}

/// Whether title descriptor slot `handle` still holds record `key`.
pub(crate) fn slot_still_at(&self, handle: u64, key: u64) -> bool {
    key != 0 && record_key(handle) == key
}

/// Reads one record for both preparing an upload and publishing its view.
/// The key identifies that upload even if the title later rewrites `handle`.
pub(crate) fn prepare_texture_slot(&self, index: u32, handle: u64) -> Option<(View, u64)> {
    if index >= self.count {
        return None;
    }
    let key = record_key(handle);
    let view = (key != 0).then(|| view_at(key as u32, (key >> 32) as u32)).flatten()?;
    Some((view, key))
}

/// Exposes the real host descriptor for slot `index` after its synchronous
/// bake upload has completed on the GPU, updating `Spans`/stride tracking
/// without re-queuing the slot in `TextureQueue`.
pub(crate) fn publish_uploaded_slot(&self, index: u32, handle: u64, key: u64) -> bool {
    if index >= self.count || key == 0 {
        return false;
    }
    let (published, stale) = {
        let _made = self.made.lock(index);
        let shown = self.made.get(index);
        if shown == Some(key) {
            return false;
        }
        if record_key(handle) != key {
            return false;
        }
        let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
            return false;
        };
        let stale = self.note_buffer(index, Some(&view), true);
        #[cfg(feature = "diagnostics")]
        let before = self.before_slot_publish(index, shown.unwrap_or(0));
        if let Some(kept) = make(&view, self.at(index)) {
            self.put(index);
            self.quick_is(index, 0);
            self.clear_twin(index);
            self.made.set(index, key);
            self.keep(index, kept);
            #[cfg(feature = "diagnostics")]
            self.after_slot_publish(index, before, [handle, key], "upload_publish", 0);
            (true, stale)
        } else {
            (false, stale)
        }
    };
    self.unmake_stale(index, stale);
    published
}

/// Makes the slots whose new view's upload has run
/// ([`HostHeap::texture_slot_flip`]); returns how many.
pub(crate) fn texture_slots_flip(&self) -> usize {
    use std::sync::atomic::Ordering::Relaxed;
    let finished = crate::host::submissions().1;
    let ready: Vec<Flip> = {
        let mut flips = FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        if flips.is_empty() {
            return 0;
        }
        let own = std::ptr::from_ref(self) as usize;
        let (ready, wait): (Vec<Flip>, Vec<Flip>) =
            flips.drain(..).partition(|f| f.after <= finished && f.heap == own);
        *flips = wait;
        ready
    };
    #[cfg(feature = "tracy")]
    let _zone = (!ready.is_empty()).then(|| victory_trace::tracy_zone!("Textures publish delayed bindings"));
    // Held back by `show_new_later`: no longer once flipped.
    {
        let mut pending = NEW_PENDING.lock().unwrap_or_else(|e| e.into_inner());
        if !pending.is_empty() {
            for f in &ready {
                pending.remove(&(f.heap, f.index, f.key));
            }
        }
    }
    let mut flipped = 0;
    let mut late_flipped = 0;
    for f in ready {
        let _made = self.made.lock(f.index);
        let Some(shown) = self.made.get(f.index) else {
            continue;
        };
        if shown == f.key {
            continue;
        }
        // Written again since, or made null: that write is in the queue.
        // (A slot shown late is null until now.)
        let view = view_at(f.key as u32, (f.key >> 32) as u32);
        let there = shown != 0 || f.late.is_some();
        let (true, true, Some(view)) = (f.key != 0 && record_key(f.handle) == f.key, there, view) else {
            FLIPPED[1].fetch_add(1, Relaxed);
            LATE[4].fetch_add(u64::from(f.late.is_some()), Relaxed);
            continue;
        };
        // Its memory went meanwhile: the texture pass finds that.
        if f.late.is_some()
            && let View::Placed(_, resource, desc) = &view
        {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let len = crate::resource::placed_bytes(resource).unwrap_or(1);
            if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                LATE[4].fetch_add(1, Relaxed);
                continue;
            }
        }
        #[cfg(feature = "diagnostics")]
        let before = self.before_slot_publish(f.index, shown);
        if let Some(kept) = make(&view, self.at(f.index)) {
            #[cfg(feature = "diagnostics")]
            note_before(f.index, shown, if f.late.is_some() { "shown after its upload" } else { "flip" });
            self.put(f.index);
            #[cfg(feature = "diagnostics")]
            let was = shown;
            self.quick_is(f.index, 0);
            self.made.set(f.index, f.key);
            self.keep(f.index, kept);
            #[cfg(feature = "diagnostics")]
            self.after_slot_publish(f.index, before, [f.handle, f.key],
                if f.late.is_some() { "late_flip" } else { "flip" }, f.after);
            #[cfg(feature = "diagnostics")]
            if f.late.is_some() && was != 0 {
                same_bytes(was, f.key);
            }
            if let Some(since) = f.late {
                late_flipped += 1;
                let frames = crate::frame::current().saturating_sub(since);
                streaming::texture_published(f.index, frames);
                let n = LATE[0].fetch_add(1, Relaxed) + 1;
                let all = LATE[1].fetch_add(frames, Relaxed) + frames;
                let most = LATE[2].fetch_max(frames, Relaxed).max(frames);
                if n == 1 || n.is_multiple_of(5000) {
                    tracing::info!(
                        "slots shown after their texture's upload (VICTORY_SHOW_AFTER=1), since the start: {n}, {:.2} frames after they were asked for, the longest {most}; the neutral texture meanwhile in {}; {} not shown any more by then",
                        all as f64 / n as f64,
                        LATE[3].load(Relaxed),
                        LATE[4].load(Relaxed)
                    );
                }
            } else {
                flipped += 1;
            }
        }
    }
    FLIPPED[0].fetch_add(flipped as u64, Relaxed);
    flipped + late_flipped
}

/// For `crate::resource::slot_evict` (`VICTORY_SLOT_EVICT=1`; memory
/// stack by skornuta, skornuta/victory-memory-stack 57fb136, GPL-3.0):
/// every slot (title or dynamic) showing one of the host textures `raws`
/// (raw pointers), as (index, raw, whether letting it go is safe, whether
/// a draw's table showed it after frame `cutoff`). Safe: a title slot a
/// draw read through a table lately, which that draw makes again by
/// itself (`HostHeap::mirror_after`). Slots only shaders pick by index
/// (nothing would make them again) and dynamic ones (a list not yet
/// reset) are not. The second answer is the slot's table stamp
/// ([`seen_since`]): a texture a draw reads through a table every frame
/// never asks for its host copy again, so its last use says nothing of
/// that.
pub(crate) fn slots_showing(
    &self,
    raws: &std::collections::HashSet<usize>,
    frame: u64,
    cutoff: u64,
) -> Vec<(u32, usize, u64, bool, bool, bool)> {
    self.kept
        .iter()
        .enumerate()
        .filter_map(|(i, slot)| {
            let i = i as u32;
            let (raw, key) = {
                let r = slot.lock().unwrap_or_else(|e| e.into_inner());
                let raw = windows::core::Interface::as_raw(r.as_ref()?) as usize;
                if !raws.contains(&raw) {
                    return None;
                }
                // A concurrent write may still be in progress. The
                // commit checks both fields under the Made lock. A
                // dynamic slot (past `count`) has no `Made` key: it is
                // still reported (with key 0), so that the texture it
                // shows stays blocked as before.
                (raw, self.made.get(i).unwrap_or(0))
            };
            let title = i < self.count && !self.sampler;
            let ok = title && tabled_out() && self.tabled_stamp(i) != 0;
            Some((i, raw, key, ok, seen_since(self.tabled_stamp(i), cutoff, frame), title && !ok))
        })
        .collect()
}

/// [`HostHeap::slots_showing`] again for one slot found there, when the
/// look ran a while ago (`crate::resource` slot eviction aside,
/// `VICTORY_SLOT_EVICT_ASIDE`; memory stack by skornuta,
/// skornuta/victory-memory-stack 57fb136, GPL-3.0): it still keeps the
/// host texture `raw`, no draw's table showed it after frame `cutoff`,
/// and it is still of the kind it was found to be: a title slot a draw
/// makes again by itself, or (`indexed`) one shaders pick by index.
pub(crate) fn slot_still_evictable(&self, slot: &super::super::super::EvictionSlot, raw: usize, frame: u64, cutoff: u64) -> bool {
    let index = slot.index;
    let title = index < self.count && !self.sampler;
    let stamp = self.tabled_stamp(index);
    let ok = title && tabled_out() && stamp != 0;
    self.id == slot.heap_id && self.made.get(index) == Some(slot.key) && self.raw_in(index) == Some(raw)
        && !seen_since(stamp, cutoff, frame) && if slot.indexed { title && !ok } else { ok }
}

/// Title slot `index`, picked by index, was put back to null by slot
/// eviction and a shader has read it since (`crate::sampled`): it is
/// queued as a title write now is, so that the pass over textures
/// picked by index makes its texture and the slot again.
pub(crate) fn texture_slot_sampled_again(&self, index: u32) {
    let frame = crate::frame::current();
    self.bump_slot_state(index, true);
    self.queue(super::super::super::queue_site::WRITE).written(index, frame, 0, false);
}

#[cfg(test)]
pub(crate) fn lock_made_for_test(&self, index: u32) -> std::sync::MutexGuard<'_, ()> {
    self.made.lock(index)
}

/// Title slot `index` goes back to null at once, its host copy about to
/// be let go by `crate::resource::slot_evict` (memory stack by skornuta,
/// skornuta/victory-memory-stack 57fb136, GPL-3.0): as
/// [`HostHeap::texture_slot_gone`] without its wait, for the copy is
/// there and goes now. True if the slot was reset. `None` if another
/// thread holds the slot's lock or the slot no longer matches the plan.
///
/// Not waited for: the caller holds the table of textures
/// (`crate::resource::textures`), and a thread making a slot takes that
/// table under the slot's lock (`mirror_inner` -> `begun_before` ->
/// `texture_at` -> `hand_out_resource`). Waiting here, the two waited for
/// each other for ever: an RTX 5070 Ti froze in a drive three minutes in,
/// twice (2026-11-28, `VICTORY_SAMPLED_EVICT=1`; the stacks of the second
/// had `victory-submit` here and `victory-views-1` in `hand_out_resource`).
/// A slot being made is in use, so it is not one to let go.
pub(crate) fn texture_slot_evicted(&self, slot: &super::super::super::EvictionSlot, raw: usize) -> Option<bool> {
    if self.id != slot.heap_id {
        return None;
    }
    let index = slot.index;
    let _made = self.made.try_lock(index)?;
    let key = self.made.get(index).unwrap_or(0);
    if key == 0 {
        // make_again can invalidate the key while retaining the old view.
        return (self.raw_in(index) != Some(raw)).then_some(false);
    }
    if key != slot.key || self.raw_in(index) != Some(raw) {
        return None;
    }
    // (A wait of `texture_slot_gone` begun for this slot is over.)
    self.texture_slot_here(index);
    self.unmake(index, "slot_evict");
    streaming::add(Count::TextureEvicted, 1);
    Some(true)
}

/// [`HostHeap::texture_slot_evicted`] by index alone, for dead render
/// targets' slots (`evict_dead_rt_slots`).
/// When `expected_raw` is `Some(raw)`, the slot is only unmade if it still
/// holds that exact `ID3D12Resource` pointer, preventing eviction of a new
/// texture that concurrently reused the descriptor slot.
pub(crate) fn texture_slot_evicted_raw(&self, index: u32, expected_raw: Option<usize>) -> Option<bool> {
    let _made = self.made.try_lock(index)?;
    if self.made.get(index).is_none_or(|key| key == 0) {
        return Some(false);
    }
    if let Some(expected) = expected_raw {
        let matches = self.kept.get(index as usize).is_some_and(|slot| {
            let r = slot.lock().unwrap_or_else(|e| e.into_inner());
            r.as_ref().map(|res| windows::core::Interface::as_raw(res) as usize) == Some(expected)
        });
        if !matches {
            return Some(false);
        }
    }
    // (A wait of `texture_slot_gone` begun for this slot is over.)
    self.texture_slot_here(index);
    self.unmake(index, "slot_evict");
    streaming::add(Count::TextureEvicted, 1);
    Some(true)
}

/// The memory of the texture title slot `index` views is there (again):
/// see [`HostHeap::texture_slot_gone`].
pub(crate) fn texture_slot_here(&self, index: u32) {
    let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
    if !away.is_empty() {
        away.remove(&index);
    }
}

/// Makes host slot `index` null again, as it is before its view is
/// made: a null view of the kind it held. Under its lock ([`Made`]).
pub(crate) fn unmake(&self, index: u32, _reason: &'static str) {
    self.quick_is(index, 0);
    let Some(key) = self.made.get(index) else {
        return;
    };
    #[cfg(feature = "diagnostics")]
    let before = self.before_slot_publish(index, key);
    self.made.set(index, 0);
    if key == 0 {
        return;
    }
    let kept = match view_at(key as u32, (key >> 32) as u32) {
        Some(view) => neutral_for(&view, self.at(index)),
        None => {
            null_view(self.at(index));
            None
        }
    };
    self.put(index);
    self.clear_twin(index);
    self.write_stride(index, 0);
    if kept.is_none() {
        self.release_view_place(index);
    }
    self.keep(index, kept);
    #[cfg(feature = "diagnostics")]
    self.after_slot_publish(index, before, [0, 0], _reason, 0);
}

/// [`HostHeap::unmake`], but the slot shows the neutral texture (a 2D
/// texture's or an array's; else a null view of its kind): what the pass
/// shows while a texture's first upload runs, not black. Under its lock.
pub(crate) fn unmake_neutral(&self, index: u32) {
    self.quick_is(index, 0);
    let Some(key) = self.made.get(index) else {
        return;
    };
    #[cfg(feature = "diagnostics")]
    let before = self.before_slot_publish(index, key);
    self.made.set(index, 0);
    if key == 0 {
        return;
    }
    let kept = match view_at(key as u32, (key >> 32) as u32) {
        Some(view) => neutral_for(&view, self.at(index)),
        None => {
            null_view(self.at(index));
            None
        }
    };
    self.put(index);
    self.clear_twin(index);
    self.write_stride(index, 0);
    self.keep(index, kept);
    #[cfg(feature = "diagnostics")]
    self.after_slot_publish(index, before, [0, 0], "stream_gone_neutral", 0);
}

/// The slots [`HostHeap::note_buffer`] found stale for slot `index`, with
/// what they were made from then, become null. None of their locks is
/// held here; one made from another record meanwhile is left as it is.
pub(crate) fn unmake_stale(&self, index: u32, stale: Vec<(u32, u64)>) {
    for (slot, key) in stale {
        if slot == index || key == 0 {
            continue;
        }
        let _made = self.made.lock(slot);
        if self.made.get(slot) == Some(key) {
            self.unmake(slot, "overlap_stale");
        }
    }
}

/// Title slot `index` is a table's ([`HostHeap::tabled`]). `read`: a
/// draw read it through the table and brought what it views up to
/// date, so the slot leaves the queue of textures picked by index; the
/// caller makes the host slot in place ([`HostHeap::mirror`]), as the
/// pass would have, for a shader that picks it by index all the same.
pub(crate) fn texture_slot_tabled(&self, index: u32, read: bool) {
    self.tabled_in(index, read, crate::frame::current());
}

/// [`HostHeap::texture_slot_tabled`] in frame `frame`.
pub(crate) fn tabled_in(&self, index: u32, read: bool, frame: u64) {
    self.tabled_in_as(index, read, frame, tabled_reread());
}

/// [`HostHeap::tabled_in`], with [`tabled_reread`] as `reread` says.
pub(crate) fn tabled_in_as(&self, index: u32, read: bool, frame: u64, reread: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(stamp) = self.tabled.get(index as usize) else {
        return;
    };
    let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
    let old = stamp.load(Relaxed);
    if !read {
        if old & !TABLED_READ != now {
            stamp.store(now, Relaxed);
        }
        return;
    }
    // Once per slot and frame: tables are read by every draw.
    if old != now | TABLED_READ {
        stamp.store(now | TABLED_READ, Relaxed);
        if tabled_out() {
            if self.slot_state_keeps(index) {
                self.bump_slot_state(index, false);
            }
            // Not in the queue: nothing to take out.
            if self.queued(index) == Some(false) {
                not_taken(super::super::super::queue_site::TABLE);
                return;
            }
            let mut textures = self.queue(super::super::super::queue_site::TABLE);
            if textures.take_out(index) {
                TABLED_WRITES[1].fetch_add(1, Relaxed);
            }
        }
    } else if tabled_out() && reread {
        if self.slot_state_keeps(index) {
            self.bump_slot_state(index, false);
        }
        if self.queued(index) == Some(true) {
            // Read again in the frame of its first read, and queued since
            // that read (the title wrote it again, due `TABLED_GRACE` frames
            // on): this draw brought it up to date too. Asked by the marks
            // alone (without them, every read would take the lock).
            let mut textures = self.queue(super::super::super::queue_site::TABLE);
            if textures.take_out(index) {
                TABLED_WRITES[1].fetch_add(1, Relaxed);
                TABLED_WRITES[2].fetch_add(1, Relaxed);
            }
        }
    }
}

/// Whether title slot `index` is in the queue of textures picked by
/// index, by its marks ([`QueueMarks`]; false if they are not used).
pub(crate) fn texture_slot_queued(&self, index: u32) -> bool {
    self.queued(index) == Some(true)
}

/// Whether title slot `index` was a table's within the last
/// [`TABLED_FRAMES`] frames before `frame` (never, if such slots are
/// to be queued as any other).
pub(crate) fn tabled_lately(&self, index: u32, frame: u64) -> bool {
    let stamp = self.tabled_stamp(index) & !TABLED_READ;
    let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
    tabled_out() && stamp != 0 && u64::from(now.wrapping_sub(stamp)) <= TABLED_FRAMES
}

/// What `tabled` holds for title slot `index`; 0: never a table's.
pub(crate) fn tabled_stamp(&self, index: u32) -> u32 {
    self.tabled
        .get(index as usize)
        .map_or(0, |s| s.load(std::sync::atomic::Ordering::Relaxed))
}

/// The queue's part of a write of title slot `index` in `frame`:
/// `texture`, whether it now holds a view of a texture the title may
/// fill; `seen` as for [`HostHeap::note_buffer`].
#[cfg(test)]
pub(crate) fn queue_texture(&self, index: u32, texture: bool, seen: bool, frame: u64) {
    self.queue_texture_inner(index, texture, seen, frame, None);
}

pub(crate) fn slot_state_keeps(&self, index: u32) -> bool {
    self.slot_state
        .get(index as usize)
        .is_some_and(|a| a.load(std::sync::atomic::Ordering::Acquire) & 1 != 0)
}

pub(crate) fn bump_slot_state(&self, index: u32, keeps: bool) -> u32 {
    let Some(atom) = self.slot_state.get(index as usize) else {
        return u32::from(keeps);
    };
    let mut prev = atom.load(std::sync::atomic::Ordering::Relaxed);
    loop {
        let next = (prev.wrapping_add(2) & !1) | u32::from(keeps);
        match atom.compare_exchange_weak(
            prev,
            next,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::Relaxed,
        ) {
            Ok(_) => {
                // Pairs with `QueueBatch::apply`'s `SeqCst` fence so Dekker ordering holds
                // against `QueueMarks` `Release`/`Acquire` accesses under the mutex.
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                return next;
            }
            Err(cur) => prev = cur,
        }
    }
}

pub(crate) fn queue_texture_inner(
    &self,
    index: u32,
    texture: bool,
    seen: bool,
    frame: u64,
    mut batch: Option<&mut QueueBatch>,
) {
    // If `batch` already buffers an earlier op for `index`, flush first so
    // `self.marks` and `self.queued` reflect that prior op before we decide.
    if let Some(batch) = batch.as_deref_mut()
        && batch.has_slot(index)
    {
        batch.flush(self);
    }
    let stamp = if tabled_out() { self.tabled_stamp(index) } else { 0 };
    let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
    // A table's slot lately: the draw that reads it uploads its
    // texture, so its write waits for that draw.
    let lately = stamp != 0 && u64::from(now.wrapping_sub(stamp & !TABLED_READ)) <= TABLED_FRAMES;
    // Made now by a draw of this frame that read it through a table:
    // up to date.
    let read_now = seen && stamp == now | TABLED_READ;
    let keeps = texture && !read_now;
    // Nothing changes when a slot made (not written) is one the queue
    // holds: it stays as it is (`TextureQueue::written`); or when the
    // slot is to leave a queue that does not hold it. (A write always
    // changes the queue.)
    let unchanged_if_queued = match (keeps, seen) {
        (true, true) => Some(true),
        (true, false) => None,
        (false, _) => Some(false),
    };
    let slot_keeps_matches = self
        .slot_state
        .get(index as usize)
        .is_none_or(|a| (a.load(std::sync::atomic::Ordering::Acquire) & 1 != 0) == keeps);
    if slot_keeps_matches && unchanged_if_queued.is_some() && self.queued(index) == unchanged_if_queued {
        not_taken(super::super::super::queue_site::WRITE);
        return;
    }
    let state = self.bump_slot_state(index, keeps);
    if unchanged_if_queued.is_some() && self.queued(index) == unchanged_if_queued {
        not_taken(super::super::super::queue_site::WRITE);
        return;
    }
    if let Some(batch) = batch {
        if keeps {
            let due = if lately && !seen {
                TABLED_WRITES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                frame + TABLED_GRACE
            } else {
                0
            };
            batch.push(self, QueueOp::Write { index, state, frame, due, seen });
            return;
        }
        // Capture the write number under the slot's `Made` lock so a
        // deferred removal can never clobber a newer concurrent write.
        match self.texture_slot_write(index) {
            Some(0) => {
                not_taken(super::super::super::queue_site::WRITE);
                return;
            }
            Some(write) => {
                batch.push(self, QueueOp::RemoveIf { index, state, write, frame });
                return;
            }
            None => {}
        }
    }
    let mut textures = self.queue(super::super::super::queue_site::WRITE);
    if keeps {
        let due = if lately && !seen {
            TABLED_WRITES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            frame + TABLED_GRACE
        } else {
            0
        };
        textures.written(index, frame, due, seen);
    } else {
        textures.remove(index);
    }
}

/// Title slot `index` lies in a table a draw reads or had made afresh:
/// what it holds is the draw's to make ([`HostHeap::copied_tabled`]).
pub(crate) fn slot_tabled(&self, index: u32) {
    self.tabled_in(index, false, crate::frame::current());
}
}
