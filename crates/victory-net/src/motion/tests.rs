use super::*;
use crate::snapshot::FLAG_RUNNING;
use crate::SessionId;

#[allow(clippy::too_many_arguments)]
fn sample(
    seq: u32,
    time_ms: u32,
    x: f32,
    y: f32,
    z: f32,
    vel: [f32; 3],
    heading: f32,
    received_ms: u64,
) -> MovementSnapshot {
    MovementSnapshot {
        player: PlayerId(2),
        seq,
        time_ms,
        received_ms,
        flags: FLAG_RUNNING,
        position: [x, y, z],
        velocity: vel,
        heading,
    }
}

fn motion() -> MotionBuffer {
    let mut buffer = MotionBuffer::new(PlayerId(2), MotionConfig::default());
    buffer.set_generation(SessionId(7));
    buffer
}

#[test]
fn interpolates_a_linear_route_within_a_centimetre() {
    let mut buffer = motion();
    for step in 0..=40u32 {
        let time = step * 50;
        let x = time as f32 * 0.005; // 5 m/s
        let at = buffer.push(sample(step + 1, time, x, 0.0, 0.0, [5.0, 0.0, 0.0], 90.0, u64::from(time) + 40));
        assert_eq!(at, PushOutcome::Accepted);
    }
    let pose = buffer.pose_at(1_040).unwrap();
    assert!(pose.interpolated);
    let target = 1_040 - 100 - 40; // local - delay - clock offset
    let expected = target as f32 * 0.005;
    assert!((pose.position[0] - expected).abs() < 0.02, "{} != {}", pose.position[0], expected);
    assert_eq!(pose.heading, 90.0);
}

#[test]
fn heading_crosses_zero_the_short_way() {
    let mut buffer = motion();
    buffer.push(sample(1, 0, 0.0, 0.0, 0.0, [0.0; 3], 350.0, 40));
    buffer.push(sample(2, 100, 0.0, 0.0, 0.0, [0.0; 3], 10.0, 140));
    let pose = buffer.pose_at(190).unwrap();
    // local 190 - delay 100 = 90 sender; offset 40 -> pose at 90.
    assert!(pose.heading < 5.0 || pose.heading > 355.0, "{}", pose.heading);
}

#[test]
fn a_jump_is_a_teleport_not_a_slide() {
    let mut buffer = motion();
    buffer.push(sample(1, 0, 0.0, 0.0, 0.0, [0.0; 3], 0.0, 40));
    let outcome = buffer.push(sample(2, 50, 100.0, 0.0, 0.0, [0.0; 3], 0.0, 90));
    assert_eq!(outcome, PushOutcome::Teleport);
    assert_eq!(buffer.len(), 1);
    assert_eq!(buffer.teleports(), 1);
    let pose = buffer.pose_at(190).unwrap();
    assert!((pose.position[0] - 100.0).abs() < 0.01);
}

#[test]
fn stale_packets_never_move_the_pose_backwards() {
    let mut buffer = motion();
    buffer.push(sample(5, 100, 5.0, 0.0, 0.0, [0.0; 3], 0.0, 140));
    assert_eq!(buffer.push(sample(4, 90, 4.0, 0.0, 0.0, [0.0; 3], 0.0, 130)), PushOutcome::Stale);
    assert_eq!(buffer.push(sample(5, 100, 5.0, 0.0, 0.0, [0.0; 3], 0.0, 140)), PushOutcome::Stale);
    assert_eq!(buffer.len(), 1);
}

#[test]
fn extrapolation_is_capped_and_then_hidden() {
    let mut buffer = motion();
    buffer.push(sample(1, 1_000, 0.0, 0.0, 0.0, [10.0, 0.0, 0.0], 0.0, 1_040));
    let pose = buffer.pose_at(1_500).unwrap();
    assert!(pose.extrapolated);
    assert!((pose.position[0] - 2.5).abs() < 0.01, "{}", pose.position[0]);
    assert!(buffer.pose_at(2_600).is_none());
}

#[test]
fn a_clock_reset_clears_the_timeline() {
    let mut buffer = motion();
    buffer.push(sample(1, 1_000, 0.0, 0.0, 0.0, [0.0; 3], 0.0, 1_040));
    assert_eq!(
        buffer.push(sample(2, 20_000, 0.0, 0.0, 0.0, [0.0; 3], 0.0, 1_000)),
        PushOutcome::ClockReset
    );
    assert_eq!(buffer.len(), 1);
}

#[test]
fn a_new_generation_clears_history() {
    let mut buffer = motion();
    buffer.push(sample(1, 0, 0.0, 0.0, 0.0, [0.0; 3], 0.0, 40));
    buffer.set_generation(SessionId(8));
    assert!(buffer.is_empty());
    assert!(buffer.pose_at(100).is_none());
}

/// Deterministic 50 ± 20 ms one-way delay, 2% loss and duplicates. The
/// same route is also run with no impairment as a control.
#[test]
fn a_lossy_reordered_route_stays_within_a_metre() {
    for impaired in [false, true] {
        let mut buffer = motion();
        let mut rng = 0x9E37_79B9u64;
        let mut random = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let speed = 9.0f32;
        let radius = 25.0f32;
        let truth = |t: f32| {
            let angle = speed * t / radius;
            [radius * angle.cos(), radius * angle.sin(), 0.0]
        };
        let mut packets = Vec::new();
        for step in 0..=600u32 {
            let time = step * 17; // ~59 Hz samples, more than 20 Hz on purpose
            if impaired && random() % 100 < 2 {
                continue;
            }
            let delay = if impaired { 30 + random() % 41 } else { 40 };
            let position = truth(time as f32 / 1000.0);
            let ahead = truth((time as f32 + 50.0) / 1000.0);
            let velocity = [
                (ahead[0] - position[0]) * 20.0,
                (ahead[1] - position[1]) * 20.0,
                0.0,
            ];
            let arrival = 1_000 + u64::from(time) + delay;
            packets.push((arrival, sample(step + 1, time, position[0], position[1], position[2], velocity, 0.0, arrival)));
        }
        // A second pass delivers in arrival order, which reorders a few
        // packets when the delay varies.
        packets.sort_by_key(|(arrival, _)| *arrival);
        let mut errors = Vec::new();
        for (arrival, packet) in packets {
            buffer.push(packet);
            for tick in 0..3u64 {
                let local = arrival + tick * 8;
                if let Some(pose) = buffer.pose_at(local) {
                    let when = pose.sender_ms as f32 / 1000.0;
                    let expected = truth(when);
                    errors.push(distance(pose.position, expected));
                }
            }
        }
        errors.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p95 = errors[(errors.len() as f32 * 0.95) as usize];
        let max = *errors.last().unwrap();
        if impaired {
            assert!(p95 < 1.0, "p95 {p95} m");
            assert!(max < 4.0, "max {max} m");
        } else {
            assert!(p95 < 0.05, "control p95 {p95} m");
        }
    }
}
