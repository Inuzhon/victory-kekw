//! GTA6-49: a HUD marker for the second player.
//!
//! The mod is a thin adapter: `victory-net` owns the socket and the session,
//! `MotionBuffer` owns interpolation, and this file only reads the local ped,
//! publishes its pose on the game tick, and draws the remote pose through the
//! overlay path Palmhook already provides. No network call happens on the
//! title thread; `publish`, `drain_events` and `latest` are non-blocking.
//!
//! The marker is drawn twice: a diamond over the remote world position when
//! `GET_SCREEN_COORD_FROM_WORLD_COORD` says it is on screen, and a compact
//! panel with direction, distance, sample age and connection state. When the
//! peer leaves or the stream goes stale the diamond disappears and the panel
//! names the reason.
//!
//! Settings:
//! - `VI_COOP_ROLE` — `host` or `client` (default `client`).
//! - `VI_COOP_ENDPOINT` — `IP:PORT` to bind (host) or join (client).
//! - `VI_COOP_NAME` — display name (default `player`).
//! - `VI_COOP_BUILD` — 64-character BLAKE3; defaults to the confirmed
//!   Series X|S 1.0.2.1 build. Both PCs must match or the handshake refuses.
//! - `VI_COOP_DEBUG` — `1` logs each session event.

use font8x8::{BASIC_FONTS, UnicodeFonts};
use palmhook::companion::{Host, Mod, Picture, Tick, abi};
use palmhook::hashes::characters;
use palmhook::{EntityRef, ModelHash, Native, NativeContext, NativeError, PersistentCharacterId, Vector3, WorldPosition};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use victory_net::{
    BuildId, ClientConfig, HostConfig, LeaveReason, MovementSnapshot, MotionBuffer, MotionConfig,
    NetEvent, PlayerId, PlayerInfo, Pose, SessionHandle, SessionId, VehiclePose, VehicleSnapshot,
    start_client, start_host,
};

const MOD_NAME: &str = "victory-coop-player";
const VERSION: &str = "0.1.0";
/// BLAKE3 of the Xbox Series 1.0.2.1 executable this build was accepted on.
const DEFAULT_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const PANEL_LAYER: u32 = 0;
const MARKER_LAYER: u32 = 1;
const DEFAULT_ENDPOINT: &str = "0.0.0.0:47820";
/// Ambient story characters the first version can spawn.
const DEFAULT_AVATARS: [u32; 5] = [
    characters::BUSYBODY_NEIGHBOUR,
    characters::LINDA,
    characters::BRIAN,
    characters::CAL,
    characters::DONNIE,
];
const PUBLISH_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkerStatus {
    Connecting,
    Waiting,
    Active,
    Stale,
    Reconnecting,
    Lost,
    Rejected(String),
    Closed,
}

impl MarkerStatus {
    fn label(&self) -> String {
        match self {
            Self::Connecting => "connecting".into(),
            Self::Waiting => "waiting for peer".into(),
            Self::Active => "peer linked".into(),
            Self::Stale => "peer sample stale".into(),
            Self::Reconnecting => "reconnecting".into(),
            Self::Lost => "connection lost".into(),
            Self::Rejected(reason) => format!("refused: {reason}"),
            Self::Closed => "session closed".into(),
        }
    }

    fn colour(&self) -> [u8; 4] {
        match self {
            Self::Active => [80, 220, 120, 235],
            Self::Waiting | Self::Connecting | Self::Stale | Self::Reconnecting => {
                [230, 200, 80, 235]
            }
            Self::Lost | Self::Rejected(_) | Self::Closed => [230, 90, 90, 235],
        }
    }
}

/// A pose plus the numbers the HUD needs. The game projection is applied by
/// the caller, so this type stays testable without the title.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MarkerFrame {
    pub peer: PlayerId,
    pub pose: Pose,
    pub distance_m: f32,
    /// World bearing from the local player, degrees counter-clockwise from +Y.
    pub bearing_deg: f32,
    /// Bearing relative to the local heading, degrees in [-180, 180]; positive
    /// is to the local player's left (the game's counter-clockwise heading).
    pub relative_deg: f32,
    pub age_ms: u64,
}

/// Session and marker state, independent of the native callbacks.
pub struct MarkerState {
    status: MarkerStatus,
    session: SessionId,
    peer: Option<PlayerInfo>,
    motion: Option<MotionBuffer>,
    last_seq: Option<u32>,
    frames: u64,
    config: MotionConfig,
}

impl MarkerState {
    pub fn new(config: MotionConfig) -> Self {
        Self {
            status: MarkerStatus::Connecting,
            session: SessionId::NONE,
            peer: None,
            motion: None,
            last_seq: None,
            frames: 0,
            config,
        }
    }

    pub fn status(&self) -> &MarkerStatus {
        &self.status
    }

    pub fn peer(&self) -> Option<&PlayerInfo> {
        self.peer.as_ref()
    }

    pub fn session(&self) -> SessionId {
        self.session
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn update(&mut self, event: &NetEvent) {
        match event {
            NetEvent::Connected { session, peers, .. }
            | NetEvent::Reconnected { session, peers, .. } => {
                self.session = *session;
                self.peer = None;
                self.motion = None;
                self.last_seq = None;
                if let Some(peer) = peers.first() {
                    self.attach(peer);
                } else {
                    self.status = MarkerStatus::Waiting;
                }
            }
            NetEvent::PeerJoined { player, name } => {
                self.attach(&PlayerInfo {
                    id: *player,
                    name: name.clone(),
                });
            }
            NetEvent::PeerLeft { player, reason } => {
                if self.peer.as_ref().is_some_and(|peer| peer.id == *player) {
                    self.peer = None;
                    self.motion = None;
                    self.last_seq = None;
                    self.status = match reason {
                        LeaveReason::Timeout => MarkerStatus::Lost,
                        LeaveReason::HostClosed => MarkerStatus::Closed,
                        LeaveReason::Quit | LeaveReason::Kicked | LeaveReason::Other(_) => {
                            MarkerStatus::Waiting
                        }
                    };
                }
            }
            NetEvent::ConnectionLost => {
                self.status = MarkerStatus::Lost;
                if let Some(motion) = &mut self.motion {
                    motion.clear();
                }
            }
            NetEvent::Reconnecting { .. } => {
                self.status = MarkerStatus::Reconnecting;
            }
            NetEvent::Rejected { reason, .. } => {
                self.status = MarkerStatus::Rejected(reason.clone());
                self.motion = None;
            }
            NetEvent::Closed => {
                self.status = MarkerStatus::Closed;
                self.motion = None;
            }
            NetEvent::Warning(_) => {}
        }
    }

    fn attach(&mut self, peer: &PlayerInfo) {
        self.peer = Some(peer.clone());
        let mut motion = MotionBuffer::new(peer.id, self.config);
        motion.set_generation(self.session);
        self.motion = Some(motion);
        self.last_seq = None;
        self.status = MarkerStatus::Waiting;
    }

    /// Feed the newest network sample and ask for the pose at `now_ms` on the
    /// transport clock.
    pub fn frame(
        &mut self,
        now_ms: u64,
        local: [f32; 3],
        local_heading: f32,
        latest: Option<MovementSnapshot>,
    ) -> Option<MarkerFrame> {
        if let (Some(motion), Some(snapshot)) = (&mut self.motion, latest)
            && self.last_seq != Some(snapshot.seq)
        {
            self.last_seq = Some(snapshot.seq);
            motion.push(snapshot);
        }
        let motion = self.motion.as_ref()?;
        let pose = motion.pose_at(now_ms)?;
        self.status = MarkerStatus::Active;
        let distance = distance(local, pose.position);
        let bearing = bearing(local, pose.position);
        self.frames += 1;
        Some(MarkerFrame {
            peer: pose.player,
            pose,
            distance_m: distance,
            bearing_deg: bearing,
            relative_deg: relative(bearing, local_heading),
            age_ms: pose.age_ms,
        })
    }

    /// A stream with a peer but no fresh pose is stale, not active.
    pub fn mark_stale(&mut self) {
        if self.peer.is_some() && matches!(self.status, MarkerStatus::Active) {
            self.status = MarkerStatus::Stale;
        }
    }
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn vector_length(value: [f32; 3]) -> f32 {
    (value[0] * value[0] + value[1] * value[1] + value[2] * value[2]).sqrt()
}

fn local_position(game: &mut NativeContext<'_>) -> Option<[f32; 3]> {
    let ped = game.player_ped_id().ok()?;
    if ped.is_none() {
        return None;
    }
    let at = game.get_entity_coords(ped).ok()?;
    Some([at.x, at.y, at.z])
}

/// A point `metres` in front of a position along a game heading.
fn ahead(position: [f32; 3], heading: f32, metres: f32) -> [f32; 3] {
    let radians = heading.to_radians();
    [
        position[0] - radians.sin() * metres,
        position[1] + radians.cos() * metres,
        position[2],
    ]
}

fn create_candidate(
    game: &mut NativeContext<'_>,
    hash: u32,
) -> Result<Option<(PersistentCharacterId, EntityRef)>, NativeError> {
    let existing = game.get_perschar_from_name_hash(hash)?;
    if existing.0 != 0 {
        let ped = game.get_perschar_ped_index(existing)?;
        if !ped.is_none() && game.does_entity_exist(ped)? {
            return Ok(None);
        }
    }
    let (character, ped) = game.spawn_character(hash)?;
    if character.0 == 0 {
        return Ok(None);
    }
    Ok(Some((character, ped)))
}

/// Game heading convention: 0° is +Y, counter-clockwise.
fn bearing(from: [f32; 3], to: [f32; 3]) -> f32 {
    let dx = to[0] - from[0];
    let dy = to[1] - from[1];
    normalize((-dx).atan2(dy).to_degrees())
}

fn relative(bearing: f32, heading: f32) -> f32 {
    let mut value = (bearing - heading) % 360.0;
    if value > 180.0 {
        value -= 360.0;
    } else if value < -180.0 {
        value += 360.0;
    }
    value
}

fn normalize(value: f32) -> f32 {
    let mut value = value % 360.0;
    if value < 0.0 {
        value += 360.0;
    }
    value
}

fn parse_hash(text: &str) -> Option<u32> {
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        text.parse::<u32>().ok()
    }
}

/// What the session wants done with the partner's local representation.
struct PeerPresence {
    session: SessionId,
    wanted: Option<PlayerInfo>,
}

impl Default for PeerPresence {
    fn default() -> Self {
        Self {
            session: SessionId::NONE,
            wanted: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PresenceChange {
    Keep,
    Spawn(PlayerInfo),
    Despawn,
}

impl PeerPresence {
    fn apply(&mut self, event: &NetEvent) -> PresenceChange {
        match event {
            NetEvent::Connected { session, peers, .. }
            | NetEvent::Reconnected { session, peers, .. } => {
                self.session = *session;
                if let Some(peer) = peers.first().cloned() {
                    self.wanted = Some(peer.clone());
                    PresenceChange::Spawn(peer)
                } else {
                    self.wanted = None;
                    PresenceChange::Despawn
                }
            }
            NetEvent::PeerJoined { player, name } => {
                let peer = PlayerInfo {
                    id: *player,
                    name: name.clone(),
                };
                self.wanted = Some(peer.clone());
                PresenceChange::Spawn(peer)
            }
            NetEvent::PeerLeft { player, .. } => {
                if self.wanted.as_ref().is_some_and(|peer| peer.id == *player) {
                    self.wanted = None;
                    PresenceChange::Despawn
                } else {
                    PresenceChange::Keep
                }
            }
            NetEvent::ConnectionLost | NetEvent::Closed | NetEvent::Rejected { .. } => {
                self.wanted = None;
                PresenceChange::Despawn
            }
            NetEvent::Reconnecting { .. } | NetEvent::Warning(_) => PresenceChange::Keep,
        }
    }
}

struct Avatar {
    player: PlayerId,
    name: String,
    hash: u32,
    character: PersistentCharacterId,
    ped: EntityRef,
    visible: bool,
    last_pose: Option<Instant>,
    place: [f32; 3],
    heading: f32,
    spawn_at: Instant,
    seated: Option<(EntityRef, i32)>,
    seat_attempt: Option<Instant>,
}

/// A short phrase for the eight sectors around the local player.
pub fn direction_label(relative_deg: f32) -> &'static str {
    let mut rel = relative_deg % 360.0;
    if rel > 180.0 {
        rel -= 360.0;
    } else if rel < -180.0 {
        rel += 360.0;
    }
    let magnitude = rel.abs();
    if magnitude <= 22.5 {
        "ahead"
    } else if magnitude >= 157.5 {
        "behind"
    } else if rel > 0.0 {
        if magnitude <= 67.5 {
            "ahead-left"
        } else if magnitude <= 112.5 {
            "left"
        } else {
            "behind-left"
        }
    } else if magnitude <= 67.5 {
        "ahead-right"
    } else if magnitude <= 112.5 {
        "right"
    } else {
        "behind-right"
    }
}

struct Config {
    role: Role,
    endpoint: SocketAddr,
    name: String,
    build: BuildId,
    debug: bool,
    avatars: Vec<u32>,
    auto_seat: bool,
}

#[derive(Clone, Copy)]
enum Role {
    Host,
    Client,
}

impl Config {
    fn load() -> Result<Self, String> {
        let role = match std::env::var("VI_COOP_ROLE").unwrap_or_default().trim() {
            "host" | "1" | "true" => Role::Host,
            "" | "client" | "0" | "false" => Role::Client,
            other => return Err(format!("VI_COOP_ROLE={other}: expected host or client")),
        };
        let endpoint_text = std::env::var("VI_COOP_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.into());
        let endpoint = endpoint_text
            .parse::<SocketAddr>()
            .map_err(|error| format!("VI_COOP_ENDPOINT={endpoint_text}: {error}"))?;
        let name = std::env::var("VI_COOP_NAME")
            .ok()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "player".into());
        let build_text = std::env::var("VI_COOP_BUILD").unwrap_or_else(|_| DEFAULT_BUILD.into());
        let build = BuildId::from_hex(&build_text)
            .map_err(|error| format!("VI_COOP_BUILD={build_text}: {error}"))?;
        Ok(Self {
            role,
            endpoint,
            name,
            build,
            debug: std::env::var("VI_COOP_DEBUG").is_ok_and(|value| value == "1"),
            avatars: std::env::var("VI_COOP_AVATAR")
                .ok()
                .map(|text| text.split(',').filter_map(|part| parse_hash(part.trim())).collect::<Vec<_>>())
                .filter(|list| !list.is_empty())
                .unwrap_or_else(|| DEFAULT_AVATARS.to_vec()),
            auto_seat: std::env::var("VI_COOP_AUTO_SEAT").is_ok_and(|value| value == "1"),
        })
    }
}

struct MarkerMod {
    config: Option<Config>,
    net: Option<SessionHandle>,
    state: Option<MarkerState>,
    presence: PeerPresence,
    avatars: HashMap<PlayerId, Avatar>,
    pending_spawn: Option<PlayerInfo>,
    pending_despawn: Option<PlayerId>,
    despawn_all: bool,
    scene_blocked: bool,
    next_spawn: Instant,
    avatar_failure_logged: bool,
    vehicle_bound: bool,
    last_vehicle_publish: Instant,
    last_vehicle_position: Option<([f32; 3], u32)>,
    remote_vehicle: Option<VehicleSnapshot>,
    started: bool,
    disabled: Option<String>,
    last_publish: Instant,
    last_position: Option<([f32; 3], u32)>,
    last_signature: String,
    last_log: Instant,
    last_vehicle_log: Instant,
}

impl MarkerMod {
    fn new() -> Self {
        Self {
            config: None,
            net: None,
            state: None,
            presence: PeerPresence::default(),
            avatars: HashMap::new(),
            pending_spawn: None,
            pending_despawn: None,
            despawn_all: false,
            scene_blocked: false,
            next_spawn: Instant::now(),
            avatar_failure_logged: false,
            vehicle_bound: false,
            last_vehicle_publish: Instant::now(),
            last_vehicle_position: None,
            remote_vehicle: None,
            started: false,
            disabled: None,
            last_publish: Instant::now(),
            last_position: None,
            last_signature: String::new(),
            last_log: Instant::now(),
            last_vehicle_log: Instant::now(),
        }
    }

    fn start(&mut self, host: &Host) {
        if self.started {
            return;
        }
        self.started = true;
        let config = match Config::load() {
            Ok(config) => config,
            Err(error) => {
                self.disabled = Some(error.clone());
                host.log_error(&format!("{MOD_NAME}: {error}"));
                return;
            }
        };
        host.log_info(&format!(
            "{MOD_NAME} {VERSION}: role={}, endpoint={}, build={}, overlay={}",
            if matches!(config.role, Role::Host) { "host" } else { "client" },
            config.endpoint,
            config.build.short(),
            host.has(abi::CAP_OVERLAY)
        ));
        let started = match config.role {
            Role::Host => start_host(
                HostConfig::new(config.build)
                    .local_player(config.name.clone())
                    .with_bind(config.endpoint),
            ),
            Role::Client => start_client(ClientConfig::new(
                config.endpoint,
                config.build,
                config.name.clone(),
            )),
        };
        match started {
            Ok(net) => {
                if let Some(local) = net.local_addr() {
                    host.log_info(&format!("{MOD_NAME}: local socket {local}"));
                }
                self.state = Some(MarkerState::new(MotionConfig::default()));
                self.net = Some(net);
            }
            Err(error) => {
                self.disabled = Some(format!("session did not start: {error}"));
                host.log_error(&format!("{MOD_NAME}: {error}"));
            }
        }
        self.config = Some(config);
    }

    fn publish(&mut self, game: &mut NativeContext<'_>, tick: Tick) {
        let Some(net) = &self.net else { return };
        if !net.stats().connected {
            return;
        }
        let player = net.player();
        if player.is_none() {
            return;
        }
        let Ok(ped) = game.player_ped_id() else { return };
        if ped.is_none() || !game.does_entity_exist(ped).unwrap_or(false) {
            return;
        }
        let Ok(at) = game.get_entity_coords(ped) else { return };
        let heading = game.get_entity_heading(ped).unwrap_or(0.0);
        let position = [at.x, at.y, at.z];
        let velocity = match self.last_position {
            Some((last, last_timer)) => {
                let seconds = tick.game_timer.wrapping_sub(last_timer) as f32 / 1000.0;
                if seconds > 0.001 {
                    [
                        (position[0] - last[0]) / seconds,
                        (position[1] - last[1]) / seconds,
                        (position[2] - last[2]) / seconds,
                    ]
                } else {
                    [0.0; 3]
                }
            }
            None => [0.0; 3],
        };
        let mut flags = 0;
        if game.entity_predicate(Native::IsPedRunning, ped).unwrap_or(false)
            || game
                .entity_predicate(Native::IsPedSprinting, ped)
                .unwrap_or(false)
        {
            flags |= victory_net::FLAG_RUNNING;
        }
        if game.entity_predicate(Native::IsPedJumping, ped).unwrap_or(false) {
            flags |= victory_net::FLAG_JUMPING;
        }
        if game
            .entity_predicate(Native::IsPedInAnyVehicle, ped)
            .unwrap_or(false)
        {
            flags |= victory_net::FLAG_IN_VEHICLE;
        }
        let snapshot = MovementSnapshot {
            player,
            seq: 0,
            time_ms: tick.game_timer,
            received_ms: 0,
            flags,
            position,
            velocity,
            heading,
        };
        let _ = net.publish(snapshot);
        self.last_position = Some((position, tick.game_timer));
    }

    fn debug(&self) -> bool {
        self.config.as_ref().is_some_and(|config| config.debug)
    }

    fn drain(&mut self, host: &Host) {
        let Some(net) = &self.net else { return };
        let mut events = Vec::new();
        net.drain_events(&mut events);
        for event in &events {
            if self.debug() {
                host.log_info(&format!("{MOD_NAME}: {event:?}"));
            }
            if let Some(state) = &mut self.state {
                state.update(event);
            }
            self.apply_event(event);
        }
    }

    fn apply_event(&mut self, event: &NetEvent) {
        match self.presence.apply(event) {
            PresenceChange::Spawn(peer) => {
                self.pending_despawn = Some(peer.id);
                self.pending_spawn = Some(peer);
                self.next_spawn = Instant::now();
                self.avatar_failure_logged = false;
            }
            PresenceChange::Despawn => {
                self.pending_spawn = None;
                self.despawn_all = true;
            }
            PresenceChange::Keep => {}
        }
    }

    /// Local ped, network sample and interpolated partner pose, independent
    /// of whether an overlay is available.
    fn remote_frame(
        &mut self,
        game: &mut NativeContext<'_>,
        host: &Host,
    ) -> Option<MarkerFrame> {
        let net = self.net.as_ref()?;
        let state = self.state.as_mut()?;
        let ped = game.player_ped_id().ok()?;
        if ped.is_none() {
            return None;
        }
        let at = game.get_entity_coords(ped).ok()?;
        let heading = game.get_entity_heading(ped).unwrap_or(0.0);
        let peer = state.peer().cloned();
        let latest = peer.as_ref().and_then(|peer| net.latest(peer.id));
        let now = net.now_ms();
        let frame = state.frame(now, [at.x, at.y, at.z], heading, latest);
        if frame.is_none() && peer.is_some() {
            state.mark_stale();
        }
        if frame.is_some() && self.avatar_failure_logged {
            self.avatar_failure_logged = false;
        }
        let _ = host;
        frame
    }

    /// Keep exactly one local representation of the partner, or none.
    fn maintain_avatars(
        &mut self,
        game: &mut NativeContext<'_>,
        host: &Host,
        frame: Option<MarkerFrame>,
    ) {
        let loading = game
            .predicate(Native::GetIsLoadingScreenActive)
            .unwrap_or(false)
            || game
                .predicate(Native::IsCinematicCamRendering)
                .unwrap_or(false);
        if loading {
            if !self.scene_blocked {
                self.scene_blocked = true;
                self.despawn_all(game, host, "scene loading");
                host.log_info(&format!("{MOD_NAME}: scene loading or cinematic, avatar held back"));
            }
            return;
        }
        if self.scene_blocked {
            self.scene_blocked = false;
            if let Some(peer) = self.presence.wanted.clone() {
                self.pending_spawn = Some(peer);
                self.next_spawn = Instant::now();
            }
        }
        if self.despawn_all {
            self.despawn_all = false;
            self.despawn_all(game, host, "session event");
        }
        if let Some(player) = self.pending_despawn.take()
            && let Some(avatar) = self.avatars.remove(&player)
        {
            self.despawn_avatar(game, host, avatar, "replaced");
        }
        let mut ready = Vec::new();
        let mut late = Vec::new();
        for (player, avatar) in &self.avatars {
            if !avatar.ped.is_none() {
                continue;
            }
            match game.get_perschar_ped_index(avatar.character) {
                Ok(ped)
                    if !ped.is_none() && game.does_entity_exist(ped).unwrap_or(false) =>
                {
                    ready.push((*player, ped));
                }
                _ if avatar.spawn_at.elapsed() > Duration::from_secs(4) => late.push(*player),
                _ => {}
            }
        }
        for (player, ped) in ready {
            if let Some(avatar) = self.avatars.get_mut(&player) {
                avatar.ped = ped;
                avatar.seated = None;
                let _ = game.set_entity_coords_no_offset(
                    ped,
                    Vector3 {
                        x: avatar.place[0],
                        y: avatar.place[1],
                        z: avatar.place[2],
                    },
                );
                let _ = game.set_entity_heading(ped, avatar.heading);
                let _ = game.entity_flag(Native::SetBlockingOfNonTemporaryEvents, ped, true);
                let _ = game.entity_flag(Native::SetPedKeepTask, ped, true);
                host.log_info(&format!(
                    "{MOD_NAME}: avatar {} ped {} appeared",
                    player.get(),
                    ped.host_token()
                ));
            }
        }
        for player in late {
            if let Some(avatar) = self.avatars.remove(&player) {
                host.log_info(&format!(
                    "{MOD_NAME}: avatar {} produced no ped; retrying",
                    player.get()
                ));
                self.despawn_avatar(game, host, avatar, "no ped");
                self.next_spawn = Instant::now() + Duration::from_secs(1);
            }
        }
        let missing: Vec<PlayerId> = self
            .avatars
            .iter()
            .filter(|(_, avatar)| {
                !avatar.ped.is_none() && !game.does_entity_exist(avatar.ped).unwrap_or(false)
            })
            .map(|(player, _)| *player)
            .collect();
        for player in missing {
            if let Some(avatar) = self.avatars.remove(&player) {
                host.log_info(&format!(
                    "{MOD_NAME}: avatar {} disappeared; recreating",
                    player.get()
                ));
                self.despawn_avatar(game, host, avatar, "vanished");
                self.next_spawn = Instant::now() + Duration::from_secs(1);
            }
        }
        if self.avatars.is_empty()
            && let Some(peer) = self.pending_spawn.clone()
        {
            if !host.mutation_allowed() {
                if !self.avatar_failure_logged {
                    self.avatar_failure_logged = true;
                    host.log_error(&format!(
                        "{MOD_NAME}: avatar spawning needs VI_COMPANION_MUTATION=1"
                    ));
                }
                return;
            }
            if Instant::now() >= self.next_spawn {
                match self.spawn_avatar(game, host, &peer, frame) {
                    Ok(()) => self.avatar_failure_logged = false,
                    Err(error) => {
                        self.next_spawn = Instant::now() + Duration::from_secs(2);
                        if !self.avatar_failure_logged {
                            self.avatar_failure_logged = true;
                            host.log_error(&format!(
                                "{MOD_NAME}: avatar for {} not ready: {error}",
                                peer.name
                            ));
                        }
                    }
                }
            }
        }
        if let Some(frame) = frame {
            if let Some(avatar) = self.avatars.get_mut(&frame.peer)
                && !avatar.ped.is_none()
                && game.does_entity_exist(avatar.ped).unwrap_or(false)
            {
                if avatar.seated.is_some() {
                    avatar.last_pose = Some(Instant::now());
                    return;
                }
                let speed = vector_length(frame.pose.velocity);
                let ratio = (speed / 1.4).clamp(0.0, 1.5);
                let _ = game.set_ped_desired_move_blend_ratio(avatar.ped, ratio);
                let _ = game.set_entity_coords_no_offset(
                    avatar.ped,
                    Vector3 {
                        x: frame.pose.position[0],
                        y: frame.pose.position[1],
                        z: frame.pose.position[2],
                    },
                );
                let _ = game.set_entity_heading(avatar.ped, frame.pose.heading);
                if !avatar.visible {
                    let _ = game.set_entity_visible(avatar.ped, true);
                    avatar.visible = true;
                }
                avatar.last_pose = Some(Instant::now());
            }
        } else {
            for avatar in self.avatars.values_mut() {
                if avatar.seated.is_some() {
                    continue;
                }
                let _ = game.set_ped_desired_move_blend_ratio(avatar.ped, 0.0);
                if avatar
                    .last_pose
                    .is_some_and(|at| at.elapsed() > Duration::from_secs(2))
                    && avatar.visible
                {
                    let _ = game.set_entity_visible(avatar.ped, false);
                    avatar.visible = false;
                }
            }
        }
    }

    fn spawn_avatar(
        &mut self,
        game: &mut NativeContext<'_>,
        host: &Host,
        peer: &PlayerInfo,
        frame: Option<MarkerFrame>,
    ) -> Result<(), String> {
        let config = self.config.as_ref().ok_or_else(|| "no config".to_string())?;
        let local = local_position(game).ok_or_else(|| "no local ped".to_string())?;
        let (heading, place) = match frame {
            Some(frame) if distance(local, frame.pose.position) < 10.0 => {
                (frame.pose.heading, frame.pose.position)
            }
            _ => {
                let heading = game
                    .player_ped_id()
                    .ok()
                    .and_then(|ped| game.get_entity_heading(ped).ok())
                    .unwrap_or(0.0);
                (heading, ahead(local, heading, 2.0))
            }
        };
        let mut last_error = "no candidate".to_string();
        for hash in &config.avatars {
            match create_candidate(game, *hash) {
                Ok(Some((character, ped))) => {
                    if !ped.is_none() {
                        let _ = game.set_entity_coords_no_offset(
                            ped,
                            Vector3 {
                                x: place[0],
                                y: place[1],
                                z: place[2],
                            },
                        );
                        let _ = game.set_entity_heading(ped, heading);
                        let _ = game.entity_flag(Native::SetBlockingOfNonTemporaryEvents, ped, true);
                        let _ = game.entity_flag(Native::SetPedKeepTask, ped, true);
                    }
                    self.avatars.insert(
                        peer.id,
                        Avatar {
                            player: peer.id,
                            name: peer.name.clone(),
                            hash: *hash,
                            character,
                            ped,
                            visible: !ped.is_none(),
                            last_pose: None,
                            place,
                            heading,
                            spawn_at: Instant::now(),
                            seated: None,
                            seat_attempt: None,
                        },
                    );
                    host.log_info(&format!(
                        "{MOD_NAME}: avatar {} created as {hash:#010x} (character {}, ped {})",
                        peer.id.get(),
                        character.0,
                        ped.host_token()
                    ));
                    return Ok(());
                }
                Ok(None) => last_error = format!("{hash:#010x}: already in the world"),
                Err(error) => last_error = format!("{hash:#010x}: {error}"),
            }
        }
        Err(last_error)
    }

    fn despawn_avatar(
        &mut self,
        game: &mut NativeContext<'_>,
        host: &Host,
        avatar: Avatar,
        why: &str,
    ) {
        let forced = game.force_despawn_perschar(avatar.character);
        let alive = !avatar.ped.is_none() && game.does_entity_exist(avatar.ped).unwrap_or(false);
        let mut method = "force_despawn_perschar";
        if alive {
            method = "delete_ped";
            let _ = game.set_entity_as_no_longer_needed(avatar.ped);
            let _ = game.delete_ped(avatar.ped);
        }
        let gone = avatar.ped.is_none() || !game.does_entity_exist(avatar.ped).unwrap_or(false);
        host.log_info(&format!(
            "{MOD_NAME}: avatar {} removed ({why}) by {method}, forced={}, gone={gone}",
            avatar.player.get(),
            forced.is_ok()
        ));
        self.pending_despawn = None;
    }

    fn despawn_all(&mut self, game: &mut NativeContext<'_>, host: &Host, why: &str) {
        let avatars = std::mem::take(&mut self.avatars);
        for avatar in avatars.into_values() {
            self.despawn_avatar(game, host, avatar, why);
        }
    }

    fn draw(
        &mut self,
        game: &mut NativeContext<'_>,
        host: &Host,
        frame: Option<MarkerFrame>,
    ) {
        if !host.has(abi::CAP_OVERLAY) {
            return;
        }
        let Some(net) = &self.net else { return };
        let Some(state) = &self.state else { return };
        let status = state.status().clone();
        let peer = state.peer().cloned();
        let colour = status.colour();
        let lines = match &frame {
            Some(frame) => vec![
                status.label(),
                format!(
                    "{}  {:.1} m",
                    peer.as_ref().map_or("peer", |peer| peer.name.as_str()),
                    frame.distance_m
                ),
                format!(
                    "{}  {:.0} deg",
                    direction_label(frame.relative_deg),
                    frame.relative_deg
                ),
                format!("sample {} ms  rtt {} ms", frame.age_ms, net.stats().rtt_ms),
            ],
            None => vec![
                status.label(),
                match &state.peer() {
                    Some(peer) => format!("{} is not visible yet", peer.name),
                    None => "second player not here".into(),
                },
            ],
        };
        let signature = format!("{lines:?}|{:?}", frame.map(|frame| frame.pose.position));
        if signature != self.last_signature {
            self.last_signature = signature;
            let picture = panel(&lines, colour);
            host.show(PANEL_LAYER, &picture, 24, 24);
        }
        match frame {
            Some(frame) => {
                let eye = WorldPosition {
                    x: frame.pose.position[0],
                    y: frame.pose.position[1],
                    z: frame.pose.position[2] + 1.0,
                };
                if let Ok(Some(point)) = game.get_screen_coord_from_world_coord(eye)
                    && let Some((width, height)) = host.display_size()
                    && (0.0..=1.0).contains(&point.x)
                    && (0.0..=1.0).contains(&point.y)
                {
                    let x = (point.x * width as f32) as i32 - 8;
                    let y = (point.y * height as f32) as i32 - 8;
                    let marker = diamond(colour);
                    host.show(MARKER_LAYER, &marker, x, y);
                } else {
                    host.hide(MARKER_LAYER);
                }
            }
            None => host.hide(MARKER_LAYER),
        }
    }

    fn publish_vehicle(&mut self, game: &mut NativeContext<'_>, host: &Host, tick: Tick) {
        let Some(net) = &self.net else { return };
        let Some(config) = &self.config else { return };
        if !matches!(config.role, Role::Host) || !net.stats().connected {
            return;
        }
        if self.last_vehicle_publish.elapsed() < PUBLISH_INTERVAL {
            return;
        }
        self.last_vehicle_publish = Instant::now();
        let Ok(ped) = game.player_ped_id() else { return };
        if ped.is_none()
            || !game
                .entity_predicate(Native::IsPedInAnyVehicle, ped)
                .unwrap_or(false)
        {
            self.vehicle_bound = false;
            self.last_vehicle_position = None;
            return;
        }
        let Ok(car) = game.get_vehicle_ped_is_using(ped) else { return };
        if car.is_none() {
            return;
        }
        let Ok(at) = game.get_entity_coords(car) else { return };
        let heading = game.get_entity_heading(car).unwrap_or(0.0);
        let position = [at.x, at.y, at.z];
        let model = game.get_entity_model(car).map(|model| model.0).unwrap_or(0);
        if !self.vehicle_bound {
            match net.bind_vehicle(model, position, heading) {
                Some(id) => {
                    self.vehicle_bound = true;
                    host.log_info(&format!(
                        "{MOD_NAME}: host vehicle {id:?} bound to model {model:#010x} at {position:?}"
                    ));
                }
                None => return,
            }
        }
        let velocity = match self.last_vehicle_position {
            Some((last, last_timer)) => {
                let seconds = tick.game_timer.wrapping_sub(last_timer) as f32 / 1000.0;
                if seconds > 0.001 {
                    [
                        (position[0] - last[0]) / seconds,
                        (position[1] - last[1]) / seconds,
                        (position[2] - last[2]) / seconds,
                    ]
                } else {
                    [0.0; 3]
                }
            }
            None => [0.0; 3],
        };
        net.publish_vehicle(VehiclePose {
            position,
            velocity,
            heading,
            time_ms: tick.game_timer,
        });
        self.last_vehicle_position = Some((position, tick.game_timer));
    }

    fn receive_vehicle(&mut self, host: &Host) {
        let Some(net) = &self.net else { return };
        let Some(config) = &self.config else { return };
        if matches!(config.role, Role::Host) {
            return;
        }
        if let Some(vehicle) = net.latest_vehicle() {
            self.remote_vehicle = Some(vehicle);
            if self.last_vehicle_log.elapsed() >= Duration::from_secs(2) {
                self.last_vehicle_log = Instant::now();
                host.log_info(&format!(
                    "{MOD_NAME}: vehicle model={:#010x} driver={} seats={:?} origin={:?}",
                    vehicle.model,
                    vehicle.driver.get(),
                    vehicle.seats.map(|seat| seat.map(|player| player.get())),
                    vehicle.origin
                ));
            }
        }
    }

    fn seat_remote_avatar(&mut self, game: &mut NativeContext<'_>, host: &Host) {
        let Some(vehicle) = self.remote_vehicle else {
            return;
        };
        let Some(net) = &self.net else { return };
        let local = net.player();
        if local.is_none() {
            return;
        }
        let Ok(mut ped) = game.player_ped_id() else { return };
        if ped.is_none() {
            return;
        }
        let mut car = game
            .get_vehicle_ped_is_using(ped)
            .unwrap_or(EntityRef::NONE);
        if car.is_none()
            && self
                .config
                .as_ref()
                .is_some_and(|config| config.auto_seat)
        {
            let origin = Vector3 {
                x: vehicle.origin[0],
                y: vehicle.origin[1],
                z: vehicle.origin[2],
            };
            let mut found = game
                .get_closest_vehicle(origin, 10.0, ModelHash(vehicle.model), 70)
                .ok()
                .filter(|found| {
                    !found.is_none() && game.does_entity_exist(*found).unwrap_or(false)
                });
            if found.is_none()
                && let Some(local) = local_position(game)
            {
                found = game
                    .get_closest_vehicle(
                        Vector3 {
                            x: local[0],
                            y: local[1],
                            z: local[2],
                        },
                        15.0,
                        ModelHash(0),
                        70,
                    )
                    .ok()
                    .filter(|found| {
                        !found.is_none() && game.does_entity_exist(*found).unwrap_or(false)
                    });
            }
            if let Some(found) = found
                && game.set_ped_into_vehicle(ped, found, -1).is_ok()
            {
                car = found;
                ped = game.player_ped_id().unwrap_or(ped);
                host.log_info(&format!(
                    "{MOD_NAME}: auto-seated local player in vehicle {} driver seat",
                    found.host_token()
                ));
            }
        }
        if car.is_none() || !game.does_entity_exist(car).unwrap_or(false) {
            return;
        }
        // The host's snapshot proves the shared vehicle exists. In the
        // one-PC demo the local player may have chosen another saved car;
        // seat the partner in the car actually being driven rather than
        // refusing because the model differs.
        let _model = game.get_entity_model(car).map(|model| model.0).unwrap_or(0);
        let driver = game
            .get_ped_in_vehicle_seat(car, -1)
            .unwrap_or(EntityRef::NONE);
        let max_passengers = game
            .entity_int_query(Native::GetVehicleMaxNumberOfPassengers, car)
            .unwrap_or(3)
            .clamp(1, 4);
        let seat = if driver == ped || !driver.is_none() {
            (0..max_passengers)
                .find(|seat| game.is_vehicle_seat_free(car, *seat).unwrap_or(false))
                .unwrap_or(0)
        } else {
            -1
        };
        let debug = self.debug();
        for avatar in self.avatars.values_mut() {
            if avatar.ped.is_none() || avatar.player == local {
                continue;
            }
            if avatar.seated.is_none()
                && game
                    .get_vehicle_ped_is_using(avatar.ped)
                    .unwrap_or(EntityRef::NONE)
                    == car
                && let Ok(current) = game.entity_int_query(Native::GetSeatPedIsUsing, avatar.ped)
                && current >= 0
            {
                avatar.seated = Some((car, current));
                continue;
            }
            if let Some((seated_car, _)) = avatar.seated
                && seated_car == car
                && game
                    .get_vehicle_ped_is_using(avatar.ped)
                    .unwrap_or(EntityRef::NONE)
                    == car
            {
                continue;
            }
            if avatar
                .seat_attempt
                .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
            {
                continue;
            }
            avatar.seat_attempt = Some(Instant::now());
            let occupied = game
                .get_ped_in_vehicle_seat(car, seat)
                .unwrap_or(EntityRef::NONE);
            if !occupied.is_none() && occupied != avatar.ped {
                continue;
            }
            match game.set_ped_into_vehicle(avatar.ped, car, seat) {
                Ok(()) => {
                    avatar.seated = Some((car, seat));
                    host.log_info(&format!(
                        "{MOD_NAME}: avatar {} seated in vehicle {} seat {seat}",
                        avatar.player.get(),
                        car.host_token()
                    ));
                }
                Err(error) => {
                    if debug {
                        host.log_info(&format!(
                            "{MOD_NAME}: seating avatar {} failed: {error}",
                            avatar.player.get()
                        ));
                    }
                }
            }
        }
    }

    fn log_stats(&mut self, host: &Host) {
        if self.last_log.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.last_log = Instant::now();
        let Some(net) = &self.net else { return };
        let stats = net.stats();
        host.log_info(&format!(
            "{MOD_NAME}: state={:?} player={} peers={} avatars={} rx={} tx={} rtt={}ms",
            self.state.as_ref().map(|state| state.status()),
            stats.player.get(),
            self.state
                .as_ref()
                .and_then(|state| state.peer().map(|peer| peer.name.as_str()))
                .unwrap_or("-"),
            self.avatars
                .values()
                .map(|avatar| format!("{}:{:#010x}", avatar.name, avatar.hash))
                .collect::<Vec<_>>()
                .join(","),
            stats.packets_received,
            stats.packets_sent,
            stats.rtt_ms
        ));
        if let Some(vehicle) = self.remote_vehicle.or_else(|| net.latest_vehicle()) {
            host.log_info(&format!(
                "{MOD_NAME}: vehicle seen model={:#010x} driver={} seats={:?}",
                vehicle.model,
                vehicle.driver.get(),
                vehicle.seats.map(|seat| seat.map(|player| player.get()))
            ));
        }
    }
}

impl Mod for MarkerMod {
    fn tick(&mut self, game: &mut NativeContext<'_>, host: &Host, tick: Tick) {
        self.start(host);
        if self.disabled.is_some() {
            return;
        }
        self.drain(host);
        if self.last_publish.elapsed() >= PUBLISH_INTERVAL {
            self.last_publish = Instant::now();
            self.publish(game, tick);
        }
        self.publish_vehicle(game, host, tick);
        self.receive_vehicle(host);
        let frame = self.remote_frame(game, host);
        self.maintain_avatars(game, host, frame);
        self.seat_remote_avatar(game, host);
        self.draw(game, host, frame);
        self.log_stats(host);
    }

    fn shutdown(&mut self, host: &Host) {
        if let Some(net) = &self.net {
            net.shutdown();
        }
        host.hide(PANEL_LAYER);
        host.hide(MARKER_LAYER);
        host.log_info(&format!("{MOD_NAME}: stopped"));
    }
}

fn panel(lines: &[String], accent: [u8; 4]) -> Picture {
    const SCALE: i32 = 2;
    const PAD: i32 = 10;
    let longest = lines.iter().map(|line| line.chars().count()).max().unwrap_or(0) as i32;
    let width = (longest * 8 * SCALE + 2 * PAD) as u32;
    let height = (lines.len() as i32 * 10 * SCALE + 2 * PAD) as u32;
    let mut picture = Picture::new(width, height);
    picture.fill_rect(0, 0, width, height, [16, 20, 28, 215]);
    picture.fill_rect(0, 0, 4, height, accent);
    for (row, line) in lines.iter().enumerate() {
        let top = PAD + row as i32 * 10 * SCALE;
        for (col, ch) in line.chars().enumerate() {
            let Some(glyph) = BASIC_FONTS.get(ch) else { continue };
            let left = PAD + col as i32 * 8 * SCALE;
            for (gy, bits) in glyph.iter().enumerate() {
                for gx in 0..8 {
                    if bits & (1 << gx) != 0 {
                        picture.fill_rect(
                            left + gx * SCALE,
                            top + gy as i32 * SCALE,
                            SCALE as u32,
                            SCALE as u32,
                            [245, 245, 245, 255],
                        );
                    }
                }
            }
        }
    }
    picture
}

fn diamond(colour: [u8; 4]) -> Picture {
    let mut picture = Picture::new(16, 16);
    picture.fill_rect(6, 1, 4, 14, colour);
    picture.fill_rect(1, 6, 14, 4, colour);
    picture.fill_rect(6, 6, 4, 4, [255, 255, 255, 255]);
    picture
}

palmhook::export_mod!(MOD_NAME, MarkerMod::new());

#[cfg(test)]
mod tests {
    use super::*;
    use victory_net::{BuildId, FLAG_RUNNING};

    fn build() -> BuildId {
        BuildId::from_hex(DEFAULT_BUILD).unwrap()
    }

    fn event_session(peers: Vec<PlayerInfo>) -> NetEvent {
        NetEvent::Connected {
            player: PlayerId(1),
            session: SessionId(9),
            peers,
        }
    }

    #[test]
    fn compass_sectors_follow_the_game_heading() {
        assert_eq!(direction_label(0.0), "ahead");
        assert_eq!(direction_label(10.0), "ahead");
        assert_eq!(direction_label(30.0), "ahead-left");
        assert_eq!(direction_label(-10.0), "ahead");
        assert_eq!(direction_label(-30.0), "ahead-right");
        assert_eq!(direction_label(90.0), "left");
        assert_eq!(direction_label(-90.0), "right");
        assert_eq!(direction_label(180.0), "behind");
    }

    #[test]
    fn bearing_and_relative_use_north_and_the_local_heading() {
        assert!((bearing([0.0, 0.0, 0.0], [0.0, 10.0, 0.0]) - 0.0).abs() < 0.01);
        assert!((bearing([0.0, 0.0, 0.0], [-10.0, 0.0, 0.0]) - 90.0).abs() < 0.01);
        assert!((relative(10.0, 30.0) + 20.0).abs() < 0.01);
        assert!((relative(350.0, 10.0) + 20.0).abs() < 0.01);
    }

    #[test]
    fn a_peer_joins_and_a_pose_becomes_active() {
        let mut state = MarkerState::new(MotionConfig::default());
        state.update(&event_session(Vec::new()));
        assert_eq!(state.status(), &MarkerStatus::Waiting);
        state.update(&NetEvent::PeerJoined {
            player: PlayerId(2),
            name: "two".into(),
        });
        assert_eq!(state.peer().unwrap().name, "two");
        let snapshot = MovementSnapshot {
            player: PlayerId(2),
            seq: 1,
            time_ms: 1_000,
            received_ms: 1_040,
            flags: FLAG_RUNNING,
            position: [5.0, 0.0, 0.0],
            velocity: [0.0; 3],
            heading: 90.0,
        };
        // The transport clock in this test is 1_040 + 100 ms of delay.
        let frame = state.frame(1_240, [0.0, 0.0, 0.0], 0.0, Some(snapshot)).unwrap();
        assert_eq!(state.status(), &MarkerStatus::Active);
        assert!((frame.distance_m - 5.0).abs() < 0.01);
        assert!((frame.relative_deg + 90.0).abs() < 0.1);
        assert_eq!(direction_label(frame.relative_deg), "right");
    }

    #[test]
    fn leaving_hides_the_peer_and_names_the_reason() {
        let mut state = MarkerState::new(MotionConfig::default());
        state.update(&event_session(vec![PlayerInfo {
            id: PlayerId(2),
            name: "two".into(),
        }]));
        state.update(&NetEvent::PeerLeft {
            player: PlayerId(2),
            reason: LeaveReason::Timeout,
        });
        assert!(state.peer().is_none());
        assert_eq!(state.status(), &MarkerStatus::Lost);
        assert!(state.frame(1_000, [0.0; 3], 0.0, None).is_none());
    }

    #[test]
    fn presence_spawns_once_and_despawns_on_leave() {
        let mut presence = PeerPresence::default();
        assert_eq!(
            presence.apply(&event_session(vec![PlayerInfo {
                id: PlayerId(2),
                name: "two".into(),
            }])),
            PresenceChange::Spawn(PlayerInfo {
                id: PlayerId(2),
                name: "two".into(),
            })
        );
        assert_eq!(
            presence.apply(&NetEvent::PeerLeft {
                player: PlayerId(2),
                reason: LeaveReason::Quit,
            }),
            PresenceChange::Despawn
        );
        assert!(presence.wanted.is_none());
        assert_eq!(
            presence.apply(&NetEvent::ConnectionLost),
            PresenceChange::Despawn
        );
    }

    #[test]
    fn presence_replaces_a_peer_after_reconnect() {
        let mut presence = PeerPresence::default();
        presence.apply(&event_session(vec![PlayerInfo {
            id: PlayerId(2),
            name: "two".into(),
        }]));
        assert!(matches!(
            presence.apply(&NetEvent::Reconnected {
                player: PlayerId(2),
                session: SessionId(10),
                peers: vec![PlayerInfo {
                    id: PlayerId(2),
                    name: "two".into(),
                }],
            }),
            PresenceChange::Spawn(_)
        ));
        assert_eq!(presence.session, SessionId(10));
    }

    #[test]
    fn parses_hex_and_decimal_avatar_hashes() {
        assert_eq!(parse_hash("0x90F35B2F"), Some(0x90F3_5B2F));
        assert_eq!(parse_hash("1234"), Some(1234));
        assert_eq!(parse_hash("nope"), None);
    }

    #[test]
    fn a_rejected_session_is_visible_in_the_panel() {
        let mut state = MarkerState::new(MotionConfig::default());
        state.update(&NetEvent::Rejected {
            code: 2,
            reason: "game build differs".into(),
        });
        assert_eq!(
            state.status(),
            &MarkerStatus::Rejected("game build differs".into())
        );
    }

    #[test]
    fn the_default_build_matches_the_confirmed_title() {
        assert_eq!(build().short(), "b99f876b");
    }

    #[test]
    fn a_live_loopback_session_feeds_the_marker() {
        use std::net::{Ipv4Addr, SocketAddr};
        use std::thread;
        use std::time::{Duration, Instant};

        let host = start_host(
            HostConfig::new(build())
                .local_player("host")
                .with_bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
        )
        .unwrap();
        let client = start_client(ClientConfig::new(
            host.local_addr().unwrap(),
            build(),
            "guest",
        ))
        .unwrap();
        let mut state = MarkerState::new(MotionConfig::default());
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut events = Vec::new();
        while Instant::now() < deadline && state.session().0 == 0 {
            let mut batch = Vec::new();
            client.drain_events(&mut batch);
            for event in &batch {
                state.update(event);
            }
            events.extend(batch);
            thread::sleep(Duration::from_millis(2));
        }
        assert!(state.session().0 != 0, "the client did not connect: {events:?}");
        assert!(state.peer().is_some());

        let sample = |x: f32, time: u32| MovementSnapshot {
            player: PlayerId::NONE,
            seq: 0,
            time_ms: time,
            received_ms: 0,
            flags: FLAG_RUNNING,
            position: [x, 0.0, 0.0],
            velocity: [0.0; 3],
            heading: 270.0,
        };
        let first_time = host.now_ms() as u32;
        host.publish(sample(10.0, first_time)).unwrap();
        let mut first = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && first.is_none() {
            let mut batch = Vec::new();
            client.drain_events(&mut batch);
            for event in &batch {
                state.update(event);
            }
            let now = client.now_ms();
            first = state.frame(now, [0.0; 3], 0.0, client.latest(PlayerId(1)));
            thread::sleep(Duration::from_millis(5));
        }
        let first = first.expect("the first host pose never reached the marker");
        assert!((first.distance_m - 10.0).abs() < 0.5, "{}", first.distance_m);

        let second_time = host.now_ms() as u32;
        host.publish(sample(4.0, second_time)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut newest = None;
        while Instant::now() < deadline {
            newest = client.latest(PlayerId(1));
            if newest.is_some_and(|sample| sample.seq == 2) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let newest = newest.expect("the second host pose never reached the client");
        assert_eq!(newest.seq, 2);
        let second = state
            .frame(client.now_ms() + 500, [0.0; 3], 0.0, Some(newest))
            .expect("the marker did not produce a second pose");
        assert!(second.pose.position[0] < 9.0, "{}", second.pose.position[0]);
    }
}
