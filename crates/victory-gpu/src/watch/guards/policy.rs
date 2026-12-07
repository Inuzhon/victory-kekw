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
