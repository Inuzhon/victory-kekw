use super::*;

impl Due {
pub(crate) fn with_capacity(again: usize, fresh: usize, checked: usize) -> Self {
    Due {
        again: Vec::with_capacity(again),
        fresh: Vec::with_capacity(fresh),
        checked: Vec::with_capacity(checked),
    }
}

/// Up to `max` of them, in the order [`TextureQueue::due`] serves them.
#[cfg(test)]
pub(crate) fn order(self, max: usize) -> Vec<(u32, u64)> {
    self.ordered(max).0
}

/// [`Due::order`], and beside it what [`TextureQueue::checked`] said of
/// each when they were taken.
pub(crate) fn ordered(self, max: usize) -> (Vec<(u32, u64)>, Vec<Option<Checked>>) {
    self.ordered_with(max, |index| crate::sampled::sampled_lately(index, 60) == Some(true))
}

pub(crate) fn ordered_with(
    self,
    max: usize,
    mut hot_slot: impl FnMut(u32) -> bool,
) -> (Vec<(u32, u64)>, Vec<Option<Checked>>) {
    if max == 0 {
        return (Vec::new(), Vec::new());
    }
    let Due { mut again, mut fresh, checked } = self;
    let cap = (again.len() + fresh.len()).min(max);
    let mut order: Vec<(u32, u64)> = Vec::with_capacity(cap);
    let mut known: Vec<Option<Checked>> = Vec::with_capacity(cap);

    // Missing or un-uploaded textures that shaders sampled recently go
    // first so speculative fingerprint rechecks (`FLAG_CHECKED`) never
    // starve visible scene textures out of a time-bounded pass.
    let mut hot = Vec::new();
    fresh.retain(|&(index, write)| {
        if hot_slot(index) {
            hot.push((index, write));
            false
        } else {
            true
        }
    });
    again.retain(|&(index, write, checked_pos)| {
        if checked_pos == NO_CHECKED && hot_slot(index) {
            hot.push((index, write));
            false
        } else {
            true
        }
    });
    if !hot.is_empty() {
        if hot.len() > max {
            hot.select_nth_unstable_by_key(max, |e| std::cmp::Reverse(e.1));
            hot.truncate(max);
        }
        hot.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
        order.extend(hot);
        known.resize(order.len(), None);
    }

    let need = max - order.len();
    if need > 0 && !again.is_empty() {
        // By the number of the write, counted over the run.
        if again.len() > need {
            again.select_nth_unstable_by_key(need, |e| std::cmp::Reverse(e.1));
            again.truncate(need);
        }
        again.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
        for &(index, write, checked_pos) in &again {
            order.push((index, write));
            known.push((checked_pos != NO_CHECKED).then(|| checked[checked_pos as usize]));
        }
    }

    let need = max - order.len();
    if need > 0 && !fresh.is_empty() {
        if fresh.len() > need {
            // Only select the `top_n` newest and `bot_n` oldest entries
            // instead of sorting the entire fresh backlog.
            let top_n = need.div_ceil(2);
            let bot_n = need / 2;
            fresh.select_nth_unstable_by_key(top_n, |e| std::cmp::Reverse(e.1));
            let (top, rest) = fresh.split_at_mut(top_n);
            top.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
            if bot_n > 0 {
                rest.select_nth_unstable_by_key(bot_n, |e| e.1);
                let bot = &mut rest[..bot_n];
                bot.sort_unstable_by_key(|e| e.1);
                for i in 0..bot_n {
                    order.push(top[i]);
                    order.push(bot[i]);
                }
            }
            if top_n > bot_n {
                order.push(top[bot_n]);
            }
        } else {
            fresh.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
            let (mut new, mut old) = (0, fresh.len());
            while new < old && order.len() < max {
                order.push(fresh[new]);
                new += 1;
                if new < old && order.len() < max {
                    old -= 1;
                    order.push(fresh[old]);
                }
            }
        }
    }
    known.resize(order.len(), None);
    (order, known)
}
}


impl QueueOp {
pub(crate) fn index(self) -> u32 {
    match self {
        QueueOp::Write { index, .. } | QueueOp::RemoveIf { index, .. } => index,
    }
}
}


impl QueueBatch {
pub(crate) fn has_slot(&self, index: u32) -> bool {
    let bit = 1u64 << (index & 63);
    self.seen_bits & bit != 0 && self.ops.iter().any(|op| op.index() == index)
}

pub(crate) fn push(&mut self, host: &HostHeap, op: QueueOp) {
    self.seen_bits |= 1u64 << (op.index() & 63);
    self.ops.push(op);
    if self.ops.len() >= queue_batch_max() {
        self.flush(host);
    }
}

pub(crate) fn apply(&mut self, textures: &mut TextureQueue, slot_state: &[std::sync::atomic::AtomicU32]) {
    use std::sync::atomic::Ordering::{Acquire, SeqCst};
    #[derive(Clone, Copy)]
    enum Applied {
        Write { index: u32, state: u32, write: u64 },
        Remove { index: u32, state: u32, frame: u64 },
    }
    let verify = |applied: &mut [Option<Applied>; Self::LIMIT], count: &mut usize, textures: &mut TextureQueue| {
        if *count == 0 {
            return;
        }
        std::sync::atomic::fence(SeqCst);
        for item in applied[..*count].iter().flatten().copied() {
            match item {
                Applied::Write { index, state, write } => {
                    if let Some(a) = slot_state.get(index as usize) {
                        let after = a.load(Acquire);
                        if after != state && after & 1 == 0 {
                            textures.done(index, write);
                        }
                    }
                }
                Applied::Remove { index, state, frame } => {
                    if let Some(a) = slot_state.get(index as usize) {
                        let after = a.load(Acquire);
                        if after != state && after & 1 != 0 {
                            textures.written(index, frame, 0, false);
                        }
                    }
                }
            }
        }
        *count = 0;
    };
    self.seen_bits = 0;
    let mut applied = [None; Self::LIMIT];
    let mut count = 0usize;
    for op in self.ops.drain(..) {
        let atom = slot_state.get(op.index() as usize);
        match op {
            QueueOp::Write { index, state, frame, due, seen } => {
                if atom.is_some_and(|a| a.load(Acquire) != state) {
                    continue;
                }
                if let Some(write) = textures.written_returning(index, frame, due, seen)
                    && atom.is_some()
                {
                    applied[count] = Some(Applied::Write { index, state, write });
                    count += 1;
                }
            }
            QueueOp::RemoveIf { index, state, write, frame } => {
                if atom.is_some_and(|a| a.load(Acquire) != state) {
                    continue;
                }
                if textures.done_if(index, write) && atom.is_some() {
                    applied[count] = Some(Applied::Remove { index, state, frame });
                    count += 1;
                }
            }
        }
        if count == Self::LIMIT {
            verify(&mut applied, &mut count, textures);
        }
    }
    verify(&mut applied, &mut count, textures);
}

pub(crate) fn flush(&mut self, host: &HostHeap) {
    if self.ops.is_empty() {
        return;
    }
    let mut textures = host.queue(super::super::super::queue_site::WRITE);
    self.apply(&mut textures, &host.slot_state);
}
}


impl<'a> QueueFlusher<'a> {
pub(crate) fn new(host: &'a HostHeap) -> Self {
    QueueFlusher { host, batch: QueueBatch::default() }
}

pub(crate) fn same_host(&self, host: &HostHeap) -> bool {
    std::ptr::eq(self.host, host)
}

pub(crate) fn mirror(&mut self, index: u32, handle: u64, for_draw: bool) -> Option<View> {
    self.host.mirror_batched(index, handle, for_draw, &mut self.batch)
}

pub(crate) fn mirror_tabled(&mut self, index: u32, handle: u64) -> Option<(View, bool)> {
    self.host.mirror_tabled_batched(index, handle, &mut self.batch)
}

/// [`HostHeap::mirror_for_pass`], batched as [`QueueFlusher::mirror`].
pub(crate) fn mirror_for_pass(&mut self, index: u32, handle: u64) -> Option<View> {
    if !crate::asked_for!("VICTORY_HEAP_LOOK_QUIET") {
        return self.mirror(index, handle, true);
    }
    FOR_PASS.set(true);
    let view = self.mirror(index, handle, true);
    FOR_PASS.set(false);
    view
}
}
