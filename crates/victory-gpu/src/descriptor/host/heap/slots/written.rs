use super::*;

impl HostHeap {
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
    let mut textures = self.queue(super::super::super::super::queue_site::MADE_DUE);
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
    let mut textures = self.queue(super::super::super::super::queue_site::MADE_DUE);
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
    let mut textures = self.queue(super::super::super::super::queue_site::MADE_DUE);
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
    let mut textures = self.queue(super::super::super::super::queue_site::MADE_DUE);
    for &slot in &slots {
        textures.changed(slot, frame, frame + 1);
    }
    crate::tiles::STATS[10].fetch_add(slots.len() as u64, std::sync::atomic::Ordering::Relaxed);
    slots.len()
}
}
