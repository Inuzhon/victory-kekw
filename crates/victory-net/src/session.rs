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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl Inner {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(VecDeque::new()),
            outbound: Mutex::new(None),
            store: Mutex::new(SnapshotStore::new()),
            session: AtomicU64::new(0),
            local_addr: Mutex::new(None),
            rejoin: Mutex::new(None),
            stop: AtomicBool::new(false),
            settled: Mutex::new(()),
            wake: Condvar::new(),
            counters: Counters::default(),
            start: Instant::now(),
            host: AtomicBool::new(false),
            vehicle: Mutex::new(None),
            vehicle_out: Mutex::new(None),
        })
    }

    fn emit(&self, event: NetEvent) {
        let mut events = lock(&self.events);
        if events.len() >= EVENT_QUEUE_LIMIT {
            events.pop_front();
        }
        events.push_back(event);
    }

    fn warn(&self, text: impl Into<String>) {
        self.emit(NetEvent::Warning(text.into()));
    }

    fn set_connected(&self, player: PlayerId, session: SessionId, rejoin: Option<Rejoin>) {
        self.session.store(session.0, Ordering::Release);
        self.counters.player.store(player.0, Ordering::Release);
        self.counters.connected.store(true, Ordering::Release);
        *lock(&self.rejoin) = rejoin;
    }

    fn set_disconnected(&self) {
        self.counters.connected.store(false, Ordering::Release);
    }

    fn take_outbound(&self) -> Option<MovementSnapshot> {
        lock(&self.outbound).take()
    }

    fn take_vehicle_out(&self) -> Option<VehicleSnapshot> {
        lock(&self.vehicle_out).take()
    }

    fn assign_vehicle_passenger(&self, player: PlayerId) {
        let mut vehicles = lock(&self.vehicle);
        let Some(vehicle) = vehicles.as_mut() else {
            return;
        };
        if vehicle.driver == player {
            return;
        }
        if let Some(seat) = vehicle.seats.iter_mut().find(|seat| seat.is_none()) {
            *seat = Some(player);
        }
    }

    fn remove_vehicle_player(&self, player: PlayerId) {
        let mut vehicles = lock(&self.vehicle);
        let Some(vehicle) = vehicles.as_mut() else {
            return;
        };
        for seat in &mut vehicle.seats {
            if *seat == Some(player) {
                *seat = None;
            }
        }
    }

    fn publish(&self, mut snapshot: MovementSnapshot) -> Result<(), SnapshotError> {
        snapshot.validate()?;
        let player = PlayerId(self.counters.player.load(Ordering::Acquire));
        if snapshot.player.is_none() {
            if player.is_none() {
                return Err(SnapshotError::NotInSession);
            }
            snapshot.player = player;
        }
        *lock(&self.outbound) = Some(snapshot);
        self.wake.notify_one();
        Ok(())
    }

    fn wait(&self, timeout: Duration) {
        let guard = lock(&self.settled);
        let _ = self.wake.wait_timeout(guard, timeout);
    }

    /// Milliseconds on the transport's monotonic clock. This is the same
    /// clock `MovementSnapshot::received_ms` uses, so a `MotionBuffer` can be
    /// asked for a pose at `now_ms()`.
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}

/// A live session, host or client. Dropping it closes the socket and joins
/// the transport thread.
pub struct SessionHandle {
    inner: Arc<Inner>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl SessionHandle {
    /// The session generation, once the handshake completed.
    pub fn session(&self) -> SessionId {
        SessionId(self.inner.session.load(Ordering::Acquire))
    }

    /// The player id allocated to this endpoint.
    pub fn player(&self) -> PlayerId {
        PlayerId(self.inner.counters.player.load(Ordering::Acquire))
    }

    /// The local socket address.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        *lock(&self.inner.local_addr)
    }

    /// The token that lets this client return to its slot.
    pub fn rejoin(&self) -> Option<Rejoin> {
        *lock(&self.inner.rejoin)
    }

    /// Drain the queued events into `out`; returns how many moved.
    pub fn drain_events(&self, out: &mut Vec<NetEvent>) -> usize {
        let mut events = lock(&self.inner.events);
        let count = events.len();
        out.extend(events.drain(..));
        count
    }

    /// The newest sample for a player, including the local one on a host.
    pub fn latest(&self, player: PlayerId) -> Option<MovementSnapshot> {
        lock(&self.inner.store).latest(player)
    }

    /// Offer a sample. The transport assigns the sequence number when it
    /// sends; only the newest offer is kept.
    pub fn publish(&self, snapshot: MovementSnapshot) -> Result<(), SnapshotError> {
        self.inner.publish(snapshot)
    }

    /// The transport's monotonic milliseconds, matching `received_ms`.
    pub fn now_ms(&self) -> u64 {
        self.inner.now_ms()
    }

    /// Host only: create the one shared vehicle from the saved car's model and
    /// origin. The first free passenger seat is assigned when a peer joins.
    pub fn bind_vehicle(
        &self,
        model: u32,
        origin: [f32; 3],
        heading: f32,
    ) -> Option<VehicleId> {
        if !self.inner.host.load(Ordering::Acquire) || model == 0 {
            return None;
        }
        let player = PlayerId(self.inner.counters.player.load(Ordering::Acquire));
        if player.is_none() {
            return None;
        }
        let mut vehicle = lock(&self.inner.vehicle);
        if let Some(current) = *vehicle {
            return Some(current.id);
        }
        let id = VehicleId(1);
        *vehicle = Some(VehicleSnapshot {
            id,
            model,
            generation: 1,
            driver: player,
            seats: [None; 4],
            origin,
            origin_heading: heading,
            pose: VehiclePose {
                position: origin,
                velocity: [0.0; 3],
                heading,
                time_ms: 0,
            },
        });
        Some(id)
    }

    /// Host only: publish the driver's current vehicle pose.
    pub fn publish_vehicle(&self, pose: VehiclePose) {
        if !self.inner.host.load(Ordering::Acquire) {
            return;
        }
        let mut vehicle = lock(&self.inner.vehicle);
        let Some(current) = vehicle.as_mut() else {
            return;
        };
        current.pose = pose;
        current.pose.time_ms = pose.time_ms;
        *lock(&self.inner.vehicle_out) = Some(*current);
        self.inner.wake.notify_one();
    }

    /// The newest vehicle the host published or the client received.
    pub fn latest_vehicle(&self) -> Option<VehicleSnapshot> {
        *lock(&self.inner.vehicle)
    }

    pub fn stats(&self) -> NetStats {
        let counters = &self.inner.counters;
        NetStats {
            packets_received: counters.packets_received.load(Ordering::Relaxed),
            packets_sent: counters.packets_sent.load(Ordering::Relaxed),
            bytes_received: counters.bytes_received.load(Ordering::Relaxed),
            bytes_sent: counters.bytes_sent.load(Ordering::Relaxed),
            malformed: counters.malformed.load(Ordering::Relaxed),
            snapshots_received: counters.snapshots_received.load(Ordering::Relaxed),
            snapshots_sent: counters.snapshots_sent.load(Ordering::Relaxed),
            reliable_sent: counters.reliable_sent.load(Ordering::Relaxed),
            reliable_resent: counters.reliable_resent.load(Ordering::Relaxed),
            rtt_ms: counters.rtt_ms.load(Ordering::Relaxed) as u32,
            connected: counters.connected.load(Ordering::Acquire),
            player: PlayerId(counters.player.load(Ordering::Acquire)),
        }
    }

    /// Ask the transport to stop and wait for it. Safe to call twice.
    pub fn shutdown(&self) {
        self.inner.stop.store(true, Ordering::Release);
        self.inner.wake.notify_all();
        let handle = lock(&self.thread).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionHandle")
            .field("session", &self.session())
            .field("player", &self.player())
            .field("local_addr", &self.local_addr())
            .finish()
    }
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

impl Bucket {
    fn allow(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f32();
        self.tokens = (self.tokens + elapsed * 120.0).min(240.0);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

impl HostState {
    fn run(mut self, inner: Arc<Inner>) {
        let mut buffer = [0u8; 2048];
        while !inner.stop.load(Ordering::Acquire) {
            let now = Instant::now();
            loop {
                match self.socket.recv_from(&mut buffer) {
                    Ok((length, addr)) => {
                        inner
                            .counters
                            .packets_received
                            .fetch_add(1, Ordering::Relaxed);
                        inner
                            .counters
                            .bytes_received
                            .fetch_add(length as u64, Ordering::Relaxed);
                        if !self.allowed(addr, now) {
                            continue;
                        }
                        match Frame::decode(&buffer[..length]) {
                            Ok(frame) => self.receive(&inner, frame, addr, now),
                            Err(error) => {
                                inner.counters.malformed.fetch_add(1, Ordering::Relaxed);
                                self.warn_throttled(
                                    &inner,
                                    format!("host ignored a packet: {error}"),
                                    now,
                                );
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    // A closed peer can surface as an ICMP reset on a UDP
                    // socket; it says nothing about the listening socket.
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                        ) => {}
                    Err(error) => {
                        inner.warn(format!("host socket stopped: {error}"));
                        break;
                    }
                }
            }
            if let Some(snapshot) = inner.take_outbound() {
                self.send_local(&inner, snapshot);
            }
            if let Some(vehicle) = inner.take_vehicle_out() {
                self.send_vehicle(&inner, vehicle);
            }
            self.service(&inner, now);
            inner.wait(Duration::from_millis(2));
        }
        self.close(&inner);
    }

    fn allowed(&mut self, addr: SocketAddr, now: Instant) -> bool {
        if now.saturating_duration_since(self.last_prune) > Duration::from_secs(5) {
            self.last_prune = now;
            self.rate
                .retain(|_, bucket| now.saturating_duration_since(bucket.last) < Duration::from_secs(10));
        }
        self.rate
            .entry(addr)
            .or_insert_with(|| Bucket {
                tokens: 120.0,
                last: now,
            })
            .allow(now)
    }

    fn warn_throttled(&mut self, inner: &Inner, text: String, now: Instant) {
        if self
            .last_warning
            .is_none_or(|at| now.saturating_duration_since(at) > Duration::from_secs(1))
        {
            self.last_warning = Some(now);
            inner.warn(text);
        }
    }

    fn receive(
        &mut self,
        inner: &Arc<Inner>,
        frame: Frame,
        addr: SocketAddr,
        now: Instant,
    ) {
        if matches!(frame.message, Message::Hello { .. }) {
            self.hello(inner, frame, addr, now);
            return;
        }
        if frame.generation != self.session {
            return; // a packet from an older host run
        }
        let Some(player_id) = self.by_addr.get(&addr).copied() else {
            return;
        };
        if !self
            .players
            .get(&player_id)
            .is_some_and(|peer| peer.connected)
        {
            return; // a late packet from a disconnected player
        }
        if frame.sender != player_id {
            return;
        }
        if let Some(peer) = self.players.get_mut(&player_id) {
            peer.last_seen = now;
        }
        match frame.message {
            Message::Snapshot {
                time_ms,
                flags,
                position,
                velocity,
                heading,
            } => {
                if frame.seq == 0 {
                    return;
                }
                let snapshot = MovementSnapshot {
                    player: player_id,
                    seq: frame.seq,
                    time_ms,
                    received_ms: inner.now_ms(),
                    flags,
                    position,
                    velocity,
                    heading,
                };
                let update = lock(&inner.store).insert(snapshot);
                if update == SnapshotUpdate::Newer {
                    inner
                        .counters
                        .snapshots_received
                        .fetch_add(1, Ordering::Relaxed);
                    self.relay(inner, player_id, &snapshot);
                }
            }
            Message::Ack { seq } => {
                if let Some(peer) = self.players.get_mut(&player_id) {
                    peer.outbox.acknowledge(seq);
                }
            }
            Message::Ping { nonce, time_ms } => {
                let pong = Frame {
                    generation: self.session,
                    sender: PlayerId::NONE,
                    seq: 0,
                    message: Message::Pong {
                        nonce,
                        host_ms: inner.now_ms() as u32,
                        client_ms: time_ms,
                    },
                };
                self.send(inner, addr, &pong);
            }
            Message::Bye { .. } => {
                self.disconnect(inner, player_id, leave::QUIT, now);
            }
            Message::Reject { .. }
            | Message::Welcome { .. }
            | Message::Join { .. }
            | Message::Leave { .. }
            | Message::Pong { .. }
            | Message::Vehicle { .. }
            | Message::Hello { .. } => {}
        }
    }

    fn hello(&mut self, inner: &Arc<Inner>, frame: Frame, addr: SocketAddr, now: Instant) {
        let Message::Hello { build, name, rejoin } = frame.message else {
            return;
        };
        if build != self.config.build {
            self.reject(
                inner,
                addr,
                reject::BUILD_MISMATCH,
                format!(
                    "game build {} does not match the host build {}",
                    build.short(),
                    self.config.build.short()
                ),
            );
            return;
        }
        let name = sanitize_name(&name, PlayerId(self.next_id));
        if let Some(existing) = self.by_addr.get(&addr).copied() {
            let Some(peer) = self.players.get(&existing) else {
                return;
            };
            if peer.connected {
                if rejoin.is_some_and(|token| token.secret == peer.secret) {
                    self.greet(inner, existing, addr, now);
                }
                return;
            }
            if rejoin.is_some_and(|token| {
                token.session == self.session
                    && token.player == existing
                    && token.secret == peer.secret
            }) {
                self.restore(inner, existing, addr, name, now);
            } else {
                self.reject(
                    inner,
                    addr,
                    reject::BAD_REQUEST,
                    "this address has a reserved slot; rejoin with its token".into(),
                );
            }
            return;
        }
        if let Some(token) = rejoin {
            if token.session != self.session {
                self.reject(
                    inner,
                    addr,
                    reject::SESSION_EXPIRED,
                    "the previous session has ended".into(),
                );
                return;
            }
            let Some(peer) = self.players.get(&token.player) else {
                self.reject(
                    inner,
                    addr,
                    reject::SESSION_EXPIRED,
                    "the reserved player slot has expired".into(),
                );
                return;
            };
            if peer.secret != token.secret {
                self.reject(
                    inner,
                    addr,
                    reject::BAD_REQUEST,
                    "the rejoin token does not match".into(),
                );
                return;
            }
            if peer.connected {
                self.reject(
                    inner,
                    addr,
                    reject::BAD_REQUEST,
                    "this player is already connected".into(),
                );
                return;
            }
            self.restore(inner, token.player, addr, name, now);
            return;
        }
        self.expire_slots(now);
        let connected = self.players.values().filter(|peer| peer.connected).count()
            + usize::from(self.local_player.is_some());
        if connected >= self.config.max_players {
            self.reject(
                inner,
                addr,
                reject::SESSION_FULL,
                "the session already has its two players".into(),
            );
            return;
        }
        let id = self.allocate_id();
        let secret = self.rng.next_u64();
        self.players.insert(
            id,
            Peer {
                id,
                name: name.clone(),
                secret,
                addr,
                connected: true,
                last_seen: now,
                disconnected_at: None,
                outbox: Outbox::new(),
            },
        );
        self.by_addr.insert(addr, id);
        inner.assign_vehicle_passenger(id);
        inner.emit(NetEvent::PeerJoined {
            player: id,
            name: name.clone(),
        });
        self.greet(inner, id, addr, now);
        let others: Vec<PlayerId> = self
            .players
            .values()
            .filter(|peer| peer.connected && peer.id != id)
            .map(|peer| peer.id)
            .collect();
        for other in others {
            self.queue_join(inner, other, id, &name);
        }
    }

    fn restore(&mut self, inner: &Arc<Inner>, id: PlayerId, addr: SocketAddr, name: String, now: Instant) {
        let old = self.players.get(&id).map(|peer| peer.addr);
        if let Some(old) = old {
            self.by_addr.remove(&old);
        }
        if let Some(peer) = self.players.get_mut(&id) {
            peer.addr = addr;
            peer.name = name.clone();
            peer.connected = true;
            peer.disconnected_at = None;
            peer.last_seen = now;
            peer.outbox.reset();
        }
        self.by_addr.insert(addr, id);
        inner.assign_vehicle_passenger(id);
        inner.emit(NetEvent::PeerJoined {
            player: id,
            name: name.clone(),
        });
        self.greet(inner, id, addr, now);
        let others: Vec<PlayerId> = self
            .players
            .values()
            .filter(|peer| peer.connected && peer.id != id)
            .map(|peer| peer.id)
            .collect();
        for other in others {
            self.queue_join(inner, other, id, &name);
        }
    }

    fn allocate_id(&mut self) -> PlayerId {
        loop {
            let id = PlayerId(self.next_id);
            self.next_id = self.next_id.wrapping_add(1).max(1);
            if id.is_none() {
                continue;
            }
            if self.players.contains_key(&id) || Some(id) == self.local_player {
                continue;
            }
            return id;
        }
    }

    fn greet(&mut self, inner: &Arc<Inner>, player: PlayerId, addr: SocketAddr, _now: Instant) {
        let Some(peer) = self.players.get(&player) else {
            return;
        };
        let mut peers = Vec::new();
        if let (Some(id), Some(name)) = (self.local_player, self.local_name.as_deref()) {
            peers.push(PlayerInfo {
                id,
                name: name.to_string(),
            });
        }
        for other in self.players.values() {
            if other.connected {
                peers.push(PlayerInfo {
                    id: other.id,
                    name: other.name.clone(),
                });
            }
        }
        let welcome = Frame {
            generation: self.session,
            sender: PlayerId::NONE,
            seq: 0,
            message: Message::Welcome {
                player,
                session: self.session,
                secret: peer.secret,
                peers,
            },
        };
        self.send(inner, addr, &welcome);
    }

    fn queue_join(&mut self, inner: &Arc<Inner>, to: PlayerId, about: PlayerId, name: &str) {
        let session = self.session;
        let Some(peer) = self.players.get_mut(&to) else {
            return;
        };
        let mut first = Vec::new();
        let encoded = |seq: u32| {
            let bytes = Frame {
                generation: session,
                sender: PlayerId::NONE,
                seq,
                message: Message::Join {
                    player: about,
                    name: name.to_string(),
                },
            }
            .encode()
            .unwrap_or_default();
            first = bytes.clone();
            bytes
        };
        match peer.outbox.push(Instant::now(), encoded) {
            Ok(_) => {
                inner.counters.reliable_sent.fetch_add(1, Ordering::Relaxed);
                let addr = peer.addr;
                self.send_raw(inner, addr, &first);
            }
            Err(PushError::WindowFull) => {
                inner.warn(format!(
                    "player {} is not acknowledging join events",
                    to.get()
                ));
            }
        }
    }

    fn queue_leave(&mut self, inner: &Arc<Inner>, to: PlayerId, about: PlayerId, reason: u8) {
        let session = self.session;
        let Some(peer) = self.players.get_mut(&to) else {
            return;
        };
        let mut first = Vec::new();
        let encoded = |seq: u32| {
            let bytes = Frame {
                generation: session,
                sender: PlayerId::NONE,
                seq,
                message: Message::Leave {
                    player: about,
                    reason,
                },
            }
            .encode()
            .unwrap_or_default();
            first = bytes.clone();
            bytes
        };
        if peer.outbox.push(Instant::now(), encoded).is_ok() {
            inner.counters.reliable_sent.fetch_add(1, Ordering::Relaxed);
            let addr = peer.addr;
            self.send_raw(inner, addr, &first);
        }
    }

    fn relay(&mut self, inner: &Arc<Inner>, from: PlayerId, snapshot: &MovementSnapshot) {
        let frame = Frame {
            generation: self.session,
            sender: from,
            seq: snapshot.seq,
            message: Message::Snapshot {
                time_ms: snapshot.time_ms,
                flags: snapshot.flags,
                position: snapshot.position,
                velocity: snapshot.velocity,
                heading: snapshot.heading,
            },
        };
        for (id, peer) in &self.players {
            if *id != from && peer.connected {
                self.send(inner, peer.addr, &frame);
            }
        }
    }

    fn send_vehicle(&mut self, inner: &Arc<Inner>, vehicle: VehicleSnapshot) {
        let frame = Frame {
            generation: self.session,
            sender: PlayerId::NONE,
            seq: 0,
            message: Message::Vehicle {
                vehicle: vehicle.id.0,
                model: vehicle.model,
                generation: vehicle.generation,
                driver: vehicle.driver,
                seats: vehicle.seats,
                origin: vehicle.origin,
                origin_heading: vehicle.origin_heading,
                position: vehicle.pose.position,
                velocity: vehicle.pose.velocity,
                heading: vehicle.pose.heading,
                time_ms: vehicle.pose.time_ms,
            },
        };
        for peer in self.players.values() {
            if peer.connected {
                self.send(inner, peer.addr, &frame);
            }
        }
    }

    fn send_local(
        &mut self,
        inner: &Arc<Inner>,
        snapshot: MovementSnapshot,
    ) {
        let Some(player) = self.local_player else {
            return;
        };
        self.snapshot_seq = self.snapshot_seq.wrapping_add(1).max(1);
        let seq = self.snapshot_seq;
        let frame = Frame {
            generation: self.session,
            sender: player,
            seq,
            message: Message::Snapshot {
                time_ms: snapshot.time_ms,
                flags: snapshot.flags,
                position: snapshot.position,
                velocity: snapshot.velocity,
                heading: snapshot.heading,
            },
        };
        lock(&inner.store).insert(MovementSnapshot {
            player,
            seq,
            received_ms: inner.now_ms(),
            ..snapshot
        });
        for peer in self.players.values() {
            if peer.connected {
                self.send(inner, peer.addr, &frame);
            }
        }
        inner.counters.snapshots_sent.fetch_add(1, Ordering::Relaxed);
    }

    fn service(&mut self, inner: &Arc<Inner>, now: Instant) {
        let mut outgoing = Vec::new();
        let mut unresponsive = Vec::new();
        for peer in self.players.values_mut() {
            if !peer.connected {
                continue;
            }
            let mut frames = Vec::new();
            let expired = peer.outbox.due(now, &mut frames);
            if !expired.is_empty() {
                unresponsive.push(peer.id);
            }
            for bytes in frames {
                outgoing.push((peer.addr, bytes));
            }
        }
        for (addr, bytes) in outgoing {
            inner.counters.reliable_resent.fetch_add(1, Ordering::Relaxed);
            self.send_raw(inner, addr, &bytes);
        }
        for id in unresponsive {
            inner.warn(format!("player {} stopped acknowledging events", id.get()));
            self.disconnect(inner, id, leave::TIMEOUT, now);
        }
        let timeout = self.config.peer_timeout;
        let gone: Vec<PlayerId> = self
            .players
            .values()
            .filter(|peer| peer.connected && now.saturating_duration_since(peer.last_seen) >= timeout)
            .map(|peer| peer.id)
            .collect();
        for id in gone {
            self.disconnect(inner, id, leave::TIMEOUT, now);
        }
        self.expire_slots(now);
    }

    fn expire_slots(&mut self, now: Instant) {
        let grace = self.config.rejoin_grace;
        let expired: Vec<PlayerId> = self
            .players
            .values()
            .filter(|peer| {
                !peer.connected
                    && peer
                        .disconnected_at
                        .is_some_and(|at| now.saturating_duration_since(at) >= grace)
            })
            .map(|peer| peer.id)
            .collect();
        for id in expired {
            self.players.remove(&id);
            self.by_addr.retain(|_, mapped| *mapped != id);
        }
    }

    fn disconnect(&mut self, inner: &Arc<Inner>, player: PlayerId, reason: u8, now: Instant) {
        let Some(peer) = self.players.get_mut(&player) else {
            return;
        };
        if !peer.connected {
            return;
        }
        peer.connected = false;
        peer.disconnected_at = Some(now);
        inner.remove_vehicle_player(player);
        lock(&inner.store).remove(player);
        let targets: Vec<PlayerId> = self
            .players
            .values()
            .filter(|other| other.connected && other.id != player)
            .map(|other| other.id)
            .collect();
        for target in targets {
            self.queue_leave(inner, target, player, reason);
        }
        inner.emit(NetEvent::PeerLeft {
            player,
            reason: LeaveReason::from_wire(reason),
        });
    }

    fn reject(&mut self, inner: &Arc<Inner>, addr: SocketAddr, code: u8, reason: String) {
        let frame = Frame {
            generation: self.session,
            sender: PlayerId::NONE,
            seq: 0,
            message: Message::Reject { code, reason },
        };
        self.send(inner, addr, &frame);
    }

    fn send(&self, inner: &Arc<Inner>, addr: SocketAddr, frame: &Frame) {
        if let Ok(bytes) = frame.encode() {
            self.send_raw(inner, addr, &bytes);
        }
    }

    fn send_raw(&self, inner: &Arc<Inner>, addr: SocketAddr, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        match self.socket.send_to(bytes, addr) {
            Ok(written) => {
                inner
                    .counters
                    .packets_sent
                    .fetch_add(1, Ordering::Relaxed);
                inner
                    .counters
                    .bytes_sent
                    .fetch_add(written as u64, Ordering::Relaxed);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => inner.warn(format!("host could not send to {addr}: {error}")),
        }
    }

    fn close(&mut self, inner: &Arc<Inner>) {
        let peers: Vec<SocketAddr> = self
            .players
            .values()
            .filter(|peer| peer.connected)
            .map(|peer| peer.addr)
            .collect();
        let bye = Frame {
            generation: self.session,
            sender: PlayerId::NONE,
            seq: 0,
            message: Message::Bye {
                reason: leave::HOST_CLOSED,
            },
        };
        for addr in peers {
            for _ in 0..3 {
                self.send(inner, addr, &bye);
            }
        }
        inner.set_disconnected();
        inner.emit(NetEvent::Closed);
    }
}

fn new_session_id() -> SessionId {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mut rng = Rng::new(nanos ^ (u64::from(std::process::id()) << 32));
    SessionId(rng.next_u64().max(1))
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

impl ClientState {
    fn run(mut self, inner: Arc<Inner>) {
        let mut buffer = [0u8; 2048];
        let mut next_sample = Instant::now();
        while !inner.stop.load(Ordering::Acquire) {
            let now = Instant::now();
            loop {
                match self.socket.recv_from(&mut buffer) {
                    Ok((length, from)) => {
                        if from != self.config.host {
                            continue;
                        }
                        inner
                            .counters
                            .packets_received
                            .fetch_add(1, Ordering::Relaxed);
                        inner
                            .counters
                            .bytes_received
                            .fetch_add(length as u64, Ordering::Relaxed);
                        match Frame::decode(&buffer[..length]) {
                            Ok(frame) => self.receive(&inner, frame, now),
                            Err(error) => {
                                inner.counters.malformed.fetch_add(1, Ordering::Relaxed);
                                inner.warn(format!("client ignored a packet: {error}"));
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                        ) => {}
                    Err(error) => {
                        inner.warn(format!("client socket stopped: {error}"));
                        break;
                    }
                }
            }
            self.step(&inner, now);
            if matches!(self.phase, Phase::Done) {
                break;
            }
            if now >= next_sample {
                next_sample = now + SNAPSHOT_INTERVAL;
                if matches!(self.phase, Phase::Connected)
                    && let Some(snapshot) = inner.take_outbound()
                {
                    self.send_snapshot(&inner, snapshot);
                }
            }
            inner.wait(Duration::from_millis(2));
        }
        if matches!(self.phase, Phase::Connected) {
            let bye = Frame {
                generation: self.session,
                sender: self.player,
                seq: 0,
                message: Message::Bye {
                    reason: leave::QUIT,
                },
            };
            for _ in 0..3 {
                self.send(&inner, &bye);
            }
        }
        inner.set_disconnected();
        inner.emit(NetEvent::Closed);
    }

    fn step(&mut self, inner: &Arc<Inner>, now: Instant) {
        match self.phase {
            Phase::Connecting {
                attempt,
                next_hello,
            } => {
                if now >= next_hello {
                    self.hello(inner);
                    let attempt = attempt + 1;
                    if now.saturating_duration_since(self.last_rx) >= self.config.connect_timeout {
                        inner.emit(NetEvent::Rejected {
                            code: reject::SESSION_EXPIRED,
                            reason: format!(
                                "no answer from {} after {attempt} tries",
                                self.config.host
                            ),
                        });
                        self.phase = Phase::Done;
                        return;
                    }
                    self.phase = Phase::Connecting {
                        attempt,
                        next_hello: now + HELLO_INTERVAL,
                    };
                }
            }
            Phase::Connected => {
                if now >= self.next_ping {
                    let nonce = self.rng.next_u32();
                    self.ping_sent = Some((nonce, now));
                    self.next_ping = now + PING_INTERVAL;
                    let ping = Frame {
                        generation: self.session,
                        sender: self.player,
                        seq: 0,
                        message: Message::Ping {
                            nonce,
                            time_ms: inner.now_ms() as u32,
                        },
                    };
                    self.send(inner, &ping);
                }
                if now >= self.next_ack {
                    let ack = Frame {
                        generation: self.session,
                        sender: self.player,
                        seq: 0,
                        message: Message::Ack {
                            seq: self.inbox.ack(),
                        },
                    };
                    self.send(inner, &ack);
                    self.next_ack = now + ACK_INTERVAL;
                }
                if now.saturating_duration_since(self.last_rx) >= self.config.peer_timeout {
                    inner.emit(NetEvent::ConnectionLost);
                    inner.set_disconnected();
                    lock(&inner.store).clear();
                    self.known.clear();
                    self.inbox.reset();
                    self.phase = Phase::Lost {
                        attempt: 0,
                        next_hello: now,
                    };
                }
            }
            Phase::Lost {
                attempt,
                next_hello,
            } => {
                if now >= next_hello {
                    self.hello(inner);
                    let attempt = attempt + 1;
                    if attempt == 1 || attempt.is_multiple_of(10) {
                        inner.emit(NetEvent::Reconnecting { attempt });
                    }
                    self.phase = Phase::Lost {
                        attempt,
                        next_hello: now + reconnect_delay(attempt),
                    };
                }
            }
            Phase::Done => {}
        }
    }

    fn hello(&mut self, inner: &Arc<Inner>) {
        let hello = Frame {
            generation: self.session,
            sender: self.player,
            seq: 0,
            message: Message::Hello {
                build: self.config.build,
                name: self.config.name.clone(),
                rejoin: self.token,
            },
        };
        self.send(inner, &hello);
    }

    fn receive(&mut self, inner: &Arc<Inner>, frame: Frame, now: Instant) {
        match &frame.message {
            Message::Welcome {
                player,
                session,
                secret,
                peers,
            } => {
                let session = *session;
                let player = *player;
                let secret = *secret;
                if frame.generation != session || player.is_none() {
                    return;
                }
                if matches!(self.phase, Phase::Connected)
                    && self.session == session
                    && self.player == player
                {
                    self.last_rx = now;
                    return; // a duplicate Welcome from a retried Hello
                }
                let peers = peers.clone();
                self.last_rx = now;
                let reset = self.session != session || self.player != player;
                self.session = session;
                self.player = player;
                self.token = Some(Rejoin {
                    session,
                    player,
                    secret,
                });
                inner.set_connected(player, session, self.token);
                if reset {
                    lock(&inner.store).clear();
                    self.inbox.reset();
                }
                self.known.clear();
                let mut listed = Vec::new();
                for peer in peers {
                    if peer.id != player {
                        self.known.insert(peer.id, peer.name.clone());
                        listed.push(peer);
                    }
                }
                let event = if self.ever_connected {
                    NetEvent::Reconnected {
                        player,
                        session,
                        peers: listed,
                    }
                } else {
                    NetEvent::Connected {
                        player,
                        session,
                        peers: listed,
                    }
                };
                self.ever_connected = true;
                self.phase = Phase::Connected;
                self.next_ping = now;
                self.next_ack = now;
                inner.emit(event);
            }
            Message::Reject { code, reason } => {
                let lost = matches!(self.phase, Phase::Lost { .. });
                if lost && *code == reject::SESSION_FULL {
                    return; // the host has not freed the slot yet
                }
                if lost && *code == reject::SESSION_EXPIRED {
                    // Our reserved slot is gone; try as a new player.
                    self.token = None;
                    return;
                }
                inner.emit(NetEvent::Rejected {
                    code: *code,
                    reason: reason.clone(),
                });
                inner.set_disconnected();
                self.phase = Phase::Done;
            }
            Message::Join { .. } | Message::Leave { .. } => {
                if frame.generation != self.session {
                    return;
                }
                self.last_rx = now;
                let event = match &frame.message {
                    Message::Join { player, name } => ReliableEvent::Join {
                        player: *player,
                        name: name.clone(),
                    },
                    Message::Leave { player, reason } => ReliableEvent::Leave {
                        player: *player,
                        reason: *reason,
                    },
                    _ => return,
                };
                let ready = self.inbox.accept(frame.seq, event);
                for event in ready {
                    match event {
                        ReliableEvent::Join { player, name } => {
                            self.apply_join(inner, player, &name);
                        }
                        ReliableEvent::Leave { player, reason } => {
                            if player == self.player {
                                inner.emit(NetEvent::ConnectionLost);
                                inner.set_disconnected();
                                lock(&inner.store).clear();
                                self.phase = Phase::Lost {
                                    attempt: 0,
                                    next_hello: now,
                                };
                            } else {
                                self.known.remove(&player);
                                lock(&inner.store).remove(player);
                                inner.emit(NetEvent::PeerLeft {
                                    player,
                                    reason: LeaveReason::from_wire(reason),
                                });
                            }
                        }
                    }
                }
            }
            Message::Snapshot {
                time_ms,
                flags,
                position,
                velocity,
                heading,
            } => {
                if frame.generation != self.session || frame.sender == self.player || frame.seq == 0 {
                    return;
                }
                self.last_rx = now;
                let snapshot = MovementSnapshot {
                    player: frame.sender,
                    seq: frame.seq,
                    time_ms: *time_ms,
                    received_ms: inner.now_ms(),
                    flags: *flags,
                    position: *position,
                    velocity: *velocity,
                    heading: *heading,
                };
                if lock(&inner.store).insert(snapshot) == SnapshotUpdate::Newer {
                    inner
                        .counters
                        .snapshots_received
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            Message::Ping { nonce, time_ms } => {
                if frame.generation != self.session {
                    return;
                }
                self.last_rx = now;
                let pong = Frame {
                    generation: self.session,
                    sender: self.player,
                    seq: 0,
                    message: Message::Pong {
                        nonce: *nonce,
                        host_ms: *time_ms,
                        client_ms: inner.now_ms() as u32,
                    },
                };
                self.send(inner, &pong);
            }
            Message::Pong { nonce, .. } => {
                if let Some((sent, at)) = self.ping_sent
                    && sent == *nonce
                {
                    let rtt = now.saturating_duration_since(at).as_millis() as u64;
                    inner.counters.rtt_ms.store(rtt, Ordering::Relaxed);
                    self.ping_sent = None;
                }
            }
            Message::Bye { reason } => {
                if *reason == leave::HOST_CLOSED {
                    inner.emit(NetEvent::Closed);
                    self.phase = Phase::Done;
                } else {
                    inner.emit(NetEvent::ConnectionLost);
                    inner.set_disconnected();
                    lock(&inner.store).clear();
                    self.phase = Phase::Lost {
                        attempt: 0,
                        next_hello: now,
                    };
                }
            }
            Message::Vehicle {
                vehicle,
                model,
                generation,
                driver,
                seats,
                origin,
                origin_heading,
                position,
                velocity,
                heading,
                time_ms,
            } => {
                if frame.generation != self.session || !frame.sender.is_none() {
                    return;
                }
                *lock(&inner.vehicle) = Some(VehicleSnapshot {
                    id: VehicleId(*vehicle),
                    model: *model,
                    generation: *generation,
                    driver: *driver,
                    seats: *seats,
                    origin: *origin,
                    origin_heading: *origin_heading,
                    pose: VehiclePose {
                        position: *position,
                        velocity: *velocity,
                        heading: *heading,
                        time_ms: *time_ms,
                    },
                });
            }
            Message::Hello { .. } | Message::Ack { .. } => {}
        }
    }

    fn apply_join(&mut self, inner: &Arc<Inner>, player: PlayerId, name: &str) {
        if player == self.player {
            return;
        }
        let is_new = !self.known.contains_key(&player);
        self.known.insert(player, name.to_string());
        if is_new {
            inner.emit(NetEvent::PeerJoined {
                player,
                name: name.to_string(),
            });
        }
    }

    fn send_snapshot(&mut self, inner: &Arc<Inner>, mut snapshot: MovementSnapshot) {
        self.snapshot_seq = self.snapshot_seq.wrapping_add(1).max(1);
        snapshot.player = self.player;
        snapshot.seq = self.snapshot_seq;
        let frame = Frame {
            generation: self.session,
            sender: self.player,
            seq: self.snapshot_seq,
            message: Message::Snapshot {
                time_ms: snapshot.time_ms,
                flags: snapshot.flags,
                position: snapshot.position,
                velocity: snapshot.velocity,
                heading: snapshot.heading,
            },
        };
        self.send(inner, &frame);
        inner.counters.snapshots_sent.fetch_add(1, Ordering::Relaxed);
    }

    fn send(&self, inner: &Arc<Inner>, frame: &Frame) {
        if let Ok(bytes) = frame.encode() {
            match self.socket.send_to(&bytes, self.config.host) {
                Ok(written) => {
                    inner
                        .counters
                        .packets_sent
                        .fetch_add(1, Ordering::Relaxed);
                    inner
                        .counters
                        .bytes_sent
                        .fetch_add(written as u64, Ordering::Relaxed);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => inner.warn(format!("client could not send: {error}")),
            }
        }
    }
}

fn reconnect_delay(attempt: u32) -> Duration {
    let millis = 250u64.saturating_mul(1 << attempt.min(4));
    Duration::from_millis(millis.min(4_000))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::FLAG_RUNNING;
    use std::net::Ipv4Addr;

    const BUILD: [u8; 32] = [9; 32];

    fn build() -> BuildId {
        BuildId::from_bytes(BUILD)
    }

    fn loopback() -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
    }

    fn wait_for(
        handle: &SessionHandle,
        seen: &mut Vec<NetEvent>,
        mut predicate: impl FnMut(&NetEvent) -> bool,
        timeout: Duration,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            let mut events = Vec::new();
            handle.drain_events(&mut events);
            seen.extend(events);
            if seen.iter().any(&mut predicate) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "event did not arrive within {timeout:?}; saw {seen:?}"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn two_clients_meet_through_one_host() {
        let host = start_host(HostConfig {
            bind: loopback(),
            ..HostConfig::new(build())
        })
        .unwrap();
        let addr = host.local_addr().unwrap();
        let one = start_client(ClientConfig::new(addr, build(), "one")).unwrap();
        let two = start_client(ClientConfig::new(addr, build(), "two")).unwrap();
        let mut one_events = Vec::new();
        wait_for(
            &one,
            &mut one_events,
            |event| matches!(event, NetEvent::Connected { .. }),
            Duration::from_secs(2),
        );
        wait_for(
            &one,
            &mut one_events,
            |event| matches!(event, NetEvent::PeerJoined { name, .. } if name == "two"),
            Duration::from_secs(2),
        );
        assert!(
            one_events
                .iter()
                .any(|event| matches!(event, NetEvent::PeerJoined { name, .. } if name == "two"))
        );
        let mut two_events = Vec::new();
        wait_for(
            &two,
            &mut two_events,
            |event| matches!(event, NetEvent::Connected { .. }),
            Duration::from_secs(2),
        );
        assert!(two_events.iter().any(|event| matches!(
            event,
            NetEvent::Connected { peers, .. } if peers.iter().any(|peer| peer.name == "one")
        )));
        assert_eq!(one.player().get(), 1);
        assert_eq!(two.player().get(), 2);
        assert_eq!(one.session(), two.session());
    }

    #[test]
    fn the_host_can_play_without_a_second_socket() {
        let host = start_host(
            HostConfig::new(build())
                .local_player("host")
                .with_bind(loopback()),
        )
        .unwrap();
        assert_eq!(host.player().get(), 1);
        let client = start_client(ClientConfig::new(
            host.local_addr().unwrap(),
            build(),
            "guest",
        ))
        .unwrap();
        let mut client_events = Vec::new();
        wait_for(
            &client,
            &mut client_events,
            |event| matches!(event, NetEvent::Connected { .. }),
            Duration::from_secs(2),
        );
        let mut host_events = Vec::new();
        wait_for(
            &host,
            &mut host_events,
            |event| matches!(event, NetEvent::PeerJoined { .. }),
            Duration::from_secs(2),
        );
        assert!(host_events.iter().any(|event| matches!(
            event,
            NetEvent::PeerJoined { name, .. } if name == "guest"
        )));
        assert!(host.publish(MovementSnapshot {
            player: PlayerId::NONE,
            seq: 0,
            time_ms: 1,
            received_ms: 0,
            flags: FLAG_RUNNING,
            position: [1.0, 2.0, 3.0],
            velocity: [0.0; 3],
            heading: 10.0,
        }).is_ok());
    }

    #[test]
    fn relays_only_the_newest_snapshot() {
        let host = start_host(
            HostConfig::new(build())
                .local_player("host")
                .with_bind(loopback()),
        )
        .unwrap();
        let addr = host.local_addr().unwrap();
        let client = start_client(ClientConfig::new(addr, build(), "guest")).unwrap();
        let mut client_events = Vec::new();
        wait_for(
            &client,
            &mut client_events,
            |event| matches!(event, NetEvent::Connected { .. }),
            Duration::from_secs(2),
        );
        let sample = |x: f32| MovementSnapshot {
            player: PlayerId::NONE,
            seq: 0,
            time_ms: 100,
            received_ms: 0,
            flags: FLAG_RUNNING,
            position: [x, 0.0, 0.0],
            velocity: [1.0, 0.0, 0.0],
            heading: 90.0,
        };
        host.publish(sample(10.0)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(seen) = client.latest(PlayerId(1)) {
                assert_eq!(seen.position[0], 10.0);
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("the host sample did not reach the client");
    }

    #[test]
    fn refuses_a_different_build_with_a_readable_reason() {
        let host = start_host(HostConfig {
            bind: loopback(),
            ..HostConfig::new(build())
        })
        .unwrap();
        let mut other = [9u8; 32];
        other[0] = 8;
        let client = start_client(ClientConfig::new(
            host.local_addr().unwrap(),
            BuildId::from_bytes(other),
            "guest",
        ))
        .unwrap();
        let mut client_events = Vec::new();
        wait_for(
            &client,
            &mut client_events,
            |event| matches!(event, NetEvent::Rejected { .. }),
            Duration::from_secs(2),
        );
        assert!(client_events.iter().any(|event| matches!(
            event,
            NetEvent::Rejected { code, reason }
                if *code == reject::BUILD_MISMATCH && reason.contains("build")
        )));
    }

    #[test]
    fn a_disconnected_client_returns_to_the_same_slot() {
        let host = start_host(HostConfig {
            bind: loopback(),
            peer_timeout: Duration::from_millis(150),
            ..HostConfig::new(build())
        })
        .unwrap();
        let addr = host.local_addr().unwrap();
        let first = start_client(ClientConfig::new(addr, build(), "one")).unwrap();
        let mut first_events = Vec::new();
        wait_for(
            &first,
            &mut first_events,
            |event| matches!(event, NetEvent::Connected { .. }),
            Duration::from_secs(2),
        );
        let token = first.rejoin().unwrap();
        let second = start_client(ClientConfig::new(addr, build(), "two")).unwrap();
        let mut second_events = Vec::new();
        wait_for(
            &second,
            &mut second_events,
            |event| matches!(event, NetEvent::Connected { .. }),
            Duration::from_secs(2),
        );
        first.shutdown();
        wait_for(
            &second,
            &mut second_events,
            |event| matches!(event, NetEvent::PeerLeft { .. }),
            Duration::from_secs(2),
        );
        let returning = start_client(ClientConfig {
            rejoin: Some(token),
            ..ClientConfig::new(addr, build(), "one")
        })
        .unwrap();
        let mut returning_events = Vec::new();
        wait_for(
            &returning,
            &mut returning_events,
            |event| {
                matches!(
                    event,
                    NetEvent::Reconnected { player, .. } | NetEvent::Connected { player, .. }
                        if player.get() == 1
                )
            },
            Duration::from_secs(2),
        );
        assert!(returning_events.iter().any(|event| matches!(
            event,
            NetEvent::Reconnected { player, .. } | NetEvent::Connected { player, .. }
                if player.get() == 1
        )));
        assert_eq!(returning.rejoin().unwrap(), token);
    }

    #[test]
    fn ignores_truncated_and_unknown_packets_and_keeps_serving() {
        let host = start_host(HostConfig {
            bind: loopback(),
            ..HostConfig::new(build())
        })
        .unwrap();
        let addr = host.local_addr().unwrap();
        let raw = UdpSocket::bind(loopback()).unwrap();
        raw.send_to(b"garbage", addr).unwrap();
        raw.send_to(&[0x56, 0x4e, 0x45, 0x54], addr).unwrap();
        thread::sleep(Duration::from_millis(50));
        let client = start_client(ClientConfig::new(addr, build(), "guest")).unwrap();
        let mut client_events = Vec::new();
        wait_for(
            &client,
            &mut client_events,
            |event| matches!(event, NetEvent::Connected { .. }),
            Duration::from_secs(2),
        );
        assert!(host.stats().malformed >= 2);
        assert!(client.stats().connected);
    }

    #[test]
    fn refuses_a_nan_sample_before_it_reaches_the_wire() {
        let host = start_host(
            HostConfig::new(build())
                .local_player("host")
                .with_bind(loopback()),
        )
        .unwrap();
        let bad = MovementSnapshot {
            player: PlayerId::NONE,
            seq: 0,
            time_ms: 1,
            received_ms: 0,
            flags: 0,
            position: [f32::NAN, 0.0, 0.0],
            velocity: [0.0; 3],
            heading: 0.0,
        };
        assert_eq!(host.publish(bad), Err(SnapshotError::Position(0)));
    }

    #[test]
    fn a_host_vehicle_reaches_the_client_with_its_seat() {
        let host = start_host(
            HostConfig::new(build())
                .local_player("host")
                .with_bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
        )
        .unwrap();
        let vehicle = host
            .bind_vehicle(3098136493, [10.0, 20.0, 3.0], 45.0)
            .expect("the host did not bind a vehicle");
        assert_eq!(vehicle.0, 1);
        let client = start_client(ClientConfig::new(
            host.local_addr().unwrap(),
            build(),
            "guest",
        ))
        .unwrap();
        let mut events = Vec::new();
        wait_for(
            &client,
            &mut events,
            |event| matches!(event, NetEvent::Connected { .. }),
            Duration::from_secs(2),
        );
        let seat = host.latest_vehicle().expect("vehicle disappeared");
        assert_eq!(seat.driver, PlayerId(1));
        assert_eq!(seat.seats[0], Some(PlayerId(2)));
        host.publish_vehicle(VehiclePose {
            position: [11.0, 20.0, 3.0],
            velocity: [1.0, 0.0, 0.0],
            heading: 45.0,
            time_ms: 500,
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(received) = client.latest_vehicle() {
                assert_eq!(received.model, 3098136493);
                assert_eq!(received.driver, PlayerId(1));
                assert_eq!(received.seats[0], Some(PlayerId(2)));
                assert!((received.pose.position[0] - 11.0).abs() < 0.01);
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("the vehicle never reached the client");
    }

    #[test]
    fn a_client_cannot_create_the_host_vehicle() {
        let client = start_client(ClientConfig::new(
            "127.0.0.1:1".parse().unwrap(),
            build(),
            "guest",
        ))
        .unwrap();
        assert!(client.bind_vehicle(1, [0.0; 3], 0.0).is_none());
    }

    #[test]
    fn a_third_client_is_refused() {
        let host = start_host(HostConfig {
            bind: loopback(),
            ..HostConfig::new(build())
        })
        .unwrap();
        let addr = host.local_addr().unwrap();
        let one = start_client(ClientConfig::new(addr, build(), "one")).unwrap();
        let two = start_client(ClientConfig::new(addr, build(), "two")).unwrap();
        let mut one_events = Vec::new();
        let mut two_events = Vec::new();
        wait_for(
            &one,
            &mut one_events,
            |event| matches!(event, NetEvent::Connected { .. }),
            Duration::from_secs(2),
        );
        wait_for(
            &two,
            &mut two_events,
            |event| matches!(event, NetEvent::Connected { .. }),
            Duration::from_secs(2),
        );
        let three = start_client(ClientConfig::new(addr, build(), "three")).unwrap();
        let mut three_events = Vec::new();
        wait_for(
            &three,
            &mut three_events,
            |event| matches!(event, NetEvent::Rejected { .. }),
            Duration::from_secs(2),
        );
        assert!(three_events.iter().any(|event| matches!(
            event,
            NetEvent::Rejected { code, .. } if *code == reject::SESSION_FULL
        )));
    }
}
