use super::*;

#[test]
fn full_queue_reports_loss_without_merging_work_into_next_frame() {
    let rec = Recorder::new(1);
    let mut cursor = FrameCursor::default();
    let now = Instant::now();
    let work = |draws| Work {
        draws,
        ..Default::default()
    };
    cursor.present(&rec, now, None, 1, work(10), Present::default());
    cursor.present(
        &rec,
        now,
        Some(Duration::from_millis(17)),
        2,
        work(19),
        Present::default(),
    );
    rec.preparation("pixel", "abc", now, Duration::from_millis(3), true);
    assert_eq!(rec.lost_frames.load(Relaxed), 1);
    assert_eq!(rec.lost_preparations.load(Relaxed), 1);
    assert!(matches!(rec.events.pop(), Some(Event::Frame(_))));
    cursor.present(
        &rec,
        now,
        Some(Duration::from_millis(20)),
        3,
        work(22),
        Present::default(),
    );
    let Some(Event::Frame(last)) = rec.events.pop() else {
        panic!("missing frame")
    };
    assert_eq!(last.frame, 3);
    assert_eq!(last.work.unwrap().draws, 3);
}
