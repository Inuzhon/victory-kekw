use super::*;

/// Whether the refreshes of host copies go the light way
/// (`VICTORY_LIGHT_REFRESH=0`: as before): view memory nothing wrote since
/// it was last asked about is known by its bits ([`PUBLISHED`]), a copy
/// nothing of whose range changed is told so before any thread is woken
/// for it (`crate::host`, `Shadow::nothing_new`), and the ends of a range,
/// pages the range holds in part, are not copied again at every refresh
/// (`Shadow::copy_stale`).
///
/// A frame asked about view memory some 1,500 times, for nearly all of it
/// to hear that nothing was written, on up to seven threads at once, each
/// asking under the guards' one lock and behind [`ASKING`]'s: 94 ms a frame
/// of all threads' time (run record-1), most of it waiting.
pub(crate) fn light() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIGHT_REFRESH").is_none_or(|v| v != "0"))
}

/// Whether a write fault that waits for another's opening of its block, or
/// finds the block guarded no more, asks Windows whether the address is
/// writable before the write is made again (`VICTORY_FAULT_ASK=1`: as
/// before; off by default: [`OPEN_DONE`] and [`again`]).
pub(crate) fn fault_asks() -> bool {
    crate::asked_for!("VICTORY_FAULT_ASK")
}

/// Whether this thread's write to `at`, which faulted, is made again with no
/// question asked: the block is open by what our bits say, so the write goes
/// through. `most` times in a row for one address (each within a millisecond
/// of the one before); after that `false`, and the caller asks Windows, as
/// before: what is read-only for another reason than ours faults `most`
/// times more and is then looked at as it always was.
pub(crate) fn again(at: usize, most: u32) -> bool {
    again_at(at, most, std::time::Instant::now())
}

pub(crate) fn again_at(at: usize, most: u32, now: std::time::Instant) -> bool {
    const NEAR: std::time::Duration = std::time::Duration::from_millis(1);
    let (last, times, when) = AGAIN.get();
    let recent = last == at && when.is_some_and(|w| now.saturating_duration_since(w) < NEAR);
    let times = if recent { times } else { 0 };
    if times >= most {
        AGAIN.set((at, times, Some(now)));
        return false;
    }
    AGAIN.set((at, times + 1, Some(now)));
    true
}

/// Whether a write fault opens a guarded block without the guards' lock
/// (`VICTORY_FAULT_UNLOCKED=0` turns it off; on by default, or flipped while
/// the title runs by `VICTORY_AB`).
///
/// Under the lock the title's threads waited for it more than they did
/// anything else in a fault: of 281 ms in the handler in 14 frames of play
/// (2,729 faults), 252 ms were waits for the guards' lock, up to 5 ms at a
/// time, most of them behind other faults that were waiting too, the rest
/// behind refreshes guarding; the faults themselves took 8 microseconds at
/// the median (timeline tl.190; tl.130 and tl2's tl.185 the same). Here the
/// fault changes the protection and the bits itself, and the guards' notes
/// of the block are brought up to date by the next holder of the lock
/// ([`settle`]); [`OPENING`] says why that misses nothing. A fault on a
/// block another thread is opening waits for that one (100 microseconds at
/// most), and one with every view of its page to open
/// (`VICTORY_OPEN_ONE_VIEW=0`) goes the locked way.
pub(crate) fn unlocked() -> bool {
    #[cfg(test)]
    if UNLOCKED_IN_TEST.get() {
        return true;
    }
    crate::toggled!("VICTORY_FAULT_UNLOCKED")
}

/// Held by every test that maps, guards or asks about views of its own: the
/// guards, the views and the askings are global, so tests beside each other
/// see each other's. A view one test maps beside another's guarded block
/// makes that block be told as written again (a range a test expects clean
/// came back with its page), and one test's asking can take a write another
/// waits for. (After TaynanGT/Vice-Tay#246.) A test that runs others as part
/// of it (`faults_that_take_no_lock_tell_the_same`) holds it for them: on the
/// thread that holds it, it is not taken again.
#[cfg(test)]
pub(crate) fn one_view_test() -> ViewTest {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if VIEW_TEST_HELD.get() {
        return ViewTest(None);
    }
    let held = ONE.lock().unwrap_or_else(|e| e.into_inner());
    VIEW_TEST_HELD.set(true);
    ViewTest(Some(held))
}

/// Opens guarded block `block` for a write fault without the guards' lock
/// ([`unlocked`]); whether it is writable now. `false`: the caller opens it
/// under the lock, as before, with nothing changed here but what that does
/// again (another thread is opening it, every view is to be opened, or its
/// protection could not be changed).
pub(crate) fn open_unlocked(block: usize) -> bool {
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    #[cfg(feature = "diagnostics")]
    let began = std::time::Instant::now();
    if OPENING.swap_on(block) {
        return false;
    }
    // (Looked at after the bit above is set: see `ALIASED`.)
    let others: Vec<usize> = if ALIASED.any(block, block + 1) {
        if !open_one_view() {
            // Nothing done yet: as if the bit had never been set.
            OPENING.clear(block);
            return false;
        }
        crate::inplace::pages_of(block * BLOCK).into_iter().map(|page| page / BLOCK).filter(|&other| other != block).collect()
    } else {
        Vec::new()
    };
    // All told as written before the first can be.
    for &other in &others {
        TOLD.set(other);
        BESIDE.set(other);
    }
    BESIDE.set(block);
    for &other in &others {
        PUBLISHED.clear(other);
    }
    PUBLISHED.clear(block);
    put_count(block).store(0, Relaxed);
    let at = std::time::Instant::now();
    let mut old = 0;
    // SAFETY: a block we made read-only.
    let mut done = unsafe { VirtualProtect((block * BLOCK) as *const _, BLOCK, PAGE_READWRITE, &mut old) } != 0;
    // `old == PAGE_READWRITE`: another fault had already made it writable,
    // and this one found it so; a guard taken since must be kept.
    let took = !(done && old == PAGE_READWRITE);
    if done && !matches!(old, PAGE_READONLY | PAGE_READWRITE) {
        // Not what we left there (as in `unguard`): other memory's, which
        // keeps its protection.
        // SAFETY: as above.
        unsafe { VirtualProtect((block * BLOCK) as *const _, BLOCK, old, &mut old) };
        done = false;
    }
    if done {
        OPEN_DONE.set(block);
    }
    #[cfg(feature = "diagnostics")]
    let told = others.len();
    // After the protection: who settles it may let the block be guarded again.
    {
        let mut opened = OPENED.lock().unwrap_or_else(|e| e.into_inner());
        opened.push(Opened { block, at, others, hot: hot(), took });
        TO_SETTLE.store(opened.len(), SeqCst);
    }
    #[cfg(feature = "diagnostics")]
    {
        tally(8, at.elapsed().as_nanos() as u64);
        if done {
            let ns = began.elapsed().as_nanos() as u64;
            FAULTS[3].fetch_add(1, Relaxed);
            FAULTS[4].fetch_add(ns, Relaxed);
            crate::faultbook::note(crate::faultbook::What::Unlocked, block, told, ns);
        }
    }
    done
}

/// Brings into the guards' notes the blocks faults opened without their lock
/// ([`open_unlocked`]): as [`open`] and [`unguard`] do for a block a write
/// fault opened, but for the protection, which is changed already. Done by
/// whoever takes the lock, before anything else ([`guards`]).
pub(crate) fn settle(g: &mut Guards) {
    use std::sync::atomic::Ordering::SeqCst;
    if TO_SETTLE.load(SeqCst) == 0 {
        return;
    }
    let opened = {
        let mut opened = OPENED.lock().unwrap_or_else(|e| e.into_inner());
        TO_SETTLE.store(0, SeqCst);
        std::mem::take(&mut *opened)
    };
    for Opened { block, at, mut others, hot, took } in opened {
        if !took {
            // Another fault opened this block and was settled in between, so
            // a guard taken since is still the one that owns the memory.
            // Leave it, its notes and PUBLISHED alone: clear only this
            // entry's bits, or `unsettled` would stay true for ever.
            for &other in &others {
                TOLD.clear(other);
            }
            OPEN_DONE.clear(block);
            OPENING.clear(block);
            continue;
        }
        if g.aliased.contains(block) {
            if others.is_empty() {
                // Guarded with its other views after the fault looked: they
                // were not clean then (one is made so only with every other
                // view read-only and none being opened), and are not now.
                others = crate::inplace::pages_of(block * BLOCK)
                    .into_iter()
                    .map(|page| page / BLOCK)
                    .filter(|&other| other != block)
                    .collect();
            }
            g.unalias(block);
        }
        for &other in &others {
            g.clean.remove(other);
            PUBLISHED.clear(other);
        }
        if g.protected.remove(block) {
            g.clean.remove(block);
            g.soft.remove(block);
            PUBLISHED.clear(block);
            PROTECTED.clear(block);
        }
        g.opened_at(block, at, hot);
        // (Another fault may have told the same views: they are not clean
        // now, and its own block keeps them so, `protect_alias`.)
        for &other in &others {
            TOLD.clear(other);
        }
        OPEN_DONE.clear(block);
        OPENING.clear(block);
    }
}

/// Whether a block of `[first, last)` is being opened by a fault without the
/// guards' lock, or is another view of such a block's page, and the guards'
/// notes of it are not settled yet.
pub(crate) fn unsettled(first: usize, last: usize) -> bool {
    OPENING.any(first, last) || TOLD.any(first, last)
}

pub(crate) fn put_count(block: usize) -> &'static std::sync::atomic::AtomicU32 {
    &PUT[block % PUT.len()]
}

/// Whether a block of `[at, at + len)` is (or is about to be) read-only by
/// our hand. `len` is not 0.
#[inline]
pub(crate) fn guards_any(at: usize, len: usize) -> bool {
    PROTECTED.any(at / BLOCK, (at.saturating_add(len) - 1) / BLOCK + 1)
}

/// The title's bytes for a guarded block, put in by `put` at our own view of
/// the same page: it is given what to add to an address of the block (as by
/// `wrapping_add`). `weight`: how much of the block's share it is.
pub(crate) fn put_beside(block: usize, weight: u32, put: impl FnOnce(usize)) -> Beside {
    use std::sync::atomic::Ordering::Relaxed;
    // (Being opened by a fault that took no lock: guarded no more.)
    if !light() || !view_guard() || !PROTECTED.any(block, block + 1) || OPENING.any(block, block + 1) {
        return Beside::Cannot;
    }
    let count = put_count(block);
    if count.load(Relaxed) + weight > crate::titlewrite::MOST {
        return Beside::Full;
    }
    // No mapping changes until all is told: a view of the page that came
    // after the look at them would not be.
    let Some(_reading) = title_memory_reading_now() else {
        return Beside::Cannot;
    };
    let Some((page, shown)) = crate::inplace::beside_page(block * BLOCK) else {
        return Beside::Cannot;
    };
    put(page.wrapping_sub(block * BLOCK));
    count.fetch_add(weight, Relaxed);
    for view in shown.iter().filter(|&&view| view != 0) {
        BESIDE.set(view / BLOCK);
    }
    for view in shown.iter().filter(|&&view| view != 0) {
        PUBLISHED.clear(view / BLOCK);
    }
    Beside::Done
}

/// A faulting store of the title's leaves `block` as it is: whether it may be
/// left out (until that has been so often, since the block was taken, that
/// the faults cost more than opening it).
pub(crate) fn nothing_put(block: usize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let count = put_count(block);
    count.load(Relaxed) < crate::titlewrite::MOST && count.fetch_add(1, Relaxed) < crate::titlewrite::MOST
}

/// Descriptor heap hooks (`crate::heap_hooks`): the 64 KiB block of title
/// memory at `at` was written through our own view of its page, with no
/// fault. It is told as written at every address the title shows the page
/// at, as [`put_beside`] tells it: the guard stays, the block is no longer
/// known by its bit, and the next asking takes it.
pub(crate) fn written_beside(at: usize) {
    let page = at / BLOCK * BLOCK;
    let mut views = crate::inplace::pages_of(page);
    if views.is_empty() {
        views.push(page);
    }
    for &view in &views {
        BESIDE.set(view / BLOCK);
    }
    for view in views {
        PUBLISHED.clear(view / BLOCK);
    }
}

/// Descriptor heap hooks: the blocks of `[first, last)` that are neither
/// guarded nor known to be unmapped (memory that is to stay guarded, and was
/// opened by a change of mapping or by a write of ours).
pub(crate) fn unguarded(first: usize, last: usize) -> Vec<usize> {
    let g = guards();
    (first..last)
        .filter(|&block| !g.protected.contains(block) && !g.absent.contains(block))
        .collect()
}

/// The title is about to write block by block around `at`: as by a fault.
pub(crate) fn opened_for_writing(at: usize) {
    let mut g = guards();
    if open(&mut g, at, at + 1) != 0 {
        g.opened(at / BLOCK);
    }
}

/// An asking made blocks in `[first, last)` clean (or confirmed known
/// placeholder holes) and noted any writes in the journal.
pub(crate) fn publish_range(first: usize, last: usize) {
    let g = guards();
    for word in first / 64..last.div_ceil(64) {
        let mask = in_word(word * 64, first, last);
        let ok = (g.clean.word(word) | g.held.word(word)) & mask;
        for bit in BitsOf(ok) {
            let page = word * 64 + bit;
            if !unsettled(page, page + 1) {
                PUBLISHED.set(page);
                if BESIDE.any(page, page + 1) || unsettled(page, page + 1) {
                    PUBLISHED.clear(page);
                }
            }
        }
    }
}

pub(crate) fn clean_or_held(g: &Guards, first: usize, last: usize) -> bool {
    for word in first / 64..last.div_ceil(64) {
        let mask = in_word(word * 64, first, last);
        if (g.clean.word(word) | g.held.word(word)) & mask != mask {
            return false;
        }
    }
    true
}

/// Whether placeholders are known for what they are (`VICTORY_KNOWN_HOLES=0`:
/// every hole is looked at at every asking, as before).
///
/// Most ranges asked about have holes, reservations the title maps its pages
/// into as it streams (231,000 regions, 1,125 of a frame's 1,530 asked view
/// ranges, run next1-1). Such a range was never known whole: each asking put
/// a question to Windows for each of its holes, under the guards' lock, and
/// 111 ms a frame of all threads' time went into waiting for that lock.
pub(crate) fn known_holes() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_KNOWN_HOLES").is_none_or(|v| v != "0") && light())
}

/// Whether `block` lies in a placeholder: a reservation in which pages come
/// to be only by mapping a view (or an allocation) in its place, which an
/// ordinary commit cannot do.
pub(crate) fn placeholder(block: usize) -> bool {
    /// `MEMORY_REGION_INFORMATION` (ntddk).
    #[repr(C)]
    #[derive(Default)]
    struct Region {
        allocation_base: usize,
        allocation_protect: u32,
        region_type: u32,
        region_size: usize,
        commit_size: usize,
        partition_id: usize,
        node_preference: usize,
    }
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn NtQueryVirtualMemory(
            process: *mut std::ffi::c_void,
            at: *const std::ffi::c_void,
            class: u32,
            out: *mut std::ffi::c_void,
            len: usize,
            returned: *mut usize,
        ) -> i32;
    }
    // (Class 3 answers with the kind of memory in that word, not the flags.)
    const MEMORY_REGION_INFORMATION_EX: u32 = 7;
    const PLACEHOLDER_RESERVATION: u32 = 1 << 8;
    // `STATUS_INVALID_INFO_CLASS`: a host that does not know the class
    // (Wine and Proton). There the runtime's own placeholders tell
    // ([`title_placeholder_reserved`]); else no hole was ever known and each
    // asking put a question to the host for each of them (16,000 a frame
    // under the guards' lock on Proton, 50 ms a frame of all threads' time
    // waiting for it).
    const STATUS_INVALID_INFO_CLASS: i32 = 0xC000_0003_u32 as i32;
    static UNKNOWN_CLASS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if reserved_placeholder(block) {
        return true;
    }
    if UNKNOWN_CLASS.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    let mut region = Region::default();
    // SAFETY: the answer's room and its size.
    let status = unsafe {
        NtQueryVirtualMemory(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            (block * BLOCK) as *const _,
            MEMORY_REGION_INFORMATION_EX,
            (&raw mut region).cast(),
            size_of::<Region>(),
            std::ptr::null_mut(),
        )
    };
    if status == STATUS_INVALID_INFO_CLASS {
        if !UNKNOWN_CLASS.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                "the host does not tell placeholders (MemoryRegionInformationEx): the runtime's own reservations are taken instead"
            );
        }
        return reserved_placeholder(block);
    }
    status >= 0 && region.region_type & PLACEHOLDER_RESERVATION != 0
}

/// The runtime reserved `[at, at + len)` for the title as a placeholder,
/// into which pages come only by mapping a view (or an allocation) in its
/// place. Splitting it later keeps every part a placeholder.
pub fn title_placeholder_reserved(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    PLACEHOLDERS.lock().unwrap_or_else(|e| e.into_inner()).insert(at, at.saturating_add(len));
}

/// Whether `block` lies in a placeholder the runtime reserved.
pub(crate) fn reserved_placeholder(block: usize) -> bool {
    let at = block * BLOCK;
    let held = PLACEHOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    held.range(..=at).next_back().is_some_and(|(_, &end)| at + BLOCK <= end)
}

/// Whether `[first, last)` overlaps any placeholder the runtime reserved.
pub(crate) fn reserved_placeholder_any(first: usize, last: usize) -> bool {
    if first >= last {
        return false;
    }
    let start = first * BLOCK;
    let end = last * BLOCK;
    let held = PLACEHOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    if held.range(..=start).next_back().is_some_and(|(_, &r_end)| r_end > start) {
        return true;
    }
    held.range(start..end).next().is_some()
}

/// Whether `[first, last)` (in 64 KiB pages) is known not to be Windows
/// write-watched memory (already guarded, mapped view memory, or reserved
/// placeholder), so `GetWriteWatch` would always refuse it.
pub(crate) fn not_write_watched(first: usize, last: usize) -> bool {
    if !light() || first >= last {
        return false;
    }
    let start = first * PAGE;
    let len = (last - first) * PAGE;
    PROTECTED.any(first, last)
        || crate::inplace::cover(start, len) != crate::inplace::Cover::None
        || reserved_placeholder_any(first, last)
}

/// The reservations of [`PLACEHOLDERS`] that `[at, at + len)` frees (with no
/// length: the one beginning at `at`) are none any more.
pub(crate) fn placeholders_freed(at: usize, len: usize) {
    let mut held = PLACEHOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    if held.is_empty() {
        return;
    }
    if len == 0 {
        held.remove(&at);
        return;
    }
    let end = at.saturating_add(len);
    let gone: Vec<usize> = held.range(..end).filter(|&(_, &e)| e > at).map(|(&s, _)| s).collect();
    for start in gone {
        held.remove(&start);
    }
}

/// The runtime gave the title memory at `[at, at + len)`, allocated or
/// committed: what was known of holes there is asked again.
pub fn title_memory_allocated(at: usize, len: usize) {
    refusals_given(at, len);
    if len == 0 || !known_holes() {
        return;
    }
    let mut g = guards();
    let blocks: Vec<usize> = g.held.range(at / BLOCK..at.saturating_add(len).div_ceil(BLOCK)).collect();
    for block in blocks {
        g.held.remove(block);
        PUBLISHED.clear(block);
    }
}

/// Once a frame: a hundredth of the known holes are looked at, in case one
/// was filled with nobody telling ([`title_memory_allocated`],
/// [`title_memory_remapped`]), which no title we know does.
pub(crate) fn look_at_holes() {
    const PARTS: usize = 100;
    if !known_holes() {
        return;
    }
    static FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let blocks: Vec<usize> = {
        let g = guards();
        let from = FROM.load(std::sync::atomic::Ordering::Relaxed);
        let part: Vec<usize> = g.held.range(from..).take(g.held.len() / PARTS + 1).collect();
        FROM.store(part.last().map_or(0, |b| b + 1), std::sync::atomic::Ordering::Relaxed);
        part
    };
    let mut until = 0;
    for block in blocks {
        if block >= until {
            until = uncommitted_end(block);
        }
        if block >= until {
            // (Or unmapped memory was mapped since the part was taken: told
            // already, and forgotten.)
            let mut g = guards();
            if g.held.remove(block) {
                PUBLISHED.clear(block);
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| {
                    tracing::warn!(
                        address = format_args!("{:#x}", block * BLOCK),
                        "a placeholder of the title's was filled with nobody telling (VICTORY_KNOWN_HOLES=0 asks every time)"
                    );
                });
            }
        }
    }
}

/// Whether a block of `[start, end)` is view memory read-only by our hand:
/// the kernel keeps no written pages of it and would refuse an asking.
pub(crate) fn guarded(start: usize, end: usize) -> bool {
    PROTECTED.any(start / BLOCK, end.div_ceil(BLOCK))
}

/// Whether nothing of `[start, end)` can have been written since an asking
/// noted it in the journal ([`PUBLISHED`]).
pub(crate) fn published(start: usize, end: usize) -> bool {
    // (Blocks written through our view by the heap hooks are told first.)
    crate::heap_hooks::tell_watch();
    published_after_tell(start, end)
}

#[inline]
pub(crate) fn published_after_tell(start: usize, end: usize) -> bool {
    let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
    // (In this order: who puts something in beside a guard sets the one bit,
    // then clears the other, which an asking that is publishing the block may
    // just be setting.)
    light() && PUBLISHED.all(first, last) && !BESIDE.any(first, last)
}

#[cfg(feature = "diagnostics")]
pub(crate) fn tally(what: usize, n: u64) {
    ASKS[what].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

/// [`ASKS`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn asks() -> [u64; 13] {
    std::array::from_fn(|i| ASKS[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

/// The guards' lock, the wait for it counted.
pub(crate) fn guards_timed() -> std::sync::MutexGuard<'static, Guards> {
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    let g = guards();
    #[cfg(feature = "diagnostics")]
    tally(7, started.elapsed().as_nanos() as u64);
    g
}

/// Of the 64 blocks from `at` on, those in `[from, to)`, a bit each.
pub(crate) fn in_word(at: usize, from: usize, to: usize) -> u64 {
    let low = from.saturating_sub(at).min(64);
    let high = to.saturating_sub(at).min(64);
    if low >= high { 0 } else { (u64::MAX >> (64 - (high - low))) << low }
}

/// Whether a write fault opens the view that was written and leaves the
/// page's other views read-only, not clean any more
/// (`VICTORY_OPEN_ONE_VIEW=0`: opens them all, as before).
///
/// The others were opened (a change of protection each, under the guards'
/// lock, with other faults waiting) and made read-only again when the page
/// was next taken, though the title writes through one of them: 586 faults a
/// frame opened 880 blocks (run faults-1). A write through one left as it was
/// faults, and opens it.
pub(crate) fn open_one_view() -> bool {
    crate::toggled!("VICTORY_OPEN_ONE_VIEW")
}

/// How long a block the title has just opened by a write is left open by
/// those that take it (`VICTORY_GUARD_REST=<microseconds>`, 3,000 unless
/// given; `0`: not at all, as before).
///
/// 220 of a frame's 586 faults came within 3 ms after a refresh had taken the
/// block and made it read-only, while the title was still writing it, and
/// what a refresh takes is asked about again by the next within a millisecond
/// (run faults-1): made read-only, written, opened, up to a dozen times a
/// frame. A block that rests counts as written at each asking, so nothing is
/// missed; it is read-only at the first asking after its rest, which the
/// title's later writes are seen by.
pub(crate) fn rest() -> std::time::Duration {
    #[cfg(test)]
    {
        REST_IN_TEST.get()
    }
    #[cfg(not(test))]
    {
        static US: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        if !crate::toggled!("VICTORY_GUARD_REST") {
            return std::time::Duration::ZERO;
        }
        let us = *US.get_or_init(|| {
            std::env::var("VICTORY_GUARD_REST").ok().and_then(|v| v.trim().parse().ok()).filter(|us| *us > 1).unwrap_or(3000)
        });
        std::time::Duration::from_micros(us)
    }
}

/// How long a block the title writes again and again is left open
/// (`VICTORY_GUARD_HOT=<milliseconds>`; off unless given, 50 when only
/// `VICTORY_AB` names it, which turns it on and off): a block that a write
/// fault opens within that time after its last rest ended rests that long.
///
/// Nearly every block a frame makes read-only is written again and faults:
/// 321 to 1,017 blocks made read-only and 323 to 331 guard faults a frame
/// in play (logs coolfox-20261126-155824 and -172435), each fault a change
/// of protection on a title thread and each guarding one on ours, with the
/// guards' lock held. A block that rests counts as written at every asking,
/// as for [`rest`], so nothing is missed: it is copied at each refresh that
/// takes it while it rests, with no fault and no change of protection.
pub(crate) fn hot() -> Option<std::time::Duration> {
    #[cfg(test)]
    {
        let keep = HOT_IN_TEST.get();
        (!keep.is_zero()).then_some(keep)
    }
    #[cfg(not(test))]
    {
        static HOT: std::sync::OnceLock<(std::time::Duration, Option<u32>)> = std::sync::OnceLock::new();
        let &(keep, _bit) = HOT.get_or_init(|| {
            let ms = std::env::var("VICTORY_GUARD_HOT").ok().and_then(|v| v.trim().parse::<f64>().ok()).filter(|ms| *ms > 0.0);
            #[cfg(any(feature = "diagnostics", feature = "ab"))]
            let bit = crate::ab::bit("VICTORY_GUARD_HOT");
            #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
            let bit = None;
            let ms = ms.or(bit.map(|_| 50.0)).unwrap_or(0.0);
            (std::time::Duration::from_secs_f64(ms.min(1e6) / 1000.0), bit)
        });
        #[cfg(any(feature = "diagnostics", feature = "ab"))]
        if _bit.is_some_and(|bit| !crate::ab::on(bit)) {
            return None;
        }
        (!keep.is_zero()).then_some(keep)
    }
}


impl Bits {
pub(super) const fn new() -> Bits {
    Bits([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Bits::PIECES])
}

pub(super) fn piece(&self, word: usize) -> Option<&BitsPiece> {
    let piece = self.0.get(word / Bits::WORDS)?.load(std::sync::atomic::Ordering::Acquire);
    // SAFETY: null, or a piece made by `set`, which is never freed.
    unsafe { piece.as_ref() }
}

pub(super) fn set(&self, block: usize) {
    self.swap_on(block);
}

/// Sets it; whether it was set already (so too of a block outside the
/// address space, which has no bit).
pub(super) fn swap_on(&self, block: usize) -> bool {
    use std::sync::atomic::Ordering::{AcqRel, Acquire, SeqCst};
    let word = block / 64;
    let Some(place) = self.0.get(word / Bits::WORDS) else {
        return true;
    };
    if place.load(Acquire).is_null() {
        let piece: Box<BitsPiece> = Box::new([const { std::sync::atomic::AtomicU64::new(0) }; Bits::WORDS]);
        let piece = Box::into_raw(piece);
        if place.compare_exchange(std::ptr::null_mut(), piece, AcqRel, Acquire).is_err() {
            // SAFETY: made just now, and another thread's is there.
            drop(unsafe { Box::from_raw(piece) });
        }
    }
    let bit = 1 << (block % 64);
    self.piece(word).is_none_or(|piece| piece[word % Bits::WORDS].fetch_or(bit, SeqCst) & bit != 0)
}

/// Sixty-four of them.
pub(super) fn word(&self, word: usize) -> u64 {
    self.piece(word).map_or(0, |piece| piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::SeqCst))
}

/// Whether it was set, and is no more.
pub(super) fn take(&self, block: usize) -> bool {
    self.any(block, block + 1) && {
        let (word, bit) = (block / 64, 1 << (block % 64));
        self.piece(word)
            .is_some_and(|piece| piece[word % Bits::WORDS].fetch_and(!bit, std::sync::atomic::Ordering::SeqCst) & bit != 0)
    }
}

pub(super) fn clear(&self, block: usize) {
    let word = block / 64;
    if let Some(piece) = self.piece(word) {
        // Ahead of the protection's change, and seen by whoever the
        // writer tells of its write.
        piece[word % Bits::WORDS].fetch_and(!(1 << (block % 64)), std::sync::atomic::Ordering::SeqCst);
    }
}

/// Clears those of `[first, last)`.
pub(super) fn clear_all(&self, first: usize, last: usize) {
    // (No bit past the address space's end.)
    let last = last.min(Bits::PIECES * Bits::WORDS * 64);
    let mut block = first;
    while block < last {
        let word = block / 64;
        let until = ((word + 1) * 64).min(last);
        let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
        match self.piece(word) {
            Some(piece) => {
                piece[word % Bits::WORDS].fetch_and(!mask, std::sync::atomic::Ordering::SeqCst);
                block = until;
            }
            // None of the piece's.
            None => block = (word / Bits::WORDS + 1) * Bits::WORDS * 64,
        }
    }
}

/// Whether a bit of `[first, last)` is set.
pub(super) fn any(&self, first: usize, last: usize) -> bool {
    let mut block = first;
    while block < last {
        let word = block / 64;
        let until = ((word + 1) * 64).min(last);
        let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
        match self.piece(word) {
            Some(piece) => {
                if piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::SeqCst) & mask != 0 {
                    return true;
                }
                block = until;
            }
            // None of the piece's.
            None => block = (word / Bits::WORDS + 1) * Bits::WORDS * 64,
        }
    }
    false
}

/// Whether the bits of all of `[first, last)` are set (not so of none).
pub(super) fn all(&self, first: usize, last: usize) -> bool {
    let mut block = first;
    while block < last {
        let word = block / 64;
        let until = ((word + 1) * 64).min(last);
        let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
        let Some(piece) = self.piece(word) else {
            return false;
        };
        if piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::Acquire) & mask != mask {
            return false;
        }
        block = until;
    }
    first < last
}
}


impl Blocks {
pub(super) const fn new() -> Blocks {
    Blocks(BTreeMap::new())
}

pub(super) fn word(&self, word: usize) -> u64 {
    self.0.get(&(word / Blocks::WORDS)).map_or(0, |piece| piece[word % Blocks::WORDS])
}

pub(super) fn contains(&self, block: usize) -> bool {
    self.word(block / 64) >> (block % 64) & 1 != 0
}

/// Whether it was not there.
pub(super) fn insert(&mut self, block: usize) -> bool {
    let piece = self.0.entry(block / Blocks::IN_PIECE).or_insert_with(|| Box::new([0; Blocks::WORDS]));
    let word = &mut piece[block % Blocks::IN_PIECE / 64];
    let was = *word;
    *word |= 1 << (block % 64);
    was != *word
}

/// Whether it was there.
pub(super) fn remove(&mut self, block: usize) -> bool {
    let Some(piece) = self.0.get_mut(&(block / Blocks::IN_PIECE)) else {
        return false;
    };
    let word = &mut piece[block % Blocks::IN_PIECE / 64];
    let was = *word;
    *word &= !(1 << (block % 64));
    was != *word
}

pub(super) fn insert_all(&mut self, blocks: std::ops::Range<usize>) {
    for block in blocks {
        self.insert(block);
    }
}

/// Those of `range`, in order.
pub(super) fn range(&self, range: impl RangeBounds<usize>) -> impl Iterator<Item = usize> + '_ {
    let first = match range.start_bound() {
        Bound::Included(&first) => first,
        Bound::Excluded(&before) => before.saturating_add(1),
        Bound::Unbounded => 0,
    };
    // (Exclusive. No block's number is near the top.)
    let last = match range.end_bound() {
        Bound::Included(&last) => last.saturating_add(1),
        Bound::Excluded(&last) => last,
        Bound::Unbounded => usize::MAX,
    }
    .max(first);
    self.0.range(first / Blocks::IN_PIECE..=last / Blocks::IN_PIECE).flat_map(move |(&piece, words)| {
        let base = piece * Blocks::IN_PIECE;
        let from = first.max(base) - base;
        let to = last.min(base + Blocks::IN_PIECE).saturating_sub(base);
        let words = if from < to { &words[from / 64..to.div_ceil(64)] } else { &[][..] };
        words.iter().enumerate().flat_map(move |(k, &bits)| {
            let at = (from / 64 + k) * 64;
            BitsOf(bits & in_word(at, from, to)).map(move |bit| base + at + bit)
        })
    })
}

pub(super) fn len(&self) -> usize {
    self.0.values().flat_map(|piece| piece.iter()).map(|word| word.count_ones() as usize).sum()
}

/// Whether every block of `[first, last)` is there (`range(first..last).count() == last - first`,
/// a word at a time instead of a block at a time). [`guard`] asks it of every range it is given,
/// under the guards' lock, and a frame's ranges are some 150,000 blocks.
#[allow(dead_code)] // the merged guard path no longer asks it (main's guard kept)
pub(super) fn all(&self, first: usize, last: usize) -> bool {
    let mut block = first;
    while block < last {
        let Some(piece) = self.0.get(&(block / Blocks::IN_PIECE)) else {
            return false;
        };
        let base = block / Blocks::IN_PIECE * Blocks::IN_PIECE;
        let piece_end = (base + Blocks::IN_PIECE).min(last);
        while block < piece_end {
            let at = block / 64 * 64;
            let mask = in_word(at, block, piece_end);
            if piece[(at - base) / 64] & mask != mask {
                return false;
            }
            block = (at + 64).min(piece_end);
        }
    }
    true
}
}
