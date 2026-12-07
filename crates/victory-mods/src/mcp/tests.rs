use super::*;

#[test]
fn arrival_checks_height_and_wraps_the_heading() {
    let target = TeleportTarget { position: [10.0, 20.0, 4.0], heading_degrees: 359.0 };
    let mut pose = PlayerPose { position: [10.0, 20.0, 4.0], heading_degrees: 1.0, game_time_ms: 10 };
    assert!(at_target(pose, target));
    pose.position[2] += 1.027;
    assert!(!at_target(pose, target));
}
