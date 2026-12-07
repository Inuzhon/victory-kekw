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

mod marker;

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
mod tests;
