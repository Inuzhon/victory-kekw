use super::*;
#[test]
fn counts_shared_stages_and_skipped_requests() {
    let row = |first_frame, skipped, n| {
        Arc::new(Record {
            shaders: vec![("pixel", "abc".into())],
            first_frame,
            skipped,
            requests: AtomicU64::new(n),
        })
    };
    let (total, text) = report(&[row(4, false, 9), row(2, true, 3), row(1, false, 0)]);
    assert_eq!(total, 12);
    assert!(text.ends_with("pixel\tabc\t12\t3\t2\t2\n"));
}
