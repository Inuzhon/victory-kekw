use super::{SlotRead, Sums, reserve_slot};

#[test]
fn unused_timestamp_slot_is_reserved_without_reading_a_result() {
    let mut last = 0;
    assert_eq!(reserve_slot(&mut last, 0, 10), Some(SlotRead::Unused));
    assert_eq!(last, 10);
}

#[test]
fn pending_timestamp_slot_keeps_its_fence_until_completion() {
    let mut last = 10;
    for completed in [0, 8, 9] {
        assert_eq!(reserve_slot(&mut last, completed, 11), None);
        assert_eq!(last, 10);
    }
    // Exactly the old fence suffices; the new execution is pending again.
    assert_eq!(reserve_slot(&mut last, 10, 11), Some(SlotRead::Completed));
    assert_eq!(last, 11);
    assert_eq!(reserve_slot(&mut last, 10, 12), None);
    assert_eq!(last, 11);
    assert_eq!(reserve_slot(&mut last, 15, 16), Some(SlotRead::Completed));
    assert_eq!(last, 16);
}

#[test]
fn device_loss_never_authorizes_timestamp_slot_access() {
    for mut last in [0, 10, u64::MAX] {
        let before = last;
        assert_eq!(reserve_slot(&mut last, u64::MAX, 11), None);
        assert_eq!(last, before);
    }
}

#[test]
fn timestamp_slot_requires_a_real_reserved_target() {
    for mut last in [0, 10] {
        for target in [0, u64::MAX] {
            let before = last;
            assert_eq!(reserve_slot(&mut last, 10, target), None);
            assert_eq!(last, before);
        }
    }
}

#[test]
fn submissions_add_up_without_counting_anything_twice() {
    let mut s = Sums::default();
    s.add(100, 150);
    s.add(140, 200); // began before the last one ended
    s.add(260, 270);
    assert_eq!((s.count, s.busy, s.between, s.longest, s.last), (3, 110, 60, 50, 270));
    // Never written, or nonsense: nothing.
    s.add(0, 0);
    s.add(300, 290);
    assert_eq!(s.count, 3);
    // Whole inside the last one.
    s.add(265, 268);
    assert_eq!((s.count, s.busy, s.between), (4, 110, 60));
}
