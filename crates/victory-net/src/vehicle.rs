//! Who owns the shared vehicle, and which seat a player holds.
//!
//! The host is the only authority over seats: two players may ask for the
//! driver seat in the same tick, and exactly one grant must come back. The
//! driver is also the physics owner, so every accepted vehicle pose carries
//! the ownership generation it belongs to; after a driver change the previous
//! owner's packets are stale even though the vehicle id did not change.
//!
//! This module is deliberately free of sockets and game calls. The native mod
//! feeds it seat requests, disconnects and vehicle poses; the session carries
//! the results. The tests here are the race and reconnect contract GTA6-53
//! needs before the two-PC run.

use crate::protocol::PlayerId;
use crate::snapshot::MovementSnapshot;
use std::collections::HashSet;

/// A session-scoped vehicle. The host allocates it; zero is never valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VehicleId(pub u32);

impl VehicleId {
    pub const NONE: Self = Self(0);

    pub fn is_none(self) -> bool {
        self.0 == 0
    }
}

/// `-1` is the driver; `0..=3` are passenger seats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seat(pub i8);

impl Seat {
    pub const DRIVER: Self = Self(-1);
    pub const PASSENGER_FRONT: Self = Self(0);

    pub fn is_driver(self) -> bool {
        self.0 == -1
    }

    pub fn index(self) -> Option<usize> {
        usize::try_from(self.0).ok().filter(|index| *index < 4)
    }
}

/// One vehicle as the session publishes it. The host owns the seats; the
/// client uses `origin` and `model` to find the same saved car locally.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VehicleSnapshot {
    pub id: VehicleId,
    pub model: u32,
    pub generation: u64,
    pub driver: PlayerId,
    pub seats: [Option<PlayerId>; 4],
    pub origin: [f32; 3],
    pub origin_heading: f32,
    pub pose: VehiclePose,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VehiclePose {
    pub position: [f32; 3],
    pub velocity: [f32; 3],
    pub heading: f32,
    /// Driver's game timer.
    pub time_ms: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeatDenied {
    UnknownPlayer,
    DriverTaken,
    SeatTaken,
    DriverMustLeaveFirst,
    StaleGeneration,
    NotTheDriver,
    VehicleFull,
}

impl std::fmt::Display for SeatDenied {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UnknownPlayer => "the player is not in this session",
            Self::DriverTaken => "another player already owns the driver seat",
            Self::SeatTaken => "the passenger seat is occupied",
            Self::DriverMustLeaveFirst => "the driver must release the seat first",
            Self::StaleGeneration => "the request belongs to an older ownership generation",
            Self::NotTheDriver => "only the current driver may publish a vehicle pose",
            Self::VehicleFull => "the vehicle has no free seat",
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VehicleGrant {
    pub vehicle: VehicleId,
    pub seat: Seat,
    pub generation: u64,
}

/// Host-side vehicle state for one vehicle.
#[derive(Debug)]
pub struct VehicleAuthority {
    id: VehicleId,
    generation: u64,
    driver: Option<PlayerId>,
    passengers: [Option<PlayerId>; 4],
    members: HashSet<PlayerId>,
    pose: Option<(u64, VehiclePose)>,
    driver_changes: u64,
    rejected_poses: u64,
}

impl VehicleSnapshot {
    /// The seat this player holds in the published vehicle.
    pub fn seat_of(&self, player: PlayerId) -> Option<Seat> {
        if self.driver == player {
            return Some(Seat::DRIVER);
        }
        self.seats
            .iter()
            .position(|seat| *seat == Some(player))
            .map(|index| Seat(index as i8))
    }

    /// First free passenger seat, for a local car whose driver is the local
    /// player and whose remote avatar must ride beside them.
    pub fn free_passenger(&self) -> Option<Seat> {
        self.seats
            .iter()
            .position(|seat| seat.is_none())
            .map(|index| Seat(index as i8))
    }
}

impl VehicleAuthority {
    pub fn new(id: VehicleId, members: impl IntoIterator<Item = PlayerId>) -> Self {
        Self {
            id,
            generation: 1,
            driver: None,
            passengers: [None; 4],
            members: members.into_iter().collect(),
            pose: None,
            driver_changes: 0,
            rejected_poses: 0,
        }
    }

    pub fn id(&self) -> VehicleId {
        self.id
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn driver(&self) -> Option<PlayerId> {
        self.driver
    }

    pub fn passenger(&self, seat: Seat) -> Option<PlayerId> {
        seat.index().and_then(|index| self.passengers[index])
    }

    pub fn seat_of(&self, player: PlayerId) -> Option<Seat> {
        if self.driver == Some(player) {
            return Some(Seat::DRIVER);
        }
        self.passengers
            .iter()
            .position(|occupant| *occupant == Some(player))
            .map(|index| Seat(index as i8))
    }

    /// Ask for a seat. A stale generation is refused before it can change
    /// anything; otherwise the host grants exactly one driver.
    pub fn request(
        &mut self,
        player: PlayerId,
        seat: Seat,
        generation: u64,
    ) -> Result<VehicleGrant, SeatDenied> {
        if !self.members.contains(&player) {
            return Err(SeatDenied::UnknownPlayer);
        }
        if generation != self.generation {
            return Err(SeatDenied::StaleGeneration);
        }
        if seat.is_driver() {
            if self.driver == Some(player) {
                return Ok(self.grant(player, seat));
            }
            if self.driver.is_some() {
                return Err(SeatDenied::DriverTaken);
            }
            self.clear_player(player);
            self.driver = Some(player);
            self.generation = self.generation.wrapping_add(1).max(1);
            self.driver_changes += 1;
            return Ok(self.grant(player, Seat::DRIVER));
        }
        let Some(index) = seat.index() else {
            return Err(SeatDenied::VehicleFull);
        };
        if self.driver == Some(player) {
            return Err(SeatDenied::DriverMustLeaveFirst);
        }
        if self.passengers[index].is_some_and(|other| other != player) {
            return Err(SeatDenied::SeatTaken);
        }
        self.clear_player(player);
        self.passengers[index] = Some(player);
        Ok(self.grant(player, seat))
    }

    /// Leave the vehicle, or release it on disconnect. A driver change opens
    /// a new ownership generation.
    pub fn release(&mut self, player: PlayerId) {
        if self.driver == Some(player) {
            self.driver = None;
            self.generation = self.generation.wrapping_add(1).max(1);
            self.driver_changes += 1;
            self.pose = None;
        }
        self.clear_player(player);
    }

    /// The session dropped this player; same effect as a release, and the
    /// player no longer counts as a member.
    pub fn disconnected(&mut self, player: PlayerId) {
        self.release(player);
        self.members.remove(&player);
    }

    /// A vehicle pose from the current driver. The previous driver's packet
    /// and any packet from a passenger are ignored.
    pub fn publish_pose(
        &mut self,
        from: PlayerId,
        generation: u64,
        pose: VehiclePose,
    ) -> bool {
        if self.driver != Some(from) {
            self.rejected_poses += 1;
            return false;
        }
        if generation != self.generation {
            self.rejected_poses += 1;
            return false;
        }
        if !pose.position.iter().all(|value| value.is_finite())
            || !pose.velocity.iter().all(|value| value.is_finite())
            || !pose.heading.is_finite()
        {
            self.rejected_poses += 1;
            return false;
        }
        self.pose = Some((generation, pose));
        true
    }

    pub fn pose(&self) -> Option<VehiclePose> {
        self.pose.map(|(_, pose)| pose)
    }

    /// The vehicle as the smoothing buffer sees it: the driver is the entity,
    /// the vehicle id is the stream. Seat changes only affect `generation`.
    pub fn snapshot(&self, seq: u32) -> Option<MovementSnapshot> {
        let (_, pose) = self.pose?;
        Some(MovementSnapshot {
            player: self.driver?,
            seq,
            time_ms: pose.time_ms,
            received_ms: 0,
            flags: 0,
            position: pose.position,
            velocity: pose.velocity,
            heading: pose.heading,
        })
    }

    pub fn driver_changes(&self) -> u64 {
        self.driver_changes
    }

    pub fn rejected_poses(&self) -> u64 {
        self.rejected_poses
    }

    fn grant(&self, player: PlayerId, seat: Seat) -> VehicleGrant {
        let _ = player;
        VehicleGrant {
            vehicle: self.id,
            seat,
            generation: self.generation,
        }
    }

    fn clear_player(&mut self, player: PlayerId) {
        for seat in &mut self.passengers {
            if *seat == Some(player) {
                *seat = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vehicle() -> VehicleAuthority {
        VehicleAuthority::new(VehicleId(1), [PlayerId(1), PlayerId(2)])
    }

    #[test]
    fn two_players_race_for_the_driver_seat_and_only_one_wins() {
        let mut vehicle = vehicle();
        let first = vehicle.request(PlayerId(1), Seat::DRIVER, 1);
        assert!(first.is_ok());
        assert_eq!(vehicle.generation(), 2);
        assert!(matches!(
            vehicle.request(PlayerId(2), Seat::DRIVER, 2),
            Err(SeatDenied::DriverTaken)
        ));
        assert_eq!(vehicle.driver(), Some(PlayerId(1)));
        assert_eq!(vehicle.driver_changes(), 1);
    }

    #[test]
    fn a_passenger_cannot_take_a_taken_seat() {
        let mut vehicle = vehicle();
        vehicle.request(PlayerId(1), Seat::PASSENGER_FRONT, 1).unwrap();
        assert!(matches!(
            vehicle.request(PlayerId(2), Seat::PASSENGER_FRONT, 1),
            Err(SeatDenied::SeatTaken)
        ));
    }

    #[test]
    fn a_driver_change_opens_a_new_generation_and_ignores_the_old_owner() {
        let mut vehicle = vehicle();
        vehicle.request(PlayerId(1), Seat::DRIVER, 1).unwrap();
        let gen1 = vehicle.generation();
        let pose = VehiclePose {
            position: [1.0, 2.0, 3.0],
            velocity: [0.0; 3],
            heading: 10.0,
            time_ms: 1,
        };
        assert!(vehicle.publish_pose(PlayerId(1), gen1, pose));
        vehicle.release(PlayerId(1));
        let gen2 = vehicle.generation();
        assert_ne!(gen1, gen2);
        assert!(!vehicle.publish_pose(PlayerId(1), gen1, pose));
        vehicle.request(PlayerId(2), Seat::DRIVER, gen2).unwrap();
        assert_eq!(vehicle.generation(), gen2 + 1);
        assert!(!vehicle.publish_pose(PlayerId(1), gen1, pose));
        assert_eq!(vehicle.rejected_poses(), 2);
        assert!(vehicle.publish_pose(PlayerId(2), gen2 + 1, pose));
    }

    #[test]
    fn a_passenger_pose_is_ignored() {
        let mut vehicle = vehicle();
        vehicle.request(PlayerId(1), Seat::DRIVER, 1).unwrap();
        vehicle.request(PlayerId(2), Seat(0), 2).unwrap();
        let pose = VehiclePose {
            position: [0.0; 3],
            velocity: [0.0; 3],
            heading: 0.0,
            time_ms: 1,
        };
        assert!(!vehicle.publish_pose(PlayerId(2), 2, pose));
        assert_eq!(vehicle.rejected_poses(), 1);
    }

    #[test]
    fn a_disconnected_driver_frees_every_seat() {
        let mut vehicle = vehicle();
        vehicle.request(PlayerId(1), Seat::DRIVER, 1).unwrap();
        vehicle.request(PlayerId(2), Seat(1), 2).unwrap();
        vehicle.disconnected(PlayerId(1));
        assert_eq!(vehicle.driver(), None);
        assert_eq!(vehicle.passenger(Seat(1)), Some(PlayerId(2)));
        assert!(vehicle.request(PlayerId(1), Seat(0), vehicle.generation()).is_err());
        assert_eq!(vehicle.generation(), 3);
    }

    #[test]
    fn a_stale_request_cannot_rewrite_seats() {
        let mut vehicle = vehicle();
        vehicle.request(PlayerId(1), Seat::DRIVER, 1).unwrap();
        assert!(matches!(
            vehicle.request(PlayerId(2), Seat(0), 1),
            Err(SeatDenied::StaleGeneration)
        ));
        assert_eq!(vehicle.passenger(Seat(0)), None);
    }

    #[test]
    fn a_driver_must_release_before_taking_a_passenger_seat() {
        let mut vehicle = vehicle();
        vehicle.request(PlayerId(1), Seat::DRIVER, 1).unwrap();
        assert!(matches!(
            vehicle.request(PlayerId(1), Seat(0), 2),
            Err(SeatDenied::DriverMustLeaveFirst)
        ));
    }

    #[test]
    fn snapshot_reports_seats_and_the_first_free_passenger() {
        let snapshot = VehicleSnapshot {
            id: VehicleId(1),
            model: 3098136493,
            generation: 2,
            driver: PlayerId(1),
            seats: [Some(PlayerId(2)), None, None, None],
            origin: [0.0; 3],
            origin_heading: 0.0,
            pose: VehiclePose {
                position: [0.0; 3],
                velocity: [0.0; 3],
                heading: 0.0,
                time_ms: 0,
            },
        };
        assert_eq!(snapshot.seat_of(PlayerId(1)), Some(Seat::DRIVER));
        assert_eq!(snapshot.seat_of(PlayerId(2)), Some(Seat(0)));
        assert_eq!(snapshot.free_passenger(), Some(Seat(1)));
    }

    #[test]
    fn the_vehicle_snapshot_uses_the_driver_and_generation() {
        let mut vehicle = vehicle();
        vehicle.request(PlayerId(1), Seat::DRIVER, 1).unwrap();
        let pose = VehiclePose {
            position: [4.0, 5.0, 6.0],
            velocity: [1.0, 0.0, 0.0],
            heading: 90.0,
            time_ms: 42,
        };
        assert!(vehicle.publish_pose(PlayerId(1), 2, pose));
        let snapshot = vehicle.snapshot(7).unwrap();
        assert_eq!(snapshot.player, PlayerId(1));
        assert_eq!(snapshot.position, [4.0, 5.0, 6.0]);
        assert_eq!(snapshot.seq, 7);
    }
}
