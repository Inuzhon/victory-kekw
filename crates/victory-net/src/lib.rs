//! A private two-player session for VIctory co-op.
//!
//! The title has no network mode of its own, so the mod owns the whole
//! conversation: a host on one PC accepts exactly one remote player, keeps
//! the session identity, and relays movement between the two game ticks.
//! Everything here runs without the game and is exercised by the unit and
//! loopback tests, which is what lets the native mod be a thin adapter.
//!
//! Why this shape:
//!
//! - **UDP, one background thread.** A game tick must never wait on a socket.
//!   Snapshots are datagrams that a newer one replaces, so a lost packet costs
//!   nothing; the reliable layer adds acknowledgement only to the events that
//!   must not vanish (join, leave, reconnect). TCP would couple the fate of a
//!   stale snapshot to the next join event and add a blocking accept path.
//! - **Fixed-layout frames, not a self-describing format.** The parser is the
//!   network boundary: every length is checked before it is used, every float
//!   must be finite and inside the world box, and a datagram never grows past
//!   [`MAX_DATAGRAM`]. A malformed packet can only cost its own bytes.
//! - **The session, not the connection, owns the identity.** A player who
//!   loses the link keeps a rejoin secret for the grace period, so returning
//!   does not allocate a second avatar or a second vehicle seat. The session
//!   generation invalidates late packets from an older host run.
//! - **Non-blocking queues at the consumer.** The native mod publishes the
//!   newest snapshot and drains events on the game tick; the transport thread
//!   only swaps state under short-lived mutexes.
//!
//! The first version deliberately stops at movement and session state. World
//! ownership, NPCs and vehicles build on the same identities in later cards.

mod build;
mod motion;
mod protocol;
mod reliability;
mod session;
mod snapshot;
mod vehicle;
mod vehicle_link;

pub use build::{BuildId, BuildIdError};
pub use motion::{MotionBuffer, MotionConfig, Pose, PushOutcome};
pub use protocol::{
    DEFAULT_PORT, FrameError, MAX_DATAGRAM, PROTOCOL_VERSION, PlayerId, PlayerInfo, Rejoin,
    SessionId,
};
pub use session::{
    ClientConfig, HostConfig, LeaveReason, NetEvent, NetStats, SessionHandle, SnapshotError,
    start_client, start_host,
};
pub use snapshot::{FLAG_IN_VEHICLE, FLAG_JUMPING, FLAG_RUNNING, MovementSnapshot, SnapshotStore, SnapshotUpdate};
pub use vehicle::{Seat, SeatDenied, VehicleAuthority, VehicleGrant, VehicleId, VehiclePose, VehicleSnapshot};
pub use vehicle_link::VehicleLink;

/// Largest number of players a private session admits, the host included.
pub const MAX_PLAYERS: usize = 8;
