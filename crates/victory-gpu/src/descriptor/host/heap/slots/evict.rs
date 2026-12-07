use super::*;

impl HostHeap {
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
pub(crate) fn slot_still_evictable(&self, slot: &super::super::super::super::EvictionSlot, raw: usize, frame: u64, cutoff: u64) -> bool {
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
    self.queue(super::super::super::super::queue_site::WRITE).written(index, frame, 0, false);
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
pub(crate) fn texture_slot_evicted(&self, slot: &super::super::super::super::EvictionSlot, raw: usize) -> Option<bool> {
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
                not_taken(super::super::super::super::queue_site::TABLE);
                return;
            }
            let mut textures = self.queue(super::super::super::super::queue_site::TABLE);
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
            let mut textures = self.queue(super::super::super::super::queue_site::TABLE);
            if textures.take_out(index) {
                TABLED_WRITES[1].fetch_add(1, Relaxed);
                TABLED_WRITES[2].fetch_add(1, Relaxed);
            }
        }
    }
}
}
