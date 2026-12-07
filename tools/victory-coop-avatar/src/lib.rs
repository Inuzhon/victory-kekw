//! GTA6-47: can a Palmhook mod create, drive and delete an independent avatar?
//!
//! The mod runs one bounded experiment and writes a JSONL receipt:
//!
//! 1. wait for the story protagonist and record a few seconds of its route;
//! 2. pick a story character that is not already in the world, create it and
//!    force-spawn its ped a couple of metres in front of the player;
//! 3. ask it to walk straight to a point for a few seconds, then replay the
//!    player's recorded route onto it with coordinates and headings;
//! 4. stop it, force-despawn it, verify the entity is gone, and fall back to
//!    `DELETE_PED` if the character system keeps it alive.
//!
//! The receipt is the evidence for the card. It records every native result,
//! the observed walking/speed predicates, the route and the exact cleanup
//! path, so a failure names the call that blocked it instead of "the avatar
//! did not work".
//!
//! Settings:
//! - `VI_COOP_PROBE_LOG` — JSONL receipt path (default under the victory home).
//! - `VI_COOP_PROBE_CHARACTER` — decimal or `0x` name hash to spawn first.
//! - `VI_COOP_PROBE_RECORD_MS`, `_REPLAY_MS`, `_WALK_MS`, `_SPAWN_MS`.
//! - `VI_COOP_PROBE_OFFSET` — metres in front of the player.
//!
//! Mutation is refused unless `VI_COMPANION_MUTATION=1`; the probe says so and
//! stops instead of pretending to spawn.

use palmhook::companion::{Host, Mod, Tick};
use palmhook::hashes::characters;
use palmhook::{
    EntityRef, Native, NativeContext, NativeError, PersistentCharacterId, Vector3, WorldPosition,
};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

mod avatar;

const VERSION: &str = "0.1.0";
const MOD_NAME: &str = "victory-coop-avatar";

/// Ambient story characters, least likely to be part of the current scene.
const DEFAULT_CANDIDATES: [u32; 5] = [
    characters::BUSYBODY_NEIGHBOUR,
    characters::LINDA,
    characters::BRIAN,
    characters::CAL,
    characters::DONNIE,
];

#[derive(Clone, Copy)]
struct Sample {
    position: [f32; 3],
    heading: f32,
    timer: u32,
}

#[derive(Clone, Debug)]
struct Config {
    record_ms: u32,
    walk_ms: u32,
    replay_ms: u32,
    stop_ms: u32,
    despawn_ms: u32,
    spawn_ms: u32,
    offset: f32,
    log: PathBuf,
    character: Option<u32>,
}

impl Config {
    fn load() -> Self {
        Self {
            record_ms: env_u32("VI_COOP_PROBE_RECORD_MS", 4_000, 500, 30_000),
            walk_ms: env_u32("VI_COOP_PROBE_WALK_MS", 3_000, 500, 30_000),
            replay_ms: env_u32("VI_COOP_PROBE_REPLAY_MS", 5_000, 500, 30_000),
            stop_ms: env_u32("VI_COOP_PROBE_STOP_MS", 1_200, 200, 10_000),
            despawn_ms: env_u32("VI_COOP_PROBE_DESPAWN_MS", 2_000, 500, 30_000),
            spawn_ms: env_u32("VI_COOP_PROBE_SPAWN_MS", 3_000, 500, 30_000),
            offset: env_f32("VI_COOP_PROBE_OFFSET", 2.0, 0.0, 20.0),
            log: log_path(),
            character: std::env::var("VI_COOP_PROBE_CHARACTER")
                .ok()
                .and_then(|text| parse_hash(text.trim())),
        }
    }
}

fn env_u32(name: &str, default: u32, minimum: u32, maximum: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(default)
        .clamp(minimum, maximum)
}

fn env_f32(name: &str, default: f32, minimum: f32, maximum: f32) -> f32 {
    std::env::var(name)
        .ok()
        .and_then(|text| text.trim().parse::<f32>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(default)
        .clamp(minimum, maximum)
}

fn parse_hash(text: &str) -> Option<u32> {
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        text.parse::<u32>().ok()
    }
}

fn log_path() -> PathBuf {
    if let Ok(path) = std::env::var("VI_COOP_PROBE_LOG")
        && !path.trim().is_empty()
    {
        return PathBuf::from(path);
    }
    let root = std::env::var_os("VICTORY_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("victory")))
        .unwrap_or_else(std::env::temp_dir);
    root.join("mods").join("coop-avatar.jsonl")
}

/// Append-only JSONL writer on its own thread; the game tick never opens a file.
struct Receipt {
    tx: Option<Sender<String>>,
    join: Option<JoinHandle<()>>,
    path: PathBuf,
}

impl Receipt {
    fn open(path: PathBuf) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("creating {}: {error}", parent.display()))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| format!("opening {}: {error}", path.display()))?;
        let (tx, rx) = mpsc::channel::<String>();
        let join = thread::Builder::new()
            .name("coop-avatar-receipt".into())
            .spawn(move || {
                while let Ok(line) = rx.recv() {
                    if writeln!(file, "{line}").is_ok() {
                        let _ = file.flush();
                    }
                }
            })
            .map_err(|error| format!("starting the receipt thread: {error}"))?;
        Ok(Self {
            tx: Some(tx),
            join: Some(join),
            path,
        })
    }

    fn line(&self, line: String) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(line);
        }
    }

    fn close(&mut self) {
        self.tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Start,
    FindPlayer,
    Record,
    Spawn,
    Walk,
    Replay,
    Stop,
    Despawn,
    Done,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::FindPlayer => "find_player",
            Self::Record => "record",
            Self::Spawn => "spawn",
            Self::Walk => "walk",
            Self::Replay => "replay",
            Self::Stop => "stop",
            Self::Despawn => "despawn",
            Self::Done => "done",
        }
    }
}

struct AvatarProbe {
    config: Config,
    receipt: Option<Receipt>,
    phase: Phase,
    phase_started: u32,
    last_timer: u32,
    seq: u64,
    player: EntityRef,
    player_character: Option<u32>,
    route: Vec<Sample>,
    candidates: Vec<u32>,
    candidate: usize,
    character: Option<(u32, PersistentCharacterId)>,
    ped: EntityRef,
    spawn_already_existed: bool,
    walk_task_sent: bool,
    saw_walking: bool,
    saw_running: bool,
    max_speed: f32,
    replay_index: usize,
    replay_start_position: [f32; 3],
    despawn_method: &'static str,
    spawn_failures: Vec<String>,
    finished: bool,
}

impl AvatarProbe {

}

fn create_candidate(
    game: &mut NativeContext<'_>,
    hash: u32,
) -> Result<Option<(PersistentCharacterId, EntityRef)>, NativeError> {
    // A character already in the world is not an independent avatar; skip it
    // so the probe never mistakes a story NPC for its own creation.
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

fn vector(at: [f32; 3]) -> Vector3 {
    Vector3 {
        x: at[0],
        y: at[1],
        z: at[2],
    }
}

/// A point `metres` in front of a sample along its heading.
fn ahead(sample: Sample, metres: f32) -> [f32; 3] {
    let radians = sample.heading.to_radians();
    [
        sample.position[0] - radians.sin() * metres,
        sample.position[1] + radians.cos() * metres,
        sample.position[2],
    ]
}

fn synthetic_route(first: Sample) -> Vec<Sample> {
    // A square with four right turns, so the replay still exercises heading
    // changes and a stop when the story scene does not let the player walk.
    let mut route = Vec::new();
    let mut position = first.position;
    let mut heading = first.heading;
    for (turn, metres) in [(0.0, 6.0), (-90.0, 4.0), (-90.0, 6.0), (-90.0, 4.0)] {
        heading = (heading + turn).rem_euclid(360.0);
        let start = Sample {
            position,
            heading,
            timer: first.timer,
        };
        let end = ahead(start, metres);
        for step in 1..=8 {
            let t = step as f32 / 8.0;
            route.push(Sample {
                position: [
                    position[0] + (end[0] - position[0]) * t,
                    position[1] + (end[1] - position[1]) * t,
                    position[2] + (end[2] - position[2]) * t,
                ],
                heading,
                timer: first.timer + route.len() as u32 * 100,
            });
        }
        position = end;
    }
    route
}

fn route_distance(route: &[Sample]) -> f32 {
    route
        .windows(2)
        .map(|pair| distance(pair[0].position, pair[1].position))
        .sum()
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn position_json(at: WorldPosition) -> String {
    position_array_json([at.x, at.y, at.z])
}

fn position_array_json(at: [f32; 3]) -> String {
    format!("[{:.3},{:.3},{:.3}]", at[0], at[1], at[2])
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out
}

impl Mod for AvatarProbe {
    fn tick(&mut self, game: &mut NativeContext<'_>, host: &Host, tick: Tick) {
        if self.finished {
            return;
        }
        let timer = tick.game_timer;
        if self.phase == Phase::Start {
            self.start(host, timer);
        }
        // A paused or loading title still ticks here only on real frames.
        match self.phase {
            Phase::Start | Phase::Done => {}
            Phase::FindPlayer => self.find_player(game, host, timer),
            Phase::Record => self.record(game, host, timer),
            Phase::Spawn => self.spawn(game, host, timer),
            Phase::Walk => self.walk(game, host, timer),
            Phase::Replay => self.replay(game, host, timer),
            Phase::Stop => self.stop(game, host, timer),
            Phase::Despawn => self.despawn(game, host, timer),
        }
        if self.phase == Phase::Done && !self.finished {
            self.finished = true;
            self.event(host, timer, "done", "");
        }
    }

    fn shutdown(&mut self, host: &Host) {
        self.event(host, self.last_timer, "shutdown", "");
        if let Some(receipt) = &mut self.receipt {
            receipt.close();
        }
        host.log_info(&format!("{MOD_NAME}: stopped"));
    }
}

palmhook::export_mod!(MOD_NAME, AvatarProbe::new());

#[cfg(test)]
mod tests;
