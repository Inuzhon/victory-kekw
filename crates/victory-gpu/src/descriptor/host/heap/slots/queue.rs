use super::*;

impl HostHeap {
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
        not_taken(super::super::super::super::queue_site::WRITE);
        return;
    }
    let state = self.bump_slot_state(index, keeps);
    if unchanged_if_queued.is_some() && self.queued(index) == unchanged_if_queued {
        not_taken(super::super::super::super::queue_site::WRITE);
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
                not_taken(super::super::super::super::queue_site::WRITE);
                return;
            }
            Some(write) => {
                batch.push(self, QueueOp::RemoveIf { index, state, write, frame });
                return;
            }
            None => {}
        }
    }
    let mut textures = self.queue(super::super::super::super::queue_site::WRITE);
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
