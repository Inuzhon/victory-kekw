use super::*;
#[test]
fn delayed_recording_wake_and_submit_overlap_partition_two_windows() {
    let mut c = Clock::new();
    for (t, event) in [
        (10, Change::Park(Lane::NoEntries)),
        (20, Change::Empty(true)),
        (30, Change::Notify),
        (32, Change::Resume),
        (35, Change::Park(Lane::Recording)),
        (40, Change::Work(true)),
        (42, Change::Notify),
    ] {
        c.change(t, event);
    }
    c.advance(45);
    assert_eq!(std::mem::take(&mut c.bins), [3, 10, 5, 0, 0, 0, 2, 5]);
    for (t, event) in [
        (48, Change::Work(false)),
        (50, Change::Resume),
        (60, Change::Empty(false)),
        (100, Change::Notify),
    ] {
        c.change(t, event);
    }
    assert_eq!(c.bins, [10, 0, 0, 0, 0, 0, 2, 3]);
}
#[test]
fn distinct_blockers_are_ambiguous() {
    assert_eq!(
        Lane::heads([Lane::Fence, Lane::Fence].into_iter()),
        Lane::Fence
    );
    assert_eq!(
        Lane::heads([Lane::Recording, Lane::Value].into_iter()),
        Lane::Mixed
    );
    assert_eq!(Lane::heads([].into_iter()), Lane::Unknown);
}
