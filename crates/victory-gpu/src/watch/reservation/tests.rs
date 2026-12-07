use super::super::KERNEL_PAGE;
use super::*;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
    VirtualFree,
};

struct Watched(usize);

const MEM_WRITE_WATCH: u32 = 0x20_0000;

impl Watched {
    fn new(bytes: usize) -> Self {
        // SAFETY: let Windows choose the address of this fresh reservation.
        let at = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                bytes,
                MEM_RESERVE | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            )
        };
        assert!(!at.is_null());
        Self(at as usize)
    }

    fn commit(&self, offset: usize) -> usize {
        let at = self.0 + offset;
        // SAFETY: the caller supplies an aligned page in this reservation.
        assert_eq!(
            unsafe { VirtualAlloc(at as *const _, KERNEL_PAGE, MEM_COMMIT, PAGE_READWRITE) }
                as usize,
            at
        );
        at
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        // SAFETY: this is our reservation's base.
        unsafe { VirtualFree(self.0 as *mut _, 0, MEM_RELEASE) };
    }
}

#[test]
fn a_single_reset_keeps_gap_writes_and_their_4k_masks() {
    let span = AHEAD_GAP + 1;
    let memory = Watched::new(3 * span * PAGE);
    let first = memory.0 / PAGE;
    let pieces = [(first, first + span), (first + 2 * span, first + 3 * span)];
    let offsets = [
        KERNEL_PAGE,
        (span + 1) * PAGE + 9 * KERNEL_PAGE,
        span * 2 * PAGE,
    ];
    for offset in offsets {
        // SAFETY: a freshly committed kernel page.
        unsafe { (memory.commit(offset) as *mut u8).write_volatile(1) };
    }
    let mut queries = Vec::new();
    let batch = Batch::collect(&pieces, |a, b| {
        queries.push((a, b));
        kernel_written(a, b)
    });
    assert_eq!(queries, [(first, first + 3 * span)]);
    assert_eq!(
        batch.coverage, pieces,
        "an unrelated read in the gap must ask again"
    );
    assert_eq!(
        batch.writes,
        [
            (first, 2),
            (first + span + 1, 1 << 9),
            (first + 2 * span, 1)
        ]
    );
    assert!(Batch::collect(&pieces, kernel_written).writes.is_empty());
}

#[test]
fn crossing_a_boundary_does_not_hide_a_valid_nested_request() {
    let memory = Watched::new(2 * PAGE);
    let first = memory.0 / PAGE;
    let at = memory.commit(PAGE + KERNEL_PAGE);
    // SAFETY: our committed page.
    unsafe { (at as *mut u8).write_volatile(1) };
    let pieces = [(first, first + 3), (first + 1, first + 2)];
    let mut queries = Vec::new();
    let batch = Batch::collect(&pieces, |a, b| {
        queries.push((a, b));
        kernel_written(a, b)
    });
    assert_eq!(queries, [pieces[1]]);
    assert_eq!(batch.coverage, [pieces[1]]);
    assert_eq!(batch.writes, [(first + 1, 2)]);
}

#[test]
fn a_racing_store_is_reported_across_two_resets() {
    let memory = Watched::new(3 * PAGE);
    let first = memory.0 / PAGE;
    let addresses = [
        memory.commit(5 * KERNEL_PAGE),
        memory.commit(2 * PAGE + KERNEL_PAGE),
    ];
    let pieces = [(first, first + 1), (first + 2, first + 3)];
    // Clear any pages reported by the initial commit before the stores.
    assert_eq!(Batch::collect(&pieces, kernel_written).coverage, pieces);
    for byte in 1..=16 {
        let ready = std::sync::Barrier::new(3);
        let mut seen = std::thread::scope(|scope| {
            for at in addresses {
                let ready = &ready;
                scope.spawn(move || {
                    ready.wait();
                    // SAFETY: writers use separate committed pages that outlive the scope.
                    unsafe { (at as *mut u8).write_volatile(byte) };
                });
            }
            ready.wait();
            Batch::collect(&pieces, kernel_written).writes
        });
        seen.extend(Batch::collect(&pieces, kernel_written).writes);
        seen.sort_unstable();
        // Windows can report the same page in both resets. The union
        // must still contain every expected page and its exact mask.
        seen.dedup();
        assert_eq!(seen, [(first, 1 << 5), (first + 2, 2)]);
    }
}
