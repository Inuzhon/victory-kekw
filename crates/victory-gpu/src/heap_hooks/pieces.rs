use super::*;

/// `put(address, offset, len)` for the pieces of `[at, at + n)`: in the heap
/// a block at a time, at our address; outside it at the title's.
pub(crate) fn pieces(at: usize, n: usize, mut put: impl FnMut(usize, usize, usize)) {
    let (base, len) = heap();
    let mut offset = 0;
    while offset < n {
        let here = at + offset;
        let piece = if len != 0 && here.wrapping_sub(base) < len {
            let piece = (BLOCK - (here - base) % BLOCK)
                .min(n - offset)
                .min(base + len - here);
            put(ours(here), offset, piece);
            piece
        } else {
            let piece = if len != 0 && here < base {
                (base - here).min(n - offset)
            } else {
                n - offset
            };
            put(here, offset, piece);
            piece
        };
        offset += piece;
    }
}

/// Notes the slots of `[at, at + n)` that lie in the heap as `note`, after
/// their bytes are there: their blocks for the sync and for the watch too.
pub(crate) fn note(at: usize, n: usize, note: u8) {
    let (base, len) = heap();
    let (from, to) = (at.max(base), at.saturating_add(n).min(base + len));
    if len == 0 || from >= to {
        return;
    }
    let (slots, marks, told) = (
        CELLS.slots.load(Acquire),
        CELLS.blocks.load(Acquire),
        CELLS.told.load(Acquire),
    );
    // SAFETY: the tables are leaked, as long as the length says; every index
    // is of a byte inside the heap.
    unsafe {
        for slot in (from - base) / SLOT..=(to - 1 - base) / SLOT {
            (*slots.add(slot)).store(note, Release);
        }
        for block in (from - base) / BLOCK..=(to - 1 - base) / BLOCK {
            (*marks.add(block * LINE)).store(1, Release);
            if (*told.add(block * LINE)).swap(1, AcqRel) == 0 {
                CELLS.any.store(1, Release);
            }
        }
    }
}

/// Our own record (`crate::descriptor` view creation) of `bytes` at `at`:
/// written, and noted, if it is in the hooked heap. Whether it was (if not,
/// the caller writes it as before).
pub(crate) fn write(at: u64, bytes: &[u8]) -> bool {
    let at = at as usize;
    if !touches(at, bytes.len()) {
        return false;
    }
    pieces(at, bytes.len(), |to, offset, n| {
        // SAFETY: a record's bytes at our view of the heap (or the title's
        // address outside it), which is the title's memory to write.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr().add(offset), to as *mut u8, n) };
    });
    note(at, bytes.len(), RECORD);
    COUNTS[OURS].fetch_add(1, Relaxed);
    true
}

/// Our own copy of descriptors (`crate::descriptor::copy_simple`) of `n`
/// bytes from `from` to `to`: made, and noted, if it lands in the hooked
/// heap; what is there already is not written (`VICTORY_SAME_RECORDS=0`:
/// always). Whether it was (if not, the caller copies as before).
///
/// # Safety
/// Both ranges are the title's descriptor memory.
pub(crate) unsafe fn copy(to: u64, from: u64, n: usize) -> bool {
    let (to, from) = (to as usize, from as usize);
    if !touches(to, n) {
        return false;
    }
    // SAFETY: by the caller; reading the title's addresses of the heap is allowed.
    let same = unsafe {
        std::slice::from_raw_parts(to as *const u8, n)
            == std::slice::from_raw_parts(from as *const u8, n)
    };
    if crate::toggled!("VICTORY_SAME_RECORDS") && same {
        return true;
    }
    // (Overlapping ranges: from a copy of the source, which our view would not see change.)
    let held: Vec<u8>;
    let source = if from < to + n && to < from + n {
        // SAFETY: by the caller.
        held = unsafe { std::slice::from_raw_parts(from as *const u8, n) }.to_vec();
        held.as_ptr()
    } else {
        from as *const u8
    };
    pieces(to, n, |at, offset, len| {
        // SAFETY: by the caller; `at` is ours or the title's address of the piece.
        unsafe { std::ptr::copy_nonoverlapping(source.add(offset), at as *mut u8, len) };
    });
    note(to, n, RECORD);
    COUNTS[OURS].fetch_add(1, Relaxed);
    true
}

/// What the title's `memcpy`, `memmove` and `memset` were bound to before.
pub(crate) static REAL: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

pub(crate) type CopyFn = unsafe extern "system-unwind" fn(*mut u8, *const u8, usize) -> *mut u8;
pub(crate) type SetFn = unsafe extern "system-unwind" fn(*mut u8, i32, usize) -> *mut u8;

/// What the title's import of `name` (bound to `address`) is bound to: with
/// the hooks asked for, its `memcpy`, `memmove` and `memset` write the heap
/// through our view and note what they wrote; everything else they leave to
/// `address`.
pub fn import(name: &str, address: usize) -> usize {
    let (which, ours) = match name {
        "memcpy" => (0, copy_import as *const () as usize),
        "memmove" => (1, move_import as *const () as usize),
        "memset" => (2, set_import as *const () as usize),
        _ => return address,
    };
    if !on() {
        return address;
    }
    REAL[which].store(address, Relaxed);
    ours
}

unsafe extern "system-unwind" fn copy_import(to: *mut u8, from: *const u8, n: usize) -> *mut u8 {
    // SAFETY: the title's copy, by the function it was bound to.
    unsafe { copied(to, from, n, REAL[0].load(Relaxed)) }
}

unsafe extern "system-unwind" fn move_import(to: *mut u8, from: *const u8, n: usize) -> *mut u8 {
    // SAFETY: as above.
    unsafe { copied(to, from, n, REAL[1].load(Relaxed)) }
}

/// # Safety
/// `real` copies as `memmove` does; the rest are the title's.
#[inline]
pub(crate) unsafe fn copied(to: *mut u8, from: *const u8, n: usize, real: usize) -> *mut u8 {
    // SAFETY: the function the import was bound to, noted before the title ran.
    let real: CopyFn = unsafe { std::mem::transmute(real) };
    if !touches(to as usize, n) {
        // SAFETY: by the caller.
        return unsafe { real(to, from, n) };
    }
    let held: Vec<u8>;
    let source = if (from as usize) < to as usize + n && (to as usize) < from as usize + n {
        // SAFETY: by the caller.
        held = unsafe { std::slice::from_raw_parts(from, n) }.to_vec();
        held.as_ptr()
    } else {
        from
    };
    pieces(to as usize, n, |at, offset, len| {
        // SAFETY: by the caller; `at` is ours or the title's address of the piece.
        unsafe { real(at as *mut u8, source.add(offset), len) };
    });
    note(to as usize, n, RECORD);
    COUNTS[COPIES].fetch_add(1, Relaxed);
    to
}

unsafe extern "system-unwind" fn set_import(to: *mut u8, byte: i32, n: usize) -> *mut u8 {
    // SAFETY: as in `copied`.
    let real: SetFn = unsafe { std::mem::transmute(REAL[2].load(Relaxed)) };
    if !touches(to as usize, n) {
        // SAFETY: the title's, as it asked.
        return unsafe { real(to, byte, n) };
    }
    pieces(to as usize, n, |at, _, len| {
        // SAFETY: as in `copied`.
        unsafe { real(at as *mut u8, byte, len) };
    });
    note(to as usize, n, RECORD);
    COUNTS[COPIES].fetch_add(1, Relaxed);
    to
}

/// What the title has at `[at, at + len)` changed with no hooked write: the
/// runtime mapped or unmapped it, or the kernel, DirectStorage or our
/// copy-back wrote it. Every slot of the heap there is noted written. Called
/// with the runtime's locks held: takes no lock, calls nothing that does.
pub(crate) fn changed(at: usize, len: usize) {
    let (base, n) = heap();
    let (from, to) = (at.max(base), at.saturating_add(len).min(base + n));
    if n == 0 || from >= to {
        return;
    }
    note(from, to - from, RECORD);
    COUNTS[CHANGED].fetch_add(1, Relaxed);
}

/// What the title's addresses `[at, at + len)` show is no longer what they
/// showed (the runtime maps or unmaps them, `crate::inplace::views_gone`):
/// the heap's blocks there have their way to our view asked for again at
/// their next write. Takes no lock.
pub(crate) fn views_gone(at: usize, len: usize) {
    let (base, n) = heap();
    let (from, to) = (at.max(base), at.saturating_add(len).min(base + n));
    if n == 0 || from >= to {
        return;
    }
    let deltas = CELLS.deltas.load(Acquire);
    for block in (from - base) / BLOCK..=(to - 1 - base) / BLOCK {
        // SAFETY: the tables are leaked, as long as the length says.
        unsafe { (*deltas.add(block)).store(0, Release) };
    }
}

/// Tells the write watch of the heap's blocks written through our view since
/// it was last told: before any answer it gives about title memory
/// (`crate::watch`), so that a host copy of the buffer the heap shares
/// memory with takes them again.
#[inline]
pub(crate) fn tell_watch() {
    if !HOOKED.load(Relaxed) || CELLS.any.load(Relaxed) == 0 || CELLS.any.swap(0, AcqRel) == 0 {
        return;
    }
    let (base, len) = heap();
    let told = CELLS.told.load(Acquire);
    if len == 0 || told.is_null() {
        return;
    }
    for block in 0..len.div_ceil(BLOCK) {
        // SAFETY: the table is leaked, as long as the length says.
        let mark = unsafe { &*told.add(block * LINE) };
        if mark.load(Relaxed) != 0 && mark.swap(0, AcqRel) != 0 {
            crate::watch::written_beside(base + block * BLOCK);
            COUNTS[TOLD].fetch_add(1, Relaxed);
        }
    }
}
