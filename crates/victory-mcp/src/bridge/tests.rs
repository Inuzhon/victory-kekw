use super::*;

#[test]
fn a_cancelled_or_expired_permit_cannot_start_a_mutation() {
    let cancelled = StartPermit { deadline: Instant::now() + TICK_TIMEOUT, state: AtomicU8::new(QUEUED) };
    assert!(!cancelled.cancel());
    assert!(cancelled.begin().is_err());

    let expired = StartPermit { deadline: Instant::now(), state: AtomicU8::new(QUEUED) };
    assert!(expired.begin().is_err());

    let started = StartPermit { deadline: Instant::now() + TICK_TIMEOUT, state: AtomicU8::new(QUEUED) };
    started.begin().unwrap();
    assert!(started.cancel());
    assert!(started.begin().is_err());
}
