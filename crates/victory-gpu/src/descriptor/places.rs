//! Physical places for the logical slots of a capped shader-visible heap.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

/// Keep the title's first slots in place. Its bulk per-draw tables use
/// separately allocated contiguous runs in the dynamic tail.
const KEEP_IN_PLACE: u32 = 1 << 16;

pub(super) struct Places {
    count: u32,
    logical_end: u32,
    fixed: u32,
    dynamic_at: u32,
    null: u32,
    sink: u32,
    /// Physical place plus one, or zero for an unplaced title slot.
    sparse: Box<[AtomicU32]>,
    free: Mutex<VecDeque<u32>>,
}

impl Places {
    pub(super) fn new(count: u32, dynamic: u32, null: u32) -> Option<Self> {
        let logical_end = count.checked_add(dynamic)?;
        let (fixed, dynamic_at, pool_end, sink) = if logical_end < null {
            (count, count, count, null - 1)
        } else {
            let dynamic_at = null.checked_sub(dynamic)?;
            let sink = dynamic_at.checked_sub(1)?;
            (KEEP_IN_PLACE.min(sink).min(count), dynamic_at, sink, sink)
        };
        Some(Self {
            count,
            logical_end,
            fixed,
            dynamic_at,
            null,
            sink,
            sparse: (fixed..count).map(|_| AtomicU32::new(0)).collect(),
            free: Mutex::new((fixed..pool_end).collect()),
        })
    }

    fn sparse(&self, index: u32) -> Option<&AtomicU32> {
        self.sparse.get(index.checked_sub(self.fixed)? as usize)
    }

    /// The place of a logical key already written, including dynamic keys.
    pub(super) fn get(&self, index: u32) -> Option<u32> {
        if index < self.fixed {
            Some(index)
        } else if index >= self.count && index < self.logical_end {
            Some(self.dynamic_at + (index - self.count))
        } else {
            self.sparse(index)?.load(Ordering::Acquire).checked_sub(1)
        }
    }

    pub(super) fn null(&self) -> u32 {
        self.null
    }

    /// A place no logical key can read, for a direct CPU write when the
    /// thread's staging heap could not be made.
    pub(super) fn sink(&self) -> u32 {
        self.sink
    }

    /// Obtain a place for a write. The caller publishes it to the GPU
    /// only after writing the actual descriptor.
    pub(super) fn claim(&self, index: u32) -> Option<u32> {
        if let Some(place) = self.get(index) {
            return Some(place);
        }
        let state = self.sparse(index)?;
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(place) = state.load(Ordering::Acquire).checked_sub(1) {
            return Some(place);
        }
        let place = free.pop_front()?;
        state.store(place + 1, Ordering::Release);
        Some(place)
    }

    /// Stop publishing the old place before it can enter the free pool.
    /// Old places go at the back, behind those free the longest.
    pub(super) fn release(&self, index: u32, publish_null: impl FnOnce()) {
        let Some(state) = self.sparse(index) else {
            return;
        };
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(place) = state.swap(0, Ordering::AcqRel).checked_sub(1) {
            publish_null();
            free.push_back(place);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_title_and_dynamic_places_are_disjoint() {
        let null = KEEP_IN_PLACE + 6;
        let count = KEEP_IN_PLACE + 12;
        let places = Places::new(count, 2, null).unwrap();
        assert_eq!(places.get(KEEP_IN_PLACE - 1), Some(KEEP_IN_PLACE - 1));
        assert_eq!(places.get(count - 1), None);
        assert_eq!(places.claim(count - 1), Some(KEEP_IN_PLACE));
        assert_eq!(places.claim(KEEP_IN_PLACE), Some(KEEP_IN_PLACE + 1));
        assert_eq!(places.get(count), Some(null - 2));
        assert_eq!(places.get(count + 1), Some(null - 1));
        assert_eq!(places.claim(count + 2), None);
        assert_eq!(places.null(), null);
        assert_eq!(places.sink(), null - 3);
    }

    #[test]
    fn releasing_a_sparse_title_slot_unpublishes_it_and_reuses_it_last() {
        let first = KEEP_IN_PLACE;
        let places = Places::new(first + 20, 2, first + 5).unwrap();
        assert_eq!(places.claim(first), Some(first));
        let mut unpublished = false;
        places.release(first, || unpublished = true);
        assert!(unpublished);
        assert_eq!(places.get(first), None);
        assert_eq!(places.claim(first + 1), Some(first + 1));
        assert_eq!(places.claim(first + 2), Some(first));
        assert_eq!(places.claim(first + 3), None);
    }

    #[test]
    fn small_heaps_keep_their_title_and_dynamic_slots_contiguous() {
        let places = Places::new(24, 4, 48).unwrap();
        assert_eq!(places.get(23), Some(23));
        assert_eq!(places.get(24), Some(24));
        assert_eq!(places.get(27), Some(27));
        assert_eq!(places.get(28), None);
        assert_eq!(places.claim(48), None);
    }
}
