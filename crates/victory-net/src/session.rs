//! The session: a host that owns identity and a client that can return.
//!
//! Both endpoints expose the same non-blocking handle. The transport thread
//! owns the socket, the reliable queues and the timers; the game thread only
//! publishes its newest sample and drains events. A lock is never held across
//! a socket call.

use crate::protocol::{Frame, Message, PlayerInfo, Rng, leave, reject, sanitize_name};
use crate::reliability::{Inbox, Outbox, PushError};
use crate::snapshot::{MovementSnapshot, SnapshotStore, SnapshotUpdate};
use crate::vehicle::{VehicleId, VehiclePose, VehicleSnapshot};
use crate::{
    BuildId, DEFAULT_PORT, MAX_PLAYERS, PlayerId, Rejoin, SessionId,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod start;
mod inner;
mod handle;
mod host;
mod client;

pub(crate) use start::*;

/// How long a silent peer keeps its slot before the host frees it.
pub const DEFAULT_PEER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a disconnected player may return with its rejoin secret.
pub const DEFAULT_REJOIN_GRACE: Duration = Duration::from_secs(60);
/// How often a movement sample is sent.
pub const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(50);
/// Handshake retry period.
pub const HELLO_INTERVAL: Duration = Duration::from_millis(250);
/// How long the first handshake is retried before it is reported.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Keepalive period.
pub const PING_INTERVAL: Duration = Duration::from_secs(1);
/// Acknowledgements go out even when the receiver has nothing new, because a
/// lost ack must not stall the sender.
pub const ACK_INTERVAL: Duration = Duration::from_millis(100);
/// Events a consumer may lag behind before the oldest is dropped.
const EVENT_QUEUE_LIMIT: usize = 1024;

/// The host's settings. It also plays when `local_player` is set.
#[derive(Clone, Debug)]
pub struct HostConfig {
    pub bind: SocketAddr,
    pub build: BuildId,
    pub max_players: usize,
    pub local_player: Option<String>,
    pub peer_timeout: Duration,
    pub rejoin_grace: Duration,
}

impl HostConfig {
    pub fn new(build: BuildId) -> Self {
        Self {
            bind: SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)),
            build,
            max_players: 2,
            local_player: None,
            peer_timeout: DEFAULT_PEER_TIMEOUT,
            rejoin_grace: DEFAULT_REJOIN_GRACE,
        }
    }

    pub fn local_player(mut self, name: impl Into<String>) -> Self {
        self.local_player = Some(name.into());
        self
    }

    pub fn with_bind(mut self, bind: impl Into<SocketAddr>) -> Self {
        self.bind = bind.into();
        self
    }
}

/// The client's settings.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    pub host: SocketAddr,
    pub build: BuildId,
    pub name: String,
    pub rejoin: Option<Rejoin>,
    pub connect_timeout: Duration,
    pub peer_timeout: Duration,
}

impl ClientConfig {
    pub fn new(host: SocketAddr, build: BuildId, name: impl Into<String>) -> Self {
        Self {
            host,
            build,
            name: name.into(),
            rejoin: None,
            connect_timeout: CONNECT_TIMEOUT,
            peer_timeout: DEFAULT_PEER_TIMEOUT,
        }
    }
}

/// A user-visible change. `drain_events` hands these to the game tick.
#[derive(Clone, Debug, PartialEq)]
pub enum NetEvent {
    Connected {
        player: PlayerId,
        session: SessionId,
        peers: Vec<PlayerInfo>,
    },
    Reconnected {
        player: PlayerId,
        session: SessionId,
        peers: Vec<PlayerInfo>,
    },
    PeerJoined {
        player: PlayerId,
        name: String,
    },
    PeerLeft {
        player: PlayerId,
        reason: LeaveReason,
    },
    ConnectionLost,
    Reconnecting {
        attempt: u32,
    },
    Rejected {
        code: u8,
        reason: String,
    },
    Warning(String),
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaveReason {
    Quit,
    Timeout,
    Kicked,
    HostClosed,
    Other(u8),
}

impl LeaveReason {
    fn from_wire(code: u8) -> Self {
        match code {
            leave::QUIT => Self::Quit,
            leave::TIMEOUT => Self::Timeout,
            leave::KICKED => Self::Kicked,
            leave::HOST_CLOSED => Self::HostClosed,
            other => Self::Other(other),
        }
    }
}

/// Counters a consumer may show in a diagnostic panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetStats {
    pub packets_received: u64,
    pub packets_sent: u64,
    pub bytes_received: u64,
    pub bytes_sent: u64,
    pub malformed: u64,
    pub snapshots_received: u64,
    pub snapshots_sent: u64,
    pub reliable_sent: u64,
    pub reliable_resent: u64,
    pub rtt_ms: u32,
    pub connected: bool,
    pub player: PlayerId,
}

#[derive(Default)]
struct Counters {
    packets_received: AtomicU64,
    packets_sent: AtomicU64,
    bytes_received: AtomicU64,
    bytes_sent: AtomicU64,
    malformed: AtomicU64,
    snapshots_received: AtomicU64,
    snapshots_sent: AtomicU64,
    reliable_sent: AtomicU64,
    reliable_resent: AtomicU64,
    rtt_ms: AtomicU64,
    connected: AtomicBool,
    player: AtomicU16,
}

struct Inner {
    events: Mutex<VecDeque<NetEvent>>,
    outbound: Mutex<Option<MovementSnapshot>>,
    store: Mutex<SnapshotStore>,
    session: AtomicU64,
    local_addr: Mutex<Option<SocketAddr>>,
    rejoin: Mutex<Option<Rejoin>>,
    stop: AtomicBool,
    settled: Mutex<()>,
    wake: Condvar,
    counters: Counters,
    start: Instant,
    host: AtomicBool,
    vehicle: Mutex<Option<VehicleSnapshot>>,
    vehicle_out: Mutex<Option<VehicleSnapshot>>,
}



/// A live session, host or client. Dropping it closes the socket and joins
/// the transport thread.
pub struct SessionHandle {
    inner: Arc<Inner>,
    thread: Mutex<Option<JoinHandle<()>>>,
}




/// Invalid outbound sample, refused before it reaches the socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotError {
    NotInSession,
    Position(u8),
    Velocity(u8),
    Heading,
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInSession => formatter.write_str("the session has no local player yet"),
            Self::Position(axis) => {
                write!(formatter, "position axis {axis} is not finite or is outside the world")
            }
            Self::Velocity(axis) => {
                write!(formatter, "velocity axis {axis} is not finite or is too large")
            }
            Self::Heading => formatter.write_str("heading is not finite"),
        }
    }
}

impl std::error::Error for SnapshotError {}

impl MovementSnapshot {
    /// Check the values before either sending or showing them.
    pub fn validate(&self) -> Result<(), SnapshotError> {
        for (axis, value) in self.position.iter().enumerate() {
            let limit = if axis == 2 { 5_000.0 } else { 20_000.0 };
            if !value.is_finite() || value.abs() > limit {
                return Err(SnapshotError::Position(axis as u8));
            }
        }
        for (axis, value) in self.velocity.iter().enumerate() {
            if !value.is_finite() || value.abs() > 1_000.0 {
                return Err(SnapshotError::Velocity(axis as u8));
            }
        }
        if !self.heading.is_finite() || self.heading.abs() > 100_000.0 {
            return Err(SnapshotError::Heading);
        }
        Ok(())
    }
}

/// Bind the host socket now, so the caller can print the real port, then run
/// the session on a background thread.
pub fn start_host(config: HostConfig) -> io::Result<SessionHandle> {
    let socket = UdpSocket::bind(config.bind)?;
    socket.set_nonblocking(true)?;
    let local = socket.local_addr()?;
    let inner = Inner::new();
    inner.host.store(true, Ordering::Release);
    *lock(&inner.local_addr) = Some(local);
    let session = new_session_id();
    inner.session.store(session.0, Ordering::Release);
    let max_players = config.max_players.clamp(2, MAX_PLAYERS);
    let local_name = config
        .local_player
        .as_deref()
        .map(|name| sanitize_name(name, PlayerId(1)));
    let local_player = local_name.is_some().then_some(PlayerId(1));
    if let Some(player) = local_player {
        inner.counters.player.store(player.0, Ordering::Release);
        inner.counters.connected.store(true, Ordering::Release);
        inner.emit(NetEvent::Connected {
            player,
            session,
            peers: Vec::new(),
        });
    }
    let state = HostState {
        config: HostConfig {
            max_players,
            ..config
        },
        socket,
        session,
        local_player,
        local_name,
        players: BTreeMap::new(),
        by_addr: HashMap::new(),
        next_id: if local_player.is_some() { 2 } else { 1 },
        snapshot_seq: 0,
        rng: Rng::new(session.0 ^ u64::from(std::process::id())),
        rate: HashMap::new(),
        last_prune: Instant::now(),
        last_warning: None,
    };
    let worker = Arc::clone(&inner);
    let thread = thread::Builder::new()
        .name("victory-net".into())
        .spawn(move || state.run(worker))
        .map_err(io::Error::other)?;
    Ok(SessionHandle {
        inner,
        thread: Mutex::new(Some(thread)),
    })
}

struct HostState {
    config: HostConfig,
    socket: UdpSocket,
    session: SessionId,
    local_player: Option<PlayerId>,
    local_name: Option<String>,
    players: BTreeMap<PlayerId, Peer>,
    by_addr: HashMap<SocketAddr, PlayerId>,
    next_id: u16,
    snapshot_seq: u32,
    rng: Rng,
    rate: HashMap<SocketAddr, Bucket>,
    last_prune: Instant,
    last_warning: Option<Instant>,
}

struct Peer {
    id: PlayerId,
    name: String,
    secret: u64,
    addr: SocketAddr,
    connected: bool,
    last_seen: Instant,
    disconnected_at: Option<Instant>,
    outbox: Outbox,
}

struct Bucket {
    tokens: f32,
    last: Instant,
}




/// Open the client socket now and start the handshake in the background.
pub fn start_client(config: ClientConfig) -> io::Result<SessionHandle> {
    let socket = UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], 0)))?;
    socket.set_nonblocking(true)?;
    let local = socket.local_addr()?;
    let inner = Inner::new();
    *lock(&inner.local_addr) = Some(local);
    let token = config.rejoin;
    let state = ClientState {
        config,
        socket,
        phase: Phase::Connecting {
            attempt: 0,
            next_hello: Instant::now(),
        },
        session: SessionId::NONE,
        player: PlayerId::NONE,
        token,
        known: HashMap::new(),
        inbox: Inbox::new(),
        last_rx: Instant::now(),
        next_ping: Instant::now(),
        ping_sent: None,
        next_ack: Instant::now(),
        snapshot_seq: 0,
        rng: Rng::new(u64::from(local.port()) ^ 0xA5A5_5A5A),
        ever_connected: false,
    };
    let worker = Arc::clone(&inner);
    let thread = thread::Builder::new()
        .name("victory-net".into())
        .spawn(move || state.run(worker))
        .map_err(io::Error::other)?;
    Ok(SessionHandle {
        inner,
        thread: Mutex::new(Some(thread)),
    })
}

enum Phase {
    Connecting {
        attempt: u32,
        next_hello: Instant,
    },
    Connected,
    Lost {
        attempt: u32,
        next_hello: Instant,
    },
    Done,
}

enum ReliableEvent {
    Join { player: PlayerId, name: String },
    Leave { player: PlayerId, reason: u8 },
}

struct ClientState {
    config: ClientConfig,
    socket: UdpSocket,
    phase: Phase,
    session: SessionId,
    player: PlayerId,
    token: Option<Rejoin>,
    known: HashMap<PlayerId, String>,
    inbox: Inbox<ReliableEvent>,
    last_rx: Instant,
    next_ping: Instant,
    ping_sent: Option<(u32, Instant)>,
    next_ack: Instant,
    snapshot_seq: u32,
    rng: Rng,
    ever_connected: bool,
}



#[cfg(test)]
mod tests;
