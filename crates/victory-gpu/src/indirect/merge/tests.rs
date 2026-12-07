use super::*;

const DRAW: u32 = 0;
const DISPATCH: u32 = 2;

/// A batched dispatch record in slot `slot` of buffer 0x100, after
/// `calls` title calls, at epoch 7.
fn call(calls: u64, slot: u64) -> Call {
    Call {
        calls,
        rebinds: [2, 5],
        kind: DISPATCH,
        pipeline: 0x5000,
        single: true,
        alone: false,
        clamped: false,
        epoch: 7,
        buffer: 0x100,
        at: 64 + slot * 32,
        step: 32,
    }
}

#[test]
fn the_next_record_with_nothing_between_joins() {
    let first = call(3, 0);
    let mut run = Run::of(&first, 7);
    assert!(run.settled);
    let second = call(3, 1);
    assert_eq!(verdict(Some(&run), &second), Verdict::Joins);
    run.join(&second, second.epoch);
    assert_eq!((run.records, run.next()), (2, 64 + 2 * 32));
    // The third follows the second.
    assert_eq!(verdict(Some(&run), &call(3, 2)), Verdict::Joins);
    // Not the second again, nor one past the next.
    assert_eq!(verdict(Some(&run), &call(3, 1)), Verdict::Apart);
    assert_eq!(verdict(Some(&run), &call(3, 3)), Verdict::Apart);
}

#[test]
fn the_first_of_a_list_joins_nothing() {
    assert_eq!(verdict(None, &call(0, 0)), Verdict::First);
}

#[test]
fn a_title_call_between_keeps_them_apart() {
    let run = Run::of(&call(3, 0), 7);
    assert_eq!(verdict(Some(&run), &call(4, 1)), Verdict::Between);
}

#[test]
fn counts_and_more_records_keep_them_apart() {
    let run = Run::of(&call(3, 0), 7);
    let counted = Call { single: false, ..call(3, 1) };
    assert_eq!(verdict(Some(&run), &counted), Verdict::Counted);
    // Nor does a single record join a run of a counted one.
    let run = Run::of(&Call { single: false, ..call(3, 0) }, 7);
    assert_eq!(verdict(Some(&run), &call(3, 1)), Verdict::Counted);
}

#[test]
fn executions_kept_alone_join_nothing() {
    let run = Run::of(&call(3, 0), 7);
    assert_eq!(verdict(Some(&run), &Call { alone: true, ..call(3, 1) }), Verdict::Alone);
    let run = Run::of(&Call { alone: true, ..call(3, 0) }, 7);
    assert_eq!(verdict(Some(&run), &call(3, 1)), Verdict::Alone);
}

#[test]
fn another_kind_or_pipeline_keeps_them_apart() {
    let run = Run::of(&call(3, 0), 7);
    assert_eq!(verdict(Some(&run), &Call { kind: DRAW, ..call(3, 1) }), Verdict::Differs);
    assert_eq!(verdict(Some(&run), &Call { pipeline: 0x6000, ..call(3, 1) }), Verdict::Differs);
}

#[test]
fn a_binding_the_title_changed_keeps_them_apart() {
    let run = Run::of(&call(3, 0), 7);
    // Another table or view between: not joined.
    assert_eq!(verdict(Some(&run), &Call { rebinds: [2, 6], ..call(3, 1) }), Verdict::Rebound);
    // Root constants only: what a signature with root constants could join.
    assert_eq!(verdict(Some(&run), &Call { rebinds: [3, 5], ..call(3, 1) }), Verdict::Constants);
    assert_eq!(verdict(Some(&run), &Call { rebinds: [3, 6], ..call(3, 1) }), Verdict::Rebound);
    // A joined execution carries the counts on.
    let mut run = Run::of(&call(3, 0), 7);
    run.join(&call(3, 1), 7);
    assert_eq!(verdict(Some(&run), &call(3, 2)), Verdict::Joins);
}

#[test]
fn a_record_clamped_by_a_pass_of_its_own_does_not_join() {
    let run = Run::of(&call(3, 0), 7);
    assert_eq!(verdict(Some(&run), &Call { clamped: true, ..call(3, 1) }), Verdict::Clamped);
}

#[test]
fn a_binding_that_changed_the_list_keeps_the_next_apart() {
    // Its binding moved the epoch from 7 to 8 (a texture changed state).
    let mut run = Run::of(&call(3, 0), 8);
    assert!(!run.settled);
    assert_eq!(verdict(Some(&run), &Call { epoch: 8, ..call(3, 1) }), Verdict::Unsettled);
    // Settled, but something moved the epoch since.
    run = Run::of(&call(3, 0), 7);
    assert_eq!(verdict(Some(&run), &Call { epoch: 9, ..call(3, 1) }), Verdict::Unsettled);
    // A second execution whose binding settles starts a run the third
    // can join.
    let second = Call { epoch: 8, ..call(3, 1) };
    let mut run = Run::of(&second, 8);
    assert_eq!(verdict(Some(&run), &Call { epoch: 8, ..call(3, 2) }), Verdict::Joins);
    // A joined execution whose binding moved the epoch unsettles the run.
    run.join(&Call { epoch: 8, ..call(3, 2) }, 9);
    assert_eq!(verdict(Some(&run), &Call { epoch: 9, ..call(3, 3) }), Verdict::Unsettled);
}

#[test]
fn records_must_follow_in_the_same_buffer_at_the_same_step() {
    let run = Run::of(&call(3, 0), 7);
    assert_eq!(verdict(Some(&run), &Call { buffer: 0x200, ..call(3, 1) }), Verdict::Apart);
    // A window walked at 48 bytes is not a run of 32-byte slots.
    assert_eq!(verdict(Some(&run), &Call { step: 48, at: 64 + 48, ..call(3, 1) }), Verdict::Apart);
    // The same record again (a batch gives a repeated record its slot).
    assert_eq!(verdict(Some(&run), &call(3, 0)), Verdict::Apart);
}

#[test]
fn the_title_calls_come_first_among_the_reasons() {
    let run = Run::of(&call(3, 0), 8);
    let other = Call { kind: DRAW, clamped: true, single: false, epoch: 9, buffer: 0x200, ..call(4, 5) };
    assert_eq!(verdict(Some(&run), &other), Verdict::Between);
}
