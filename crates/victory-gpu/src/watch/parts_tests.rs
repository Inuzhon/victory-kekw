use super::*;

#[test]
fn part_runs_cover_exactly_the_written_parts() {
    for mask in 0..=u16::MAX {
        let mut reconstructed = 0u16;
        let mut previous_end = None;
        for (first, end) in part_runs(mask) {
            assert!(first < end && end <= PARTS);
            assert!(previous_end.is_none_or(|previous| previous < first));
            for part in first..end {
                reconstructed |= 1 << part;
            }
            previous_end = Some(end);
        }
        assert_eq!(reconstructed, mask);
    }
}

#[test]
fn gpu_landings_do_not_hide_cpu_writes_from_a_pending_alias() {
    let mut j = Journal {
        written: BTreeMap::new(),
        gpu_landings: BTreeMap::new(),
        parts: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
        ahead: Vec::new(), ahead_asked: 0, kept: false, sync_epochs: false,
    };
    // The CPU's initial data was taken at 4. Two foreign GPU results
    // arrive afterwards; neither is a CPU store to merge under flight.
    j.note(9, WHOLE, 3);
    j.note_landing(9, 1, 5, 7);
    assert!(j.foreign_gpu_since(9, 4));
    assert!(!j.foreign_gpu_since(9, 0));
    assert!(!j.foreign_gpu_since(9, 5));
    j.note_landing(9, 2, 7, 11);
    assert!(j.foreign_gpu_since(9, 4));
    // A real partial CPU write makes the alias unsafe to classify as
    // GPU-only, even if another GPU result is observed after it.
    j.note(9, 4, 8);
    assert!(!j.foreign_gpu_since(9, 4));
    j.note_landing(9, 1, 9, 7);
    assert!(!j.foreign_gpu_since(9, 4));
    assert!(j.foreign_gpu_since(9, 8));
    // The own landing does not advance the foreign epoch; a copy
    // which took the earlier foreign write need not wait for an alias.
    j.note_landing(9, 1, 10, 9);
    assert!(j.foreign_gpu_since(9, 8));
    assert!(!j.foreign_gpu_since(9, 9));
    assert!(j.gpu_only_since(9, 8));
    assert!(!j.gpu_only_since(9, 4), "GPU notes never erase the CPU write at 8");
}

#[test]
fn a_partial_own_landing_does_not_hide_an_older_alias_landing() {
    let mut j = Journal {
        written: BTreeMap::new(),
        gpu_landings: BTreeMap::new(),
        parts: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
        ahead: Vec::new(), ahead_asked: 0, kept: false, sync_epochs: false,
    };
    j.note(9, WHOLE, 3);
    j.note_landing(9, 0b0010, 5, 7);
    j.note_landing(9, 0b0100, 6, 9);

    // A copy taken at 4 is still missing the foreign write to a
    // different part. A copy taken at 5 already includes it.
    assert_eq!(j.parts_since(9, 4), 0b0110);
    assert!(j.foreign_gpu_since(9, 4));
    assert!(!j.foreign_gpu_since(9, 5));
}

#[test]
fn the_parts_of_a_page_written_since_it_was_taken() {
    let mut j = Journal {
        written: BTreeMap::new(),
        gpu_landings: BTreeMap::new(),
        parts: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
        ahead: Vec::new(),
        ahead_asked: 0,
        kept: false,
        sync_epochs: false,
    };
    assert_eq!(j.parts_since(7, 0), WHOLE);
    assert_eq!(j.note(7, WHOLE, 3), 0);
    // Parts 0 and 5 at 4, part 5 again at 6: at 2 the whole page is due.
    assert_eq!(j.note(7, 0b10_0001, 4), 3);
    assert_eq!(j.note(7, 0b10_0000, 6), 4);
    assert_eq!(j.parts_since(7, 2), WHOLE);
    assert_eq!(j.parts_since(7, 3), 0b10_0001);
    assert_eq!(j.parts_since(7, 4), 0b10_0000);
    assert_eq!(j.parts_since(7, 5), 0b10_0000);
    assert_eq!(j.parts_since(7, 6), 0);
    // Written whole: all of it, whoever took it before.
    assert_eq!(j.note(7, WHOLE, 8), 6);
    assert_eq!(j.parts_since(7, 7), WHOLE);
    // A page never written before: what was not named was never written.
    assert_eq!(j.note(9, 0b100, 9), 0);
    assert_eq!(j.parts_since(9, 5), 0b100);
}

#[test]
fn page_epochs_checks_single_and_multi_page_ranges() {
    use std::sync::atomic::AtomicU64;
    let table = PageEpochs::new();
    let taken = [AtomicU64::new(5), AtomicU64::new(5), AtomicU64::new(5), AtomicU64::new(5)];
    // Untouched region: all within when taken != 0.
    assert!(table.all_within(100, 101, &taken[..1], 0));
    assert!(table.all_within(100, 104, &taken, 0));
    // Untaken page (0) with ranged == 0 returns false; with ranged >= write returns true.
    let untaken = [AtomicU64::new(0)];
    assert!(!table.all_within(100, 101, &untaken, 0));
    assert!(table.all_within(100, 101, &untaken, 5));
    // Writing page 102 at epoch 6 invalidates [100, 104) and [102, 103), not [100, 102).
    table.set(102, 6);
    assert!(table.all_within(100, 102, &taken[..2], 0));
    assert!(!table.all_within(102, 103, &taken[2..3], 0));
    assert!(!table.all_within(100, 104, &taken, 0));
    assert!(table.all_within(100, 104, &taken, 6));
    // Cross-L1 / L0 boundary page (beyond 64 MiB and 4 GiB) works cleanly.
    let high = (1usize << 16) + 1025;
    table.set(high, 12);
    let one = [AtomicU64::new(11)];
    assert!(!table.all_within(high, high + 1, &one, 0));
    assert!(table.all_within(high, high + 1, &one, 12));
}
