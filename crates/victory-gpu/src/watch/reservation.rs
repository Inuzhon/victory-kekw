//! Batch a submission's write-watch requests within a Windows reservation.
//! Only requested spans can supply a cached answer. Writes in the gaps
//! still go into the journal because the kernel reset them too.

use super::{
    AHEAD_GAP, AHEAD_MAX, Asking, KEPT, PAGE, PROTECTED, journal_mut, kernel_written,
    next_asking, note_hot, published,
};

pub(super) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("VICTORY_WATCH_RESERVATION").is_none_or(|value| value != "0")
    })
}

/// End (in title pages) and whether these are private pages, which may be
/// write-watched. Query the whole reservation, including decommitted holes.
fn allocation(first: usize) -> Option<(usize, bool)> {
    use windows_sys::Win32::System::Memory::{
        MemoryRegionInfo, QueryVirtualMemoryInformation, WIN32_MEMORY_REGION_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut info = WIN32_MEMORY_REGION_INFORMATION::default();
    // SAFETY: the address is only queried and info has space for the entire answer.
    let ok = unsafe {
        QueryVirtualMemoryInformation(
            GetCurrentProcess(),
            (first * PAGE) as *const _,
            MemoryRegionInfo,
            (&raw mut info).cast(),
            size_of_val(&info),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return None;
    }
    let end = (info.AllocationBase as usize).checked_add(info.RegionSize)? / PAGE;
    if first >= end {
        return None;
    }
    // SAFETY: the call filled the anonymous union. Its first flag is Private.
    let flags = unsafe { info.Anonymous.Flags };
    Some((end, flags & 1 != 0))
}

fn nearby(first: usize, end: usize, (next, last): (usize, usize)) -> bool {
    end.max(last) - first <= AHEAD_MAX
        && next.saturating_sub(end) <= AHEAD_GAP.max((end - first).min(last - next))
}

#[derive(Default)]
struct Batch {
    coverage: Vec<(usize, usize)>,
    writes: Vec<(usize, u16)>,
}

impl Batch {
    fn collect(
        mut pieces: &[(usize, usize)],
        mut read: impl FnMut(usize, usize) -> Option<Vec<(usize, u16)>>,
    ) -> Self {
        let mut out = Self::default();
        let mut region = None;
        while let Some(&(first, end)) = pieces.first() {
            if !region.is_some_and(|(limit, _)| first < limit) {
                // A lone range only costs one kernel call either way. A known
                // view benefits from a query even without a second range.
                region = if pieces.get(1).is_some_and(|&next| nearby(first, end, next))
                    || PROTECTED.any(first, first + 1)
                {
                    allocation(first)
                } else {
                    None
                };
            }
            let mut last = end;
            let mut n = 1;
            if let Some((limit, _)) = region {
                while last <= limit
                    && n < pieces.len()
                    && pieces[n].1 <= limit
                    && nearby(first, last, pieces[n])
                {
                    last = last.max(pieces[n].1);
                    n += 1;
                }
            }
            if region.is_none_or(|(limit, private)| private && last <= limit)
                && let Some(writes) = read(first, last)
            {
                out.writes.extend(writes);
                // Merge touching requests within this reset only: a query
                // across two different allocations must not get a cached hit.
                let previous = out.coverage.len();
                for &(a, b) in &pieces[..n] {
                    let same_call = out.coverage.len() > previous;
                    if let Some((_, high)) = out.coverage.last_mut() {
                        if b <= *high {
                            continue;
                        }
                        if same_call && a <= *high {
                            *high = b;
                            continue;
                        }
                    }
                    out.coverage.push((a, b));
                }
            }
            pieces = &pieces[n..];
        }
        out
    }
}

pub(super) fn ask(ranges: &[(usize, usize)]) {
    let mut pieces: Vec<_> = ranges
        .iter()
        .filter(|&&(a, b)| a < b && !published(a, b))
        .map(|&(a, b)| (a / PAGE, b.div_ceil(PAGE)))
        .collect();
    pieces.sort_unstable();
    pieces.dedup();
    // Hold all ranges through publication, as ask_ahead does. A competing
    // reset cannot consume a write before the journal has received it.
    let _all = Asking::hold_all();
    let batch = Batch::collect(&pieces, kernel_written);
    note_hot(&batch.writes);
    let mut j = journal_mut();
    let now = next_asking();
    for (page, mask) in batch.writes {
        j.note(page, mask, now);
    }
    j.ahead_asked = now;
    j.ahead = batch.coverage;
    j.kept = !j.ahead.is_empty();
    KEPT.store(j.kept, std::sync::atomic::Ordering::Release);
}

#[cfg(test)]
mod tests {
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
}
