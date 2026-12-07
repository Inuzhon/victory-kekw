use super::*;

fn sample(seq: u32, time_ms: u32) -> MovementSnapshot {
    MovementSnapshot {
        player: PlayerId(2),
        seq,
        time_ms,
        received_ms: u64::from(time_ms) + 5,
        flags: 0,
        position: [f32::from(seq as u16), 0.0, 0.0],
        velocity: [0.0, 0.0, 0.0],
        heading: 0.0,
    }
}

#[test]
fn keeps_the_newest_and_drops_a_late_packet() {
    let mut store = SnapshotStore::new();
    assert_eq!(store.insert(sample(10, 100)), SnapshotUpdate::Newer);
    assert_eq!(store.insert(sample(9, 90)), SnapshotUpdate::Stale);
    assert_eq!(store.insert(sample(10, 100)), SnapshotUpdate::Duplicate);
    assert_eq!(store.latest(PlayerId(2)).unwrap().seq, 10);
    assert_eq!(store.stale(), 1);
    assert_eq!(store.duplicates(), 1);
}

#[test]
fn replaces_an_outdated_sample_for_the_same_player() {
    let mut store = SnapshotStore::new();
    store.insert(sample(1, 10));
    store.insert(sample(2, 20));
    assert_eq!(store.latest(PlayerId(2)).unwrap().seq, 2);
    assert_eq!(store.len(), 1);
}

#[test]
fn handles_the_sequence_wrap_without_going_back() {
    let mut store = SnapshotStore::new();
    store.insert(sample(u32::MAX, 1));
    assert_eq!(store.insert(sample(0, 2)), SnapshotUpdate::Newer);
    assert_eq!(store.latest(PlayerId(2)).unwrap().seq, 0);
    assert_eq!(store.insert(sample(u32::MAX, 1)), SnapshotUpdate::Stale);
}

#[test]
fn removal_lets_a_new_session_start_from_anywhere() {
    let mut store = SnapshotStore::new();
    store.insert(sample(50, 1));
    store.remove(PlayerId(2));
    assert_eq!(store.insert(sample(1, 2)), SnapshotUpdate::Newer);
}
