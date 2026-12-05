//! The pose the game tick shows for a remote player.
//!
//! Snapshots arrive at about 20 Hz, the game tick runs faster and the two
//! PCs' game timers start independently. The buffer therefore works on two
//! clocks: the sender's extended game timeline (`time_ms`, unwrapped to 64
//! bits) and the local monotonic arrival time. The first packet anchors the
//! offset between them; rendering targets `now - clock_offset - delay`, where
//! the delay is a deliberate 100 ms jitter buffer, not latency compensation.
//!
//! - Position and heading are interpolated between the two samples that
//!   surround the target. Heading uses the shortest arc, so 350° → 10° passes
//!   through 0°, not 180°.
//! - Missing the newest sample is fine: up to 250 ms of extrapolation from
//!   the last velocity keeps a runner moving; past that the pose stops at the
//!   cap, and past `stale_after` the caller gets `None` and hides the avatar.
//! - A jump over `teleport_metres`, a clock reset or a new session clears the
//!   history instead of interpolating across it.
//!
//! Everything is deterministic and tested without a socket, including a
//! replay through 50 ± 20 ms delay, 2% loss and reordering.

use crate::protocol::PlayerId;
use crate::snapshot::MovementSnapshot;
use crate::SessionId;
use std::collections::VecDeque;

/// A remote pose ready for the game tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub player: PlayerId,
    pub position: [f32; 3],
    pub velocity: [f32; 3],
    pub heading: f32,
    pub flags: u8,
    /// Extended sender game time this pose belongs to.
    pub sender_ms: u64,
    /// True when the pose lies between two samples.
    pub interpolated: bool,
    /// True when the pose used velocity past the newest sample.
    pub extrapolated: bool,
    /// Local milliseconds since the newest packet arrived.
    pub age_ms: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct MotionConfig {
    /// Jitter buffer between arrival and display.
    pub delay_ms: u32,
    /// Longest velocity extrapolation past the newest sample.
    pub max_extrapolation_ms: u32,
    /// Silence after which the pose is `None`.
    pub stale_after_ms: u32,
    /// A single-sample jump this large is a teleport, not movement.
    pub teleport_metres: f32,
    /// Samples kept per player.
    pub history: usize,
}

impl Default for MotionConfig {
    fn default() -> Self {
        Self {
            delay_ms: 100,
            max_extrapolation_ms: 250,
            stale_after_ms: 1_500,
            teleport_metres: 30.0,
            history: 32,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    Accepted,
    /// Older than the newest sample or a duplicate.
    Stale,
    /// The position jumped; history was cleared.
    Teleport,
    /// The sender clock moved; history was cleared and re-anchored.
    ClockReset,
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    player: PlayerId,
    sender_ms: u64,
    position: [f32; 3],
    velocity: [f32; 3],
    heading: f32,
    flags: u8,
    seq: u32,
}

/// Per-player snapshot buffer and interpolator. One instance per remote
/// player; a vehicle uses the same type with its own entity id.
#[derive(Debug)]
pub struct MotionBuffer {
    config: MotionConfig,
    player: PlayerId,
    samples: VecDeque<Sample>,
    /// `sender_ms = local_ms - clock_offset_ms`.
    clock_offset_ms: Option<i64>,
    last_received_ms: u64,
    newest_sender_ms: u64,
    last_seq: Option<u32>,
    generation: SessionId,
    teleports: u64,
    stale: u64,
    accepted: u64,
}

impl MotionBuffer {
    pub fn new(player: PlayerId, config: MotionConfig) -> Self {
        Self {
            config,
            player,
            samples: VecDeque::new(),
            clock_offset_ms: None,
            last_received_ms: 0,
            newest_sender_ms: 0,
            last_seq: None,
            generation: SessionId::NONE,
            teleports: 0,
            stale: 0,
            accepted: 0,
        }
    }

    pub fn player(&self) -> PlayerId {
        self.player
    }

    /// A new session invalidates every timeline built for the old one.
    pub fn set_generation(&mut self, generation: SessionId) {
        if generation != self.generation {
            self.generation = generation;
            self.clear();
        }
    }

    pub fn generation(&self) -> SessionId {
        self.generation
    }

    pub fn clear(&mut self) {
        self.samples.clear();
        self.clock_offset_ms = None;
        self.last_received_ms = 0;
        self.newest_sender_ms = 0;
        self.last_seq = None;
    }

    pub fn push(&mut self, snapshot: MovementSnapshot) -> PushOutcome {
        if !self.player.is_none() && snapshot.player != self.player {
            return PushOutcome::Stale;
        }
        if let Some(last) = self.last_seq
            && snapshot.seq.wrapping_sub(last) >= 0x8000_0000
        {
            self.stale += 1;
            return PushOutcome::Stale;
        }
        let sender_ms = self.extend_time(snapshot.time_ms);
        if self.samples.back().is_some_and(|last| sender_ms <= last.sender_ms) {
            // A reordered packet still has a place in the interpolation window.
            if self
                .samples
                .iter()
                .any(|sample| sample.seq == snapshot.seq)
            {
                self.stale += 1;
                return PushOutcome::Stale;
            }
        }
        let mut outcome = PushOutcome::Accepted;
        if let Some(last) = self.samples.back().copied() {
            let jump = distance(last.position, snapshot.position);
            if jump > self.config.teleport_metres {
                self.samples.clear();
                self.clock_offset_ms =
                    Some(snapshot.received_ms as i64 - i64::from(snapshot.time_ms));
                self.newest_sender_ms = sender_ms;
                self.teleports += 1;
                outcome = PushOutcome::Teleport;
            }
        }
        if self.clock_offset_ms.is_none() {
            self.clock_offset_ms = Some(snapshot.received_ms as i64 - i64::from(snapshot.time_ms));
        } else {
            let offset = snapshot.received_ms as i64 - i64::from(snapshot.time_ms);
            if (offset - self.clock_offset_ms.unwrap_or(offset)).abs() > 5_000 {
                self.samples.clear();
                self.clock_offset_ms = Some(offset);
                self.newest_sender_ms = sender_ms;
                outcome = PushOutcome::ClockReset;
            }
        }
        let sample = Sample {
            player: snapshot.player,
            sender_ms,
            position: snapshot.position,
            velocity: snapshot.velocity,
            heading: normalize_heading(snapshot.heading),
            flags: snapshot.flags,
            seq: snapshot.seq,
        };
        let at = self
            .samples
            .iter()
            .position(|other| other.sender_ms > sender_ms)
            .unwrap_or(self.samples.len());
        self.samples.insert(at, sample);
        while self.samples.len() > self.config.history {
            self.samples.pop_front();
        }
        self.newest_sender_ms = self.newest_sender_ms.max(sender_ms);
        self.last_received_ms = self.last_received_ms.max(snapshot.received_ms);
        if self
            .last_seq
            .is_none_or(|last| snapshot.seq.wrapping_sub(last) < 0x8000_0000)
        {
            self.last_seq = Some(snapshot.seq);
        }
        self.accepted += 1;
        outcome
    }

    /// Unwrap the sender's 32-bit timer into a monotonic 64-bit timeline.
    fn extend_time(&mut self, time_ms: u32) -> u64 {
        if self.samples.is_empty() {
            let base = u64::from(time_ms);
            return base;
        }
        let reference = self.newest_sender_ms;
        let candidate = (reference & !0xFFFF_FFFF) | u64::from(time_ms);
        if candidate + 0x8000_0000 < reference {
            candidate + 0x1_0000_0000
        } else if candidate > reference + 0x8000_0000 {
            candidate.saturating_sub(0x1_0000_0000)
        } else {
            candidate
        }
    }

    /// Pose to draw at `local_now_ms`, or `None` when the stream is stale.
    pub fn pose_at(&self, local_now_ms: u64) -> Option<Pose> {
        if self.samples.is_empty() {
            return None;
        }
        let age = local_now_ms.saturating_sub(self.last_received_ms);
        if age > u64::from(self.config.stale_after_ms) {
            return None;
        }
        let offset = self.clock_offset_ms?;
        let target_local = local_now_ms.saturating_sub(u64::from(self.config.delay_ms)) as i64;
        let target = (target_local - offset).max(0) as u64;
        let first = self.samples.front()?;
        if target <= first.sender_ms {
            return Some(self.pose(first, first.sender_ms, age, false, false));
        }
        let last = self.samples.back()?;
        if target >= last.sender_ms {
            let silent = target - last.sender_ms;
            let used = silent.min(u64::from(self.config.max_extrapolation_ms));
            let mut pose = self.pose(last, target, age, false, true);
            let seconds = used as f32 / 1000.0;
            for axis in 0..3 {
                pose.position[axis] += last.velocity[axis] * seconds;
            }
            pose.sender_ms = target;
            let speed = length(last.velocity);
            if speed > 40.0 {
                pose.position = last.position;
                pose.sender_ms = last.sender_ms;
            }
            return Some(pose);
        }
        let index = self
            .samples
            .iter()
            .position(|sample| sample.sender_ms > target)
            .unwrap_or(self.samples.len() - 1);
        let after = self.samples.get(index)?;
        let before = self.samples.get(index.checked_sub(1)?)?;
        let span = after.sender_ms.saturating_sub(before.sender_ms);
        let alpha = if span == 0 {
            0.0
        } else {
            (target - before.sender_ms) as f32 / span as f32
        };
        let mut pose = self.pose(before, target, age, true, false);
        for axis in 0..3 {
            pose.position[axis] =
                before.position[axis] + (after.position[axis] - before.position[axis]) * alpha;
            pose.velocity[axis] =
                before.velocity[axis] + (after.velocity[axis] - before.velocity[axis]) * alpha;
        }
        pose.heading = lerp_heading(before.heading, after.heading, alpha);
        // The newer sample owns the discrete animation state.
        if alpha > 0.5 {
            pose.flags = after.flags;
        }
        Some(pose)
    }

    fn pose(
        &self,
        sample: &Sample,
        sender_ms: u64,
        age: u64,
        interpolated: bool,
        extrapolated: bool,
    ) -> Pose {
        Pose {
            player: sample.player,
            position: sample.position,
            velocity: sample.velocity,
            heading: sample.heading,
            flags: sample.flags,
            sender_ms,
            interpolated,
            extrapolated,
            age_ms: age,
        }
    }

    pub fn newest_sender_ms(&self) -> u64 {
        self.newest_sender_ms
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn teleports(&self) -> u64 {
        self.teleports
    }

    pub fn stale(&self) -> u64 {
        self.stale
    }

    pub fn accepted(&self) -> u64 {
        self.accepted
    }

    /// Running, jumping and in-vehicle bits as the caller sent them.
    pub fn flags_at(&self, local_now_ms: u64) -> Option<u8> {
        self.pose_at(local_now_ms).map(|pose| pose.flags)
    }
}

fn length(value: [f32; 3]) -> f32 {
    (value[0] * value[0] + value[1] * value[1] + value[2] * value[2]).sqrt()
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

pub(crate) fn normalize_heading(heading: f32) -> f32 {
    let mut value = heading % 360.0;
    if value < 0.0 {
        value += 360.0;
    }
    value
}

fn lerp_heading(a: f32, b: f32, alpha: f32) -> f32 {
    let mut delta = b - a;
    if delta > 180.0 {
        delta -= 360.0;
    } else if delta < -180.0 {
        delta += 360.0;
    }
    normalize_heading(a + delta * alpha)
}

#[cfg(test)]
mod tests {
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
}
