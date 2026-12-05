//! Reliable, ordered events over the unreliable snapshot datagrams.
//!
//! Join and leave may not be lost: losing a join leaves an invisible player,
//! losing a leave leaves a ghost. Each sender numbers those messages from 1
//! and keeps them until the peer acknowledges the highest contiguous number;
//! the receiver delivers only in order and remembers what it already showed.
//! The window is small on purpose — a peer that stops acknowledging is a peer
//! that should be disconnected, not buffered forever.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Unacknowledged events allowed in flight.
pub(crate) const WINDOW: u32 = 32;
/// How long an event waits before it is sent again.
pub(crate) const RETRY: Duration = Duration::from_millis(200);
/// Attempts before a peer counts as gone.
pub(crate) const MAX_ATTEMPTS: u8 = 25;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushError {
    WindowFull,
}

#[derive(Debug)]
struct Pending {
    bytes: Vec<u8>,
    due: Instant,
    attempts: u8,
}

/// Outgoing reliable events for one peer.
#[derive(Debug)]
pub(crate) struct Outbox {
    next: u32,
    pending: BTreeMap<u32, Pending>,
    window: u32,
    retry: Duration,
    max_attempts: u8,
    resent: u64,
}

impl Outbox {
    pub fn new() -> Self {
        Self::with_limits(WINDOW, RETRY, MAX_ATTEMPTS)
    }

    fn with_limits(window: u32, retry: Duration, max_attempts: u8) -> Self {
        Self {
            next: 1,
            pending: BTreeMap::new(),
            window,
            retry,
            max_attempts,
            resent: 0,
        }
    }

    /// Number the next event, encode it, and queue it. The closure receives
    /// the sequence number that must go into the frame.
    pub fn push(
        &mut self,
        now: Instant,
        encode: impl FnOnce(u32) -> Vec<u8>,
    ) -> Result<u32, PushError> {
        if self.pending.len() >= self.window as usize {
            return Err(PushError::WindowFull);
        }
        let seq = self.next;
        self.next = self.next.wrapping_add(1);
        let bytes = encode(seq);
        self.pending.insert(
            seq,
            Pending {
                bytes,
                due: now,
                attempts: 1,
            },
        );
        Ok(seq)
    }

    /// Frames that are due now. Returns sequence numbers that exhausted
    /// their attempts.
    pub fn due(&mut self, now: Instant, out: &mut Vec<Vec<u8>>) -> Vec<u32> {
        let mut expired = Vec::new();
        let mut outgoing = Vec::new();
        for (&seq, pending) in &self.pending {
            if pending.due > now {
                continue;
            }
            if pending.attempts >= self.max_attempts {
                expired.push(seq);
                continue;
            }
            outgoing.push((seq, pending.bytes.clone(), pending.attempts > 1));
        }
        for (seq, bytes, retry) in outgoing {
            out.push(bytes);
            if retry {
                self.resent += 1;
            }
            if let Some(pending) = self.pending.get_mut(&seq) {
                pending.attempts += 1;
                pending.due = now + self.retry;
            }
        }
        for seq in &expired {
            self.pending.remove(seq);
        }
        expired
    }

    /// The peer received every event up to and including `ack`.
    pub fn acknowledge(&mut self, ack: u32) {
        self.pending.retain(|&seq, _| !seq_at_or_before(seq, ack));
    }

    pub fn reset(&mut self) {
        self.next = 1;
        self.pending.clear();
    }

    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    #[cfg(test)]
    pub fn resent(&self) -> u64 {
        self.resent
    }
}

/// Incoming reliable events for one peer. The payload is whatever the session
/// needs to replay when the gap before it closes.
#[derive(Debug)]
pub(crate) struct Inbox<T> {
    next: u32,
    window: u32,
    buffered: BTreeMap<u32, T>,
    duplicates: u64,
    far_ahead: u64,
}

impl<T> Inbox<T> {
    pub fn new() -> Self {
        Self::with_window(WINDOW)
    }

    fn with_window(window: u32) -> Self {
        Self {
            next: 1,
            window,
            buffered: BTreeMap::new(),
            duplicates: 0,
            far_ahead: 0,
        }
    }

    /// Accept a numbered value and return the values that became contiguous.
    pub fn accept(&mut self, seq: u32, value: T) -> Vec<T> {
        if seq == 0 {
            return Vec::new();
        }
        if seq_at_or_before(seq, self.next.wrapping_sub(1)) {
            self.duplicates += 1;
            return Vec::new();
        }
        if seq.wrapping_sub(self.next) >= self.window {
            self.far_ahead += 1;
            return Vec::new();
        }
        self.buffered.entry(seq).or_insert(value);
        let mut ready = Vec::new();
        while let Some(value) = self.buffered.remove(&self.next) {
            self.next = self.next.wrapping_add(1);
            ready.push(value);
        }
        ready
    }

    /// Highest contiguous sequence delivered, for the cumulative ack.
    pub fn ack(&self) -> u32 {
        self.next.wrapping_sub(1)
    }

    pub fn reset(&mut self) {
        self.next = 1;
        self.buffered.clear();
    }

    #[cfg(test)]
    pub fn duplicates(&self) -> u64 {
        self.duplicates
    }

    #[cfg(test)]
    pub fn far_ahead(&self) -> u64 {
        self.far_ahead
    }
}

/// Is `seq` at or before `ack` in the wrapping sequence space?
fn seq_at_or_before(seq: u32, ack: u32) -> bool {
    ack.wrapping_sub(seq) < 0x8000_0000
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(seq: u32) -> Vec<u8> {
        seq.to_le_bytes().to_vec()
    }

    fn seq_of(bytes: &[u8]) -> u32 {
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    #[test]
    fn delivers_reordered_events_in_order_and_ignores_duplicates() {
        let mut inbox: Inbox<Vec<u8>> = Inbox::new();
        assert_eq!(inbox.accept(2, frame(2)), Vec::<Vec<u8>>::new());
        assert_eq!(inbox.accept(1, frame(1)), vec![frame(1), frame(2)]);
        assert_eq!(inbox.accept(2, frame(2)), Vec::<Vec<u8>>::new());
        assert_eq!(inbox.ack(), 2);
        assert_eq!(inbox.duplicates(), 1);
        assert_eq!(inbox.accept(3, frame(3)), vec![frame(3)]);
    }

    #[test]
    fn refuses_a_gap_beyond_the_window() {
        let mut inbox: Inbox<Vec<u8>> = Inbox::with_window(4);
        assert_eq!(inbox.accept(5, frame(5)), Vec::<Vec<u8>>::new());
        assert_eq!(inbox.far_ahead(), 1);
        assert_eq!(inbox.ack(), 0);
    }

    #[test]
    fn resends_until_acknowledged_then_stops() {
        let start = Instant::now();
        let mut outbox = Outbox::with_limits(4, Duration::from_millis(10), 5);
        let seq = outbox.push(start, frame).unwrap();
        assert_eq!(seq, 1);
        let mut sent = Vec::new();
        assert_eq!(outbox.due(start, &mut sent), Vec::<u32>::new());
        assert_eq!(sent, vec![frame(1)]);
        sent.clear();
        assert_eq!(
            outbox.due(start + Duration::from_millis(9), &mut sent),
            Vec::<u32>::new()
        );
        assert!(sent.is_empty());
        assert_eq!(
            outbox.due(start + Duration::from_millis(10), &mut sent),
            Vec::<u32>::new()
        );
        assert_eq!(sent, vec![frame(1)]);
        outbox.acknowledge(1);
        assert_eq!(outbox.pending(), 0);
        sent.clear();
        outbox.due(start + Duration::from_secs(1), &mut sent);
        assert!(sent.is_empty());
    }

    #[test]
    fn expires_an_event_the_peer_never_acknowledges() {
        let start = Instant::now();
        let mut outbox = Outbox::with_limits(4, Duration::from_millis(1), 3);
        outbox.push(start, frame).unwrap();
        let mut sent = Vec::new();
        let mut expired = Vec::new();
        for step in 0..10 {
            expired = outbox.due(start + Duration::from_millis(step), &mut sent);
            if !expired.is_empty() {
                break;
            }
        }
        assert_eq!(expired, vec![1]);
        assert_eq!(outbox.pending(), 0);
    }

    #[test]
    fn a_full_window_refuses_more_events() {
        let now = Instant::now();
        let mut outbox = Outbox::with_limits(2, RETRY, MAX_ATTEMPTS);
        assert!(outbox.push(now, frame).is_ok());
        assert!(outbox.push(now, frame).is_ok());
        assert_eq!(outbox.push(now, frame), Err(PushError::WindowFull));
    }

    #[test]
    fn every_event_arrives_once_through_half_loss_and_reordering() {
        // A deterministic 50% loss link, exercised through the real outbox
        // and inbox, not a stub.
        let start = Instant::now();
        let mut outbox = Outbox::with_limits(32, Duration::from_millis(2), 100);
        let mut inbox: Inbox<Vec<u8>> = Inbox::with_window(32);
        let mut rng = 0x1234_5678u64;
        let mut random = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for seq in 1..=20 {
            outbox
                .push(start, |numbered| {
                    assert_eq!(numbered, seq);
                    frame(numbered)
                })
                .unwrap();
        }
        let mut delivered = Vec::new();
        for step in 0..2_000u32 {
            let now = start + Duration::from_millis(u64::from(step));
            let mut wire = Vec::new();
            outbox.due(now, &mut wire);
            for bytes in wire {
                if random() % 2 == 0 {
                    continue;
                }
                let seq = seq_of(&bytes);
                if random() % 4 == 0 {
                    for ready in inbox.accept(seq, bytes.clone()) {
                        delivered.push(seq_of(&ready));
                    }
                }
                for ready in inbox.accept(seq, bytes) {
                    delivered.push(seq_of(&ready));
                }
            }
            // Acknowledgements are sent on a timer, not only when something
            // new arrives: a lost ack must be replaced by the next one.
            if step.is_multiple_of(5) && random() % 2 == 0 {
                outbox.acknowledge(inbox.ack());
            }
            if delivered.len() == 20 {
                break;
            }
        }
        assert_eq!(delivered, (1..=20).collect::<Vec<_>>());
        assert!(
            inbox.duplicates() >= 1 || outbox.resent() >= 1,
            "the loss model did not exercise a duplicate"
        );
    }

    #[test]
    fn a_reset_starts_a_new_link_at_one() {
        let mut inbox: Inbox<Vec<u8>> = Inbox::new();
        inbox.accept(1, frame(1));
        inbox.accept(2, frame(2));
        inbox.reset();
        assert_eq!(inbox.ack(), 0);
        assert_eq!(inbox.accept(1, frame(1)), vec![frame(1)]);
    }
}
