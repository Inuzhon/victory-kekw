use super::*;

/// The adopted heap: its first byte, slots and blocks, and the journal's
/// tables the sync reads (the cells point at these and the others).
pub(crate) struct Tables {
    pub(crate) start: usize,
    pub(crate) count: usize,
    pub(crate) blocks: usize,
    pub(crate) slots: &'static [AtomicU8],
    pub(crate) marks: &'static [AtomicU8],
}

pub(crate) static ADOPTED: std::sync::RwLock<Option<Tables>> = std::sync::RwLock::new(None);

/// A placed shader-visible view heap of `count` records at `start`: the first
/// such is hooked, if the hooks are on. Whether it is.
pub(crate) fn adopt(start: u64, count: u32) -> bool {
    working() && adopt_now(start as usize, count as usize)
}

pub(crate) fn adopt_now(start: usize, count: usize) -> bool {
    let mut adopted = ADOPTED.write().unwrap_or_else(|e| e.into_inner());
    if adopted.is_some() {
        tracing::info!(
            start = format_args!("{start:#x}"),
            count,
            "heap hooks: another placed view heap, synced by its pages as before"
        );
        return false;
    }
    if !start.is_multiple_of(BLOCK) || count == 0 {
        tracing::warn!(
            start = format_args!("{start:#x}"),
            count,
            "heap hooks: a view heap that does not begin on 64 KiB, synced by its pages as before"
        );
        return false;
    }
    let len = count * SLOT;
    let blocks = len.div_ceil(BLOCK);
    // (Never freed: a stub may be noting while the heap goes. One more of
    // each: a store's last byte may lie past the end.)
    let bytes =
        |n: usize| -> &'static [AtomicU8] { Box::leak((0..n).map(|_| AtomicU8::new(0)).collect()) };
    let deltas: &'static [AtomicU64] = Box::leak((0..=blocks).map(|_| AtomicU64::new(0)).collect());
    let (slots, marks, told) = (
        bytes(count + 1),
        bytes((blocks + 1) * LINE),
        bytes((blocks + 1) * LINE),
    );
    // Everything written before: the first round reads the heap whole.
    slots[..count].iter().for_each(|s| s.store(RECORD, Relaxed));
    (0..blocks).for_each(|block| marks[block * LINE].store(1, Relaxed));
    CELLS.deltas.store(deltas.as_ptr().cast_mut(), Release);
    CELLS.slots.store(slots.as_ptr().cast_mut(), Release);
    CELLS.blocks.store(marks.as_ptr().cast_mut(), Release);
    CELLS.told.store(told.as_ptr().cast_mut(), Release);
    CELLS.base.store(start as u64, Release);
    // Last: a stub that sees a length sees the rest (the mirror's, which it
    // compares first, after the cells').
    CELLS.len.store(len as u64, Release);
    mirror(start as u64, len as u64);
    *adopted = Some(Tables {
        start,
        count,
        blocks,
        slots,
        marks,
    });
    tracing::info!(
        start = format_args!("{start:#x}"),
        count,
        blocks,
        "heap hooks: the title's view heap is synced by what its hooked writers note, not by its pages; its memory stays guarded (VICTORY_HEAP_HOOKS)"
    );
    true
}

/// The heap at `start` goes: nothing more is hooked for it.
pub(crate) fn let_go(start: u64) {
    let mut adopted = ADOPTED.write().unwrap_or_else(|e| e.into_inner());
    if adopted.as_ref().is_some_and(|t| t.start == start as usize) {
        mirror(start, 0);
        CELLS.len.store(0, Release);
        *adopted = None;
        tracing::info!(
            start = format_args!("{start:#x}"),
            "heap hooks: the hooked view heap went"
        );
    }
}

/// Whether the heap at `start` is the hooked one.
pub(crate) fn adopted(start: u64) -> bool {
    ADOPTED
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|t| t.start == start as usize)
}

/// The hooked heap's first byte and length (0: none).
#[inline]
pub(crate) fn heap() -> (usize, usize) {
    let len = CELLS.len.load(Acquire) as usize;
    (CELLS.base.load(Relaxed) as usize, len)
}

/// The hooked heap's first byte and length (0: none), for `crate::pool_hooks`.
/// (Kept as the donor has it. The pool hooks, its only caller, are not ported:
/// they note what they wrote in a journal this fork does not have.)
#[allow(dead_code)]
pub(crate) fn hooked_heap() -> (usize, usize) {
    heap()
}

/// Whether `[at, at + n)` touches the hooked heap.
#[inline]
pub(crate) fn touches(at: usize, n: usize) -> bool {
    let (base, len) = heap();
    len != 0 && n != 0 && at < base + len && base < at.saturating_add(n)
}

/// The stubs' call: what to add to a title address of the heap's block
/// `block` for ours, noted in its entry; 1 if there is no view of ours (the
/// store goes to the title's address).
pub(crate) extern "system" fn resolve(block: u64) -> u64 {
    std::panic::catch_unwind(|| way(block as usize)).unwrap_or(1)
}

pub(crate) fn way(block: usize) -> u64 {
    let (base, len) = heap();
    if len == 0 || block >= len.div_ceil(BLOCK) {
        return 1;
    }
    let page = base + block * BLOCK;
    // No change of mapping meanwhile (the runtime's own change, if one is
    // under way, ends first).
    let _reading = crate::watch::title_memory_reading();
    let Some((ours, _)) = crate::inplace::beside_page(page) else {
        // (Not noted: the page may be shown in a moment.)
        COUNTS[NO_WAY].fetch_add(1, Relaxed);
        return 1;
    };
    let delta = ours.wrapping_sub(page) as u64;
    // SAFETY: the tables are leaked, as long as the length says (`block` is inside).
    unsafe { (*CELLS.deltas.load(Acquire).add(block)).store(delta, Release) };
    COUNTS[WAYS].fetch_add(1, Relaxed);
    delta
}

/// The address to write the heap's byte at `at` at: ours, or the title's if
/// there is no view of ours. `at` lies in the heap.
pub(crate) fn ours(at: usize) -> usize {
    let (base, _) = heap();
    let block = (at - base) / BLOCK;
    // SAFETY: as in `way`.
    let known = unsafe { (*CELLS.deltas.load(Acquire).add(block)).load(Acquire) };
    match if known == 0 { way(block) } else { known } {
        1 => at,
        delta => at.wrapping_add(delta as usize),
    }
}
