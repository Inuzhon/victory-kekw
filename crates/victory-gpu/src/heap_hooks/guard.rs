use super::*;

/// At a round of the sync of the heap at `start` (`take`: its watch's
/// changed pages of a range, which guards them again): its blocks that are
/// neither guarded nor known unmapped are guarded again, and what was written
/// there is noted. A block stays read-only at the title's addresses for as
/// long as the heap is hooked, or else this reads it.
pub(crate) fn reguard(start: u64, take: impl Fn(usize, usize) -> Vec<(usize, usize)>) {
    let (base, len) = heap();
    if len == 0 || base != start as usize {
        return;
    }
    let (first, last) = (base / BLOCK, (base + len).div_ceil(BLOCK));
    if (first..last).all(|block| crate::watch::guards_any(block * BLOCK, 1)) {
        return;
    }
    let open = crate::watch::unguarded(first, last);
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for block in open {
        match runs.last_mut() {
            Some((_, end)) if *end == block => *end += 1,
            _ => runs.push((block, block + 1)),
        }
    }
    for (from, to) in runs {
        COUNTS[REGUARDED].fetch_add((to - from) as u64, Relaxed);
        for (at, end) in take(from * BLOCK, to * BLOCK) {
            note(at, end - at, RECORD);
        }
    }
}

/// The slots of the heap at `start` written with records since the last
/// call, as runs `(first, count)` within a block each, their notes cleared;
/// `None` if it is not the hooked heap. Slots noted as no record, or given
/// back, are cleared and left out: they are not read.
pub(crate) fn take(start: u64) -> Option<Vec<(u32, u32)>> {
    let adopted = ADOPTED.read().unwrap_or_else(|e| e.into_inner());
    let t = adopted.as_ref().filter(|t| t.start == start as usize)?;
    let mut runs: Vec<(u32, u32)> = Vec::new();
    let mut seen = [0u64; 4];
    let mut blocks = 0;
    for block in 0..t.blocks {
        let mark = &t.marks[block * LINE];
        // Cleared before its slots are read: a note made meanwhile marks it again.
        if mark.load(Relaxed) == 0 || mark.swap(0, AcqRel) == 0 {
            continue;
        }
        blocks += 1;
        let first = block * SLOTS_A_BLOCK;
        for (i, slot) in t.slots[first..(first + SLOTS_A_BLOCK).min(t.count)]
            .iter()
            .enumerate()
        {
            if slot.load(Relaxed) == 0 {
                continue;
            }
            let state = slot.swap(0, AcqRel);
            seen[usize::from(state.min(3))] += 1;
            if state != RECORD {
                continue;
            }
            let index = (first + i) as u32;
            match runs.last_mut() {
                Some((at, n))
                    if *at + *n == index && !(index as usize).is_multiple_of(SLOTS_A_BLOCK) =>
                {
                    *n += 1
                }
                _ => runs.push((index, 1)),
            }
        }
    }
    for (count, n) in [
        (RECORDS, seen[1]),
        (OTHERS, seen[2]),
        (FREES, seen[3]),
        (BLOCKS, blocks),
        (RUNS, runs.len() as u64),
        (TAKES, 1),
    ] {
        COUNTS[count].fetch_add(n, Relaxed);
    }
    Some(runs)
}

/// Whether a write into the hooked heap that no hook took stops the process
/// (`VICTORY_HEAP_HOOKS_STRICT=1`); else it is taken as before and its writer
/// is traced ([`dynamic`]), for a hook later.
pub(crate) fn strict() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_HEAP_HOOKS_STRICT").is_ok_and(|v| v.trim() == "1"))
}

/// A writer of hooked memory that no hook took, by what it wrote (0: the
/// hooked heap, 1: the pools of `crate::pool_hooks`), its place and its
/// caller's: the stack of its first faults, how often it faulted (in all and
/// since the last line), the blocks, the frames of its first and last fault,
/// an address it wrote, and where that lies (the pools': which pool).
pub(crate) struct Writer {
    pub(crate) stack: Vec<usize>,
    pub(crate) count: u64,
    pub(crate) recent: u64,
    pub(crate) blocks: std::collections::BTreeSet<usize>,
    pub(crate) first: u64,
    pub(crate) last: u64,
    pub(crate) at: usize,
    pub(crate) region: Option<String>,
}

/// [`Writer::region`]'s kinds: the heap's writers, the pools'.
pub(crate) const HEAP_WRITER: u8 = 0;
pub(crate) const POOL_WRITER: u8 = 1;

pub(crate) static WRITERS: std::sync::Mutex<std::collections::BTreeMap<(u8, usize, usize), Writer>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Where the trace of the writers goes (`heap-writers.tsv` beside the crash
/// log, told by the launcher).
pub(crate) static TRACE: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// Told by the launcher: the trace of the writers no hook took goes to `path`
/// (every ten seconds and at the end, [`write_trace`]).
pub fn trace_to(path: std::path::PathBuf) {
    *TRACE.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
}

/// A write of `writer` (called from `caller`; the stack of the fault in
/// `context`) into the heap at `heap_at`, that no hook took: traced, and the
/// whole block noted written, since what it wrote is not known. The fault is
/// then taken as any (the block is opened), and the block guarded again at the
/// next round of the sync ([`reguard`]), so that its next write is seen too.
pub(crate) fn dynamic(
    rip: usize,
    context: *const windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
    heap_at: usize,
) {
    traced(HEAP_WRITER, rip, context, heap_at, || None);
    COUNTS[DYNAMIC].fetch_add(1, Relaxed);
    changed(heap_at / BLOCK * BLOCK, BLOCK);
}
