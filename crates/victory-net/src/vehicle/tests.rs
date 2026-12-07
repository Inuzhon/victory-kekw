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
