#[test]
fn the_used_words_cover_the_heap_in_whole_parts() {
    use super::{PARTS, SAMPLED_MARKS, used_words_for};
    for null in [0, 999_999, (1 << 21) - 1, (1 << 22) - 1, 31] {
        let w = used_words_for(null);
        assert!(w.is_multiple_of(4 * PARTS) && w <= SAMPLED_MARKS as usize, "{null}");
        assert!(null == 0 || w * 32 > null as usize, "{null}");
    }
    assert_eq!(used_words_for(0), SAMPLED_MARKS as usize);
}

#[test]
fn only_consumed_samples_can_classify_slots() {
    let history = super::ReadbackHistory::new(64);
    let latest = |slot| history.marked_since(slot, |frame| frame.saturating_sub(10));
    assert_eq!(latest(0), None);
    assert_eq!(history.marked_since(0, |_| 0), None);
    // The writer has seen the first word of the first completed GPU copy.
    // Until the whole CPU scan is published, every slot remains unknown.
    assert_eq!(history.consume(30, &[1, 2], |_| {
        assert_eq!(latest(0), None);
        assert_eq!(latest(33), None);
    }), 2);
    assert_eq!(latest(0), Some(true));
    assert_eq!(latest(33), Some(true));
    assert_eq!(latest(4), Some(false));
    assert_eq!(latest(64), None);
    // An asynchronous copy for frame 60 is still outstanding. The last
    // completed window is still frame 30. Absolute queries beyond it wait.
    assert_eq!(history.marked_since(4, |_| 40), None);
    assert_eq!(latest(0), Some(true));
    history.consume(60, &[1 << 4, 0], |_| {
        assert_eq!(latest(0), Some(true));
        assert_eq!(latest(4), None);
    });
    assert_eq!(latest(0), Some(false));
    assert_eq!(latest(4), Some(true));
    assert_eq!(history.marked_since(33, |_| 20), Some(true));
}

#[test]
fn an_empty_completed_sample_is_distinct_from_no_sample() {
    let history = super::ReadbackHistory::new(32);
    assert_eq!(history.consume(30, &[0], |_| unreachable!()), 0);
    assert_eq!(history.marked_since(0, |_| 0), Some(false));
}

/// A scheduled readback can spend several presents behind the GPU fence.
/// Query the real admission/eviction entry points during that interval.
#[test]
fn a_scheduled_first_copy_cannot_classify_a_texture_slot() {
    const CHILD: &str = "VICTORY_TEST_PENDING_SAMPLED_COPY";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "sampled::tests::a_scheduled_first_copy_cannot_classify_a_texture_slot"])
            .env(CHILD, "1")
            .env("VICTORY_SAMPLED_MARKS", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
        return;
    }
    let Some(marks) = super::marks() else { return };
    marks.last_copy_frame.store(30, super::Relaxed);
    super::sent(1, 30);
    assert_eq!(super::sampled_lately(0, 120), None, "upload eligibility before the fence");
    assert_eq!(super::sampled_since(0, 0), None, "eviction eligibility before the fence");
}

#[test]
fn a_stamp_counts_from_the_cutoff_on() {
    use super::seen_since;
    assert!(!seen_since(0, 0));
    assert!(seen_since(10, 10));
    assert!(seen_since(11, 10));
    assert!(!seen_since(9, 10));
    // Across the wrap of the low 32 bits.
    assert!(seen_since(3, u64::from(u32::MAX) - 2));
    assert!(!seen_since(u32::MAX - 3, (1u64 << 32) + 2));
}

#[test]
fn sweep_cadence_accelerates_while_slots_are_held() {
    use super::{HELD_SWEEP_EVERY, SWEEP_EVERY, sweep_cadence};
    assert_eq!(sweep_cadence(false), SWEEP_EVERY);
    assert_eq!(sweep_cadence(true), HELD_SWEEP_EVERY);
    assert!(sweep_cadence(true) < sweep_cadence(false));
}
