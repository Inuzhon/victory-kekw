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
mod tests;
