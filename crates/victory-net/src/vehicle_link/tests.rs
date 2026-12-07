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
