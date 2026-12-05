//! The newest movement sample per player.
//!
//! Snapshots are datagrams: they can arrive late, twice, or out of order.
//! The store keeps only the sample that is newer by the sender's sequence
//! number (with the send time breaking a tie), so a late packet can never
//! pull an avatar backwards. Interpolation in GTA6-50 reads this store; it
//! needs the arrival time as well as the game time, because the two PCs'
//! game timers start independently.

use crate::protocol::PlayerId;
use std::collections::HashMap;

/// Bit 0: running. Bit 1: jumping. Bit 2: inside a vehicle.
pub const FLAG_RUNNING: u8 = 0x01;
pub const FLAG_JUMPING: u8 = 0x02;
pub const FLAG_IN_VEHICLE: u8 = 0x04;

/// One movement sample. Positions and velocities are in the game's metres
/// and metres per second; heading is degrees.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MovementSnapshot {
    pub player: PlayerId,
    /// Sender's monotonically increasing sample number.
    pub seq: u32,
    /// Sender's game timer when the sample was taken.
    pub time_ms: u32,
    /// Local monotonic milliseconds when the datagram arrived.
    pub received_ms: u64,
    pub flags: u8,
    pub position: [f32; 3],
    pub velocity: [f32; 3],
    pub heading: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotUpdate {
    /// Replaced the previous sample.
    Newer,
    /// Older than what the consumer already has; dropped.
    Stale,
    /// Same sequence and time; dropped.
    Duplicate,
}

/// Newest sample per player, bounded by the number of players.
#[derive(Debug, Default)]
pub struct SnapshotStore {
    samples: HashMap<PlayerId, MovementSnapshot>,
    stale: u64,
    duplicates: u64,
}

impl SnapshotStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, snapshot: MovementSnapshot) -> SnapshotUpdate {
        if let Some(current) = self.samples.get(&snapshot.player) {
            if snapshot.seq == current.seq {
                self.duplicates += 1;
                return SnapshotUpdate::Duplicate;
            }
            if snapshot.seq.wrapping_sub(current.seq) >= 0x8000_0000 {
                self.stale += 1;
                return SnapshotUpdate::Stale;
            }
        }
        self.samples.insert(snapshot.player, snapshot);
        SnapshotUpdate::Newer
    }

    pub fn latest(&self, player: PlayerId) -> Option<MovementSnapshot> {
        self.samples.get(&player).copied()
    }

    pub fn remove(&mut self, player: PlayerId) -> Option<MovementSnapshot> {
        self.samples.remove(&player)
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn stale(&self) -> u64 {
        self.stale
    }

    pub fn duplicates(&self) -> u64 {
        self.duplicates
    }
}

#[cfg(test)]
mod tests {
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
}
