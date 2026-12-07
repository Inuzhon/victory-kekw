use super::*;
use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};

fn snapshot() -> Vec<u64> {
    COUNTS.iter().map(|c| c.load(Ordering::Relaxed)).collect()
}

#[test]
fn a_landed_page_is_counted_when_read_and_when_landed_in_again() {
    // SAFETY: fresh memory of our own, never let go.
    let block = unsafe { VirtualAlloc(std::ptr::null(), 5 * PAGE, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) } as usize;
    assert_ne!(block, 0);
    // SAFETY: as above.
    unsafe { std::ptr::write_bytes(block as *mut u8, 7, 5 * PAGE) };
    let at = block + PAGE;
    let before = snapshot();
    watch(&[(block, 8), (at, 16), (at + PAGE + 8, 8), (at + 2 * PAGE, PAGE)]);
    assert_eq!(query(block).unwrap().0, PAGE_READWRITE);
    assert_eq!(query(at).unwrap().0, PAGE_NOACCESS);
    assert_eq!(query(at + 3 * PAGE).unwrap().0, PAGE_READWRITE);
    // SAFETY: a page of ours, opened by the handler on the way.
    assert_eq!(unsafe { std::ptr::read_volatile((at + 5) as *const u8) }, 7);
    assert_eq!(query(at).unwrap().0, PAGE_READWRITE);
    // SAFETY: as above.
    unsafe { std::ptr::write_volatile((at + PAGE) as *mut u8, 9) };
    again(at, 3 * PAGE);
    assert_eq!(query(at + 2 * PAGE).unwrap().0, PAGE_READWRITE);
    let after = snapshot();
    let d = |i: usize| after[i] - before[i];
    assert_eq!(d(n::WATCHED), 3);
    assert_eq!(d(n::OURS_READ), 1);
    assert_eq!(d(n::OURS_WRITTEN), 1);
    assert_eq!(d(n::AGAIN), 1);
    assert_eq!(d(n::LOST), 0);
    assert!(kept().range(block / PAGE..block / PAGE + 5).next().is_none());
}
