use super::*;

const MIB: usize = 1 << 20;

fn pool_with_sizes(sizes: &[usize]) -> SnapshotPool {
    SnapshotPool {
        idle: sizes.iter().map(|&size| IdleSnapshot {
            bytes: Vec::with_capacity(size * MIB),
            returned_ms: 0,
        }).collect(),
        critical: false,
    }
}

#[test]
fn sweep_keeps_small_buffers_after_swap_remove() {
    let mut pool = pool_with_sizes(&[174, 96, 80, 4]);
    let active = pool.take_fit(174 * MIB).unwrap();
    assert_eq!(pool.sweep(SNAPSHOT_IDLE_MS, true, false).len(), 2);
    assert!(pool.take_fit(174 * MIB).is_none());
    assert_eq!(pool.take_fit(MIB).unwrap().capacity(), 4 * MIB);
    assert_eq!(active.capacity(), 174 * MIB);
}

#[test]
fn sweep_keeps_repeated_large_requests_until_they_go_idle() {
    let mut pool = pool_with_sizes(&[174, 4]);
    for now in (1..=7).map(|second| second * 1_000) {
        assert!(pool.sweep(now, true, false).is_empty());
        assert!(pool.take_fit(8 * MIB).is_none());
        let bytes = pool.take_fit(174 * MIB).unwrap();
        pool.idle.push(IdleSnapshot { bytes, returned_ms: now });
    }

    assert_eq!(pool.sweep(7_000 + SNAPSHOT_IDLE_MS, true, false).len(), 1);
    assert!(pool.take_fit(174 * MIB).is_none());
    assert_eq!(pool.take_fit(MIB).unwrap().capacity(), 4 * MIB);
}

#[test]
fn critical_sweep_drains_even_recent_buffers_and_clears_on_recovery() {
    let mut pool = pool_with_sizes(&[174, 4]);
    assert_eq!(pool.sweep(1_000, true, true).len(), 2);
    assert!(pool.idle.is_empty());
    assert!(pool.critical);
    assert!(pool.sweep(2_000, false, false).is_empty());
    assert!(!pool.critical);
}
