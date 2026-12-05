//! The bridge between the host's seat authority and the pose the game draws.
//!
//! GTA6-52 showed that a saved car can be matched in two game copies by its
//! model, position and heading, so the first network vehicle does not need a
//! spawn call. This type keeps that decision in one place:
//!
//! - [`VehicleAuthority`] decides who owns the driver seat and which
//!   generation a pose belongs to;
//! - [`MotionBuffer`] turns the driver's snapshots into a pose for the second
//!   client;
//! - the local mod maps the matched car to the pose and seats the partner's
//!   avatar, but never changes the seat by itself.
//!
//! The link is transport-agnostic on purpose: the session carries its output,
//! and the tests here do not need a socket or the title.

use crate::motion::{MotionBuffer, MotionConfig, Pose};
use crate::protocol::PlayerId;
use crate::snapshot::MovementSnapshot;
use crate::vehicle::{
    Seat, SeatDenied, VehicleAuthority, VehicleGrant, VehicleId, VehiclePose,
};
use crate::SessionId;

/// One shared car: host-authoritative seats plus the driver's motion.
#[derive(Debug)]
pub struct VehicleLink {
    authority: VehicleAuthority,
    motion: MotionBuffer,
    model: u32,
    origin: [f32; 3],
    heading: f32,
    seq: u32,
    last_snapshot: Option<MovementSnapshot>,
}

impl VehicleLink {
    pub fn new(
        vehicle: VehicleId,
        model: u32,
        origin: [f32; 3],
        heading: f32,
        members: impl IntoIterator<Item = PlayerId>,
        config: MotionConfig,
    ) -> Self {
        Self {
            authority: VehicleAuthority::new(vehicle, members),
            motion: MotionBuffer::new(PlayerId::NONE, config),
            model,
            origin,
            heading,
            seq: 0,
            last_snapshot: None,
        }
    }

    pub fn vehicle(&self) -> VehicleId {
        self.authority.id()
    }

    pub fn model(&self) -> u32 {
        self.model
    }

    /// The saved car's identity. A client matches its local copy by model and
    /// a position within `radius` of this point.
    pub fn origin(&self) -> ([f32; 3], f32) {
        (self.origin, self.heading)
    }

    pub fn driver(&self) -> Option<PlayerId> {
        self.authority.driver()
    }

    pub fn generation(&self) -> u64 {
        self.authority.generation()
    }

    pub fn seat_for(&self, player: PlayerId) -> Option<Seat> {
        self.authority.seat_of(player)
    }

    pub fn passenger(&self, seat: Seat) -> Option<PlayerId> {
        self.authority.passenger(seat)
    }

    pub fn request_seat(
        &mut self,
        player: PlayerId,
        seat: Seat,
        generation: u64,
    ) -> Result<VehicleGrant, SeatDenied> {
        let grant = self.authority.request(player, seat, generation)?;
        if seat.is_driver() {
            // A new driver owns a new generation and must not inherit the old
            // driver's interpolation history.
            self.motion.set_generation(SessionId(grant.generation));
            self.seq = 0;
        }
        Ok(grant)
    }

    pub fn release(&mut self, player: PlayerId) {
        let was_driver = self.authority.driver() == Some(player);
        self.authority.release(player);
        if was_driver {
            self.motion.set_generation(SessionId(self.authority.generation()));
            self.seq = 0;
        }
    }

    /// A transport disconnect only frees the seat. Session membership is owned
    /// by the session, so a returning player can request the seat again.
    pub fn disconnected(&mut self, player: PlayerId) {
        self.release(player);
    }

    /// Accept a vehicle pose only from the current driver and generation.
    /// Returns the accepted snapshot so the transport can relay it.
    pub fn publish_pose(
        &mut self,
        from: PlayerId,
        generation: u64,
        pose: VehiclePose,
        received_ms: u64,
    ) -> Option<MovementSnapshot> {
        if !self.authority.publish_pose(from, generation, pose) {
            return None;
        }
        self.seq = self.seq.wrapping_add(1).max(1);
        let mut snapshot = self.authority.snapshot(self.seq)?;
        snapshot.received_ms = received_ms;
        self.motion.set_generation(SessionId(generation));
        self.motion.push(snapshot);
        self.last_snapshot = Some(snapshot);
        Some(snapshot)
    }

    /// The pose the game tick should draw for the shared car.
    pub fn pose_at(&self, local_now_ms: u64) -> Option<Pose> {
        self.motion.pose_at(local_now_ms)
    }

    /// A snapshot for a newly joined client: the last accepted vehicle pose.
    pub fn latest_snapshot(&self) -> Option<MovementSnapshot> {
        self.last_snapshot
    }

    pub fn rejected_poses(&self) -> u64 {
        self.authority.rejected_poses()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vehicle::VehiclePose;

    fn pose(x: f32, time_ms: u32) -> VehiclePose {
        VehiclePose {
            position: [x, 0.0, 0.0],
            velocity: [0.0; 3],
            heading: 0.0,
            time_ms,
        }
    }

    fn link() -> VehicleLink {
        VehicleLink::new(
            VehicleId(1),
            3098136493,
            [10.0, 20.0, 3.0],
            45.0,
            [PlayerId(1), PlayerId(2)],
            MotionConfig::default(),
        )
    }

    #[test]
    fn the_host_and_one_passenger_share_one_car() {
        let mut link = link();
        let driver = link.request_seat(PlayerId(1), Seat::DRIVER, 1).unwrap();
        let passenger = link
            .request_seat(PlayerId(2), Seat::PASSENGER_FRONT, driver.generation)
            .unwrap();
        assert_eq!(link.driver(), Some(PlayerId(1)));
        assert_eq!(link.passenger(Seat::PASSENGER_FRONT), Some(PlayerId(2)));
        assert_eq!(link.seat_for(PlayerId(2)), Some(Seat::PASSENGER_FRONT));
        assert_eq!(passenger.generation, driver.generation);
        assert_eq!(link.origin(), ([10.0, 20.0, 3.0], 45.0));
    }

    #[test]
    fn only_the_driver_pose_enters_the_motion_buffer() {
        let mut link = link();
        let driver = link.request_seat(PlayerId(1), Seat::DRIVER, 1).unwrap();
        link.request_seat(PlayerId(2), Seat(0), driver.generation)
            .unwrap();
        assert!(link
            .publish_pose(PlayerId(2), driver.generation, pose(5.0, 1), 40)
            .is_none());
        let snapshot = link
            .publish_pose(PlayerId(1), driver.generation, pose(5.0, 1), 40)
            .unwrap();
        assert_eq!(snapshot.player, PlayerId(1));
        assert_eq!(link.rejected_poses(), 1);
        assert_eq!(link.latest_snapshot().unwrap().position[0], 5.0);
    }

    #[test]
    fn a_driver_change_resets_the_pose_timeline() {
        let mut link = link();
        let first = link.request_seat(PlayerId(1), Seat::DRIVER, 1).unwrap();
        link.publish_pose(PlayerId(1), first.generation, pose(1.0, 1), 40)
            .unwrap();
        link.release(PlayerId(1));
        let second = link.request_seat(PlayerId(2), Seat::DRIVER, 3).unwrap();
        assert!(link
            .publish_pose(PlayerId(1), first.generation, pose(2.0, 2), 80)
            .is_none());
        let snapshot = link
            .publish_pose(PlayerId(2), second.generation, pose(9.0, 3), 120)
            .unwrap();
        assert_eq!(snapshot.player, PlayerId(2));
        assert_eq!(link.latest_snapshot().unwrap().position[0], 9.0);
    }

    #[test]
    fn a_reconnected_passenger_gets_a_seat_again() {
        let mut link = link();
        let driver = link.request_seat(PlayerId(1), Seat::DRIVER, 1).unwrap();
        link.request_seat(PlayerId(2), Seat(1), driver.generation)
            .unwrap();
        link.disconnected(PlayerId(2));
        assert_eq!(link.passenger(Seat(1)), None);
        let generation = link.generation();
        let grant = link.request_seat(PlayerId(2), Seat(1), generation).unwrap();
        assert_eq!(grant.generation, generation);
        assert_eq!(link.passenger(Seat(1)), Some(PlayerId(2)));
    }

    #[test]
    fn the_pose_is_interpolated_on_the_transport_clock() {
        let mut link = link();
        let driver = link.request_seat(PlayerId(1), Seat::DRIVER, 1).unwrap();
        let mut first = pose(1.0, 1_000);
        first.velocity = [10.0, 0.0, 0.0];
        let snapshot = link.publish_pose(PlayerId(1), driver.generation, first, 40).unwrap();
        // The transport clock is the arrival time; the motion buffer anchors
        // its offset from this first packet.
        assert!(link.pose_at(1_100).is_some());
        assert_eq!(snapshot.time_ms, 1_000);
    }
}
