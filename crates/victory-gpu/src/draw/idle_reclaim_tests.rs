use super::idle_reclaim_due;

#[test]
fn idle_reclaim_is_throttled_for_250_ms() {
    assert!(!idle_reclaim_due(249, 0));
    assert!(idle_reclaim_due(250, 0));
    assert!(idle_reclaim_due(500, 250));
    assert!(!idle_reclaim_due(200, 250));
}
