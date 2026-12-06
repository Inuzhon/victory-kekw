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
    fn new() -> Self {
        let config = Config::load();
        Self {
            candidates: config.character.map_or_else(
                || DEFAULT_CANDIDATES.to_vec(),
                |hash| {
                    let mut list = vec![hash];
                    list.extend(DEFAULT_CANDIDATES.iter().copied().filter(|other| *other != hash));
                    list
                },
            ),
            config,
            receipt: None,
            phase: Phase::Start,
            phase_started: 0,
            last_timer: 0,
            seq: 0,
            player: EntityRef::NONE,
            player_character: None,
            route: Vec::new(),
            candidate: 0,
            character: None,
            ped: EntityRef::NONE,
            spawn_already_existed: false,
            walk_task_sent: false,
            saw_walking: false,
            saw_running: false,
            max_speed: 0.0,
            replay_index: 0,
            replay_start_position: [0.0; 3],
            despawn_method: "none",
            spawn_failures: Vec::new(),
            finished: false,
        }
    }

    fn enter(&mut self, phase: Phase, timer: u32) {
        self.phase = phase;
        self.phase_started = timer;
    }

    fn elapsed(&self, timer: u32) -> u32 {
        timer.wrapping_sub(self.phase_started)
    }

    fn event(&mut self, host: &Host, timer: u32, kind: &str, fields: &str) {
        self.last_timer = timer;
        let escape = |text: &str| json_escape(text);
        let json = format!(
            "{{\"seq\":{},\"timer\":{},\"phase\":\"{}\",\"kind\":\"{}\",\"mod\":\"{}\",\"version\":\"{}\"{}}}",
            self.seq,
            timer,
            self.phase.name(),
            escape(kind),
            MOD_NAME,
            VERSION,
            if fields.is_empty() {
                String::new()
            } else {
                format!(",{fields}")
            }
        );
        self.seq += 1;
        if let Some(receipt) = &self.receipt {
            receipt.line(json.clone());
        }
        host.log_info(&format!("{MOD_NAME}: {json}"));
    }

    fn blocked(&mut self, host: &Host, timer: u32, code: &str, detail: &str) {
        self.event(
            host,
            timer,
            "blocked",
            &format!(
                "\"code\":\"{}\",\"detail\":\"{}\"",
                json_escape(code),
                json_escape(detail)
            ),
        );
        self.enter(Phase::Done, timer);
    }

    fn start(&mut self, host: &Host, timer: u32) {
        self.enter(Phase::FindPlayer, timer);
        let about = host.about();
        let fields = format!(
            "\"mutation\":{},\"verified_natives\":{},\"capabilities\":{},\"host\":\"{}\",\"host_version\":\"{}\"",
            host.mutation_allowed(),
            host.verified_natives(),
            about.map_or(0, |about| about.capabilities),
            json_escape(about.map_or("", |about| about.name.as_str())),
            json_escape(about.map_or("", |about| about.version.as_str())),
        );
        self.event(host, timer, "start", &fields);
        match Receipt::open(self.config.log.clone()) {
            Ok(receipt) => {
                self.event(
                    host,
                    timer,
                    "receipt",
                    &format!("\"path\":\"{}\"", json_escape(&receipt.path.display().to_string())),
                );
                self.receipt = Some(receipt);
            }
            Err(error) => {
                self.event(
                    host,
                    timer,
                    "receipt_failed",
                    &format!("\"detail\":\"{}\"", json_escape(&error)),
                );
            }
        }
        if !host.mutation_allowed() {
            self.blocked(
                host,
                timer,
                "mutation_disabled",
                "set VI_COMPANION_MUTATION=1 for the probe run",
            );
        }
    }

    fn find_player(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        if self.elapsed(timer) > 120_000 {
            self.blocked(host, timer, "no_player", "no protagonist appeared within 120 s");
            return;
        }
        if game.predicate(Native::GetIsLoadingScreenActive).unwrap_or(true) {
            return;
        }
        if game
            .predicate(Native::IsCinematicCamRendering)
            .unwrap_or(false)
        {
            return;
        }
        let ped = match game.player_ped_id() {
            Ok(ped) => ped,
            Err(error) => {
                self.event(
                    host,
                    timer,
                    "player_pending",
                    &format!("\"error\":\"{}\"", json_escape(&error.to_string())),
                );
                return;
            }
        };
        if ped.is_none() {
            return;
        }
        match game.does_entity_exist(ped) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                self.event(
                    host,
                    timer,
                    "player_pending",
                    &format!("\"error\":\"{}\"", json_escape(&error.to_string())),
                );
                return;
            }
        }
        self.player = ped;
        self.player_character = game
            .get_player_index()
            .and_then(|index| game.get_player_character_name_hash(index))
            .ok();
        let at = match game.get_entity_coords(ped) {
            Ok(at) if at.x.abs() > 1.0 || at.y.abs() > 1.0 => at,
            _ => return,
        };
        self.event(
            host,
            timer,
            "player",
            &format!(
                "\"ped\":{},\"character\":{},\"position\":{},\"loading\":{},\"cinematic\":{}",
                ped.host_token(),
                self.player_character
                    .map_or_else(|| "null".to_string(), |hash| hash.to_string()),
                position_json(at),
                game.predicate(Native::GetIsLoadingScreenActive).unwrap_or(false),
                game.predicate(Native::IsCinematicCamRendering).unwrap_or(false),
            ),
        );
        self.route.clear();
        self.enter(Phase::Record, timer);
    }

    fn record(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        if game.predicate(Native::GetIsLoadingScreenActive).unwrap_or(false) {
            return;
        }
        let at = match game.get_entity_coords(self.player) {
            Ok(at) => at,
            Err(error) => {
                self.event(
                    host,
                    timer,
                    "record_warning",
                    &format!("\"error\":\"{}\"", json_escape(&error.to_string())),
                );
                return;
            }
        };
        if at.x.abs() <= 1.0 && at.y.abs() <= 1.0 {
            return;
        }
        let heading = game.get_entity_heading(self.player).unwrap_or(0.0);
        if let Some(last) = self.route.last()
            && distance(last.position, [at.x, at.y, at.z]) > 100.0
        {
            self.event(
                host,
                timer,
                "route_reset",
                &format!("\"from\":{},\"to\":{}", position_array_json(last.position), position_json(at)),
            );
            self.route.clear();
        }
        self.route.push(Sample {
            position: [at.x, at.y, at.z],
            heading,
            timer,
        });
        if self.elapsed(timer) < self.config.record_ms {
            return;
        }
        if self.route.len() < 2 {
            self.blocked(host, timer, "empty_route", "the player produced fewer than two samples");
            return;
        }
        let mut distance = route_distance(&self.route);
        if distance < 1.0 {
            let first = self.route[0];
            self.route = synthetic_route(first);
            distance = route_distance(&self.route);
            self.event(
                host,
                timer,
                "route_synthetic",
                &format!(
                    "\"reason\":\"recorded player stood still\",\"samples\":{},\"distance_m\":{distance:.3}",
                    self.route.len()
                ),
            );
        }
        if distance > 1_000.0 {
            self.blocked(host, timer, "route_invalid", "the recorded route exceeds 1 km; the player likely loaded or teleported");
            return;
        }
        let first = self.route[0];
        let last = self.route[self.route.len() - 1];
        self.event(
            host,
            timer,
            "route",
            &format!(
                "\"samples\":{},\"distance_m\":{:.3},\"first\":{},\"last\":{},\"start_heading\":{:.3}",
                self.route.len(),
                distance,
                position_array_json(first.position),
                position_array_json(last.position),
                first.heading
            ),
        );
        self.enter(Phase::Spawn, timer);
    }

    fn spawn(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        if game.predicate(Native::GetIsLoadingScreenActive).unwrap_or(false) {
            return;
        }
        if let Some((hash, character)) = self.character {
            // ForceSpawnPerschar can return no ped for a few frames.
            let ped = game
                .get_perschar_ped_index(character)
                .unwrap_or(EntityRef::NONE);
            if !ped.is_none() && game.does_entity_exist(ped).unwrap_or(false) {
                self.ped = ped;
                let at = game.get_entity_coords(ped).ok();
                self.event(
                    host,
                    timer,
                    "spawned",
                    &format!(
                        "\"hash\":{},\"character\":{},\"ped\":{},\"already_existed\":{},\"position\":{}",
                        hash,
                        character.0,
                        ped.host_token(),
                        self.spawn_already_existed,
                        at.map_or_else(|| "null".to_string(), position_json),
                    ),
                );
                self.place_and_walk(game, host, timer);
                return;
            }
            if self.elapsed(timer) < self.config.spawn_ms {
                return;
            }
            self.spawn_failures.push(format!(
                "{hash:#010x}: no ped {} ms after creation",
                self.elapsed(timer)
            ));
            self.character = None;
            self.ped = EntityRef::NONE;
            self.enter(Phase::Spawn, timer);
        }
        if self.candidate >= self.candidates.len() {
            self.blocked(
                host,
                timer,
                "spawn_failed",
                &format!("no candidate spawned: {}", self.spawn_failures.join("; ")),
            );
            return;
        }
        let hash = self.candidates[self.candidate];
        self.candidate += 1;
        self.enter(Phase::Spawn, timer);
        match create_candidate(game, hash) {
            Ok(Some((character, ped))) => {
                self.character = Some((hash, character));
                self.ped = ped;
                self.event(
                    host,
                    timer,
                    "created",
                    &format!(
                        "\"hash\":{},\"character\":{},\"ped\":{}",
                        hash,
                        character.0,
                        ped.host_token()
                    ),
                );
                if !ped.is_none() {
                    // The next tick sees it through the same polling path.
                    self.enter(Phase::Spawn, timer);
                }
            }
            Ok(None) => {
                self.spawn_failures
                    .push(format!("{hash:#010x}: already in the world or no character"));
            }
            Err(error) => {
                self.spawn_failures.push(format!("{hash:#010x}: {error}"));
            }
        }
    }

    fn place_and_walk(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        let Some((_, character)) = self.character else {
            return;
        };
        let start = self.route[0];
        let target = ahead(start, self.config.offset.max(1.0));
        match game.set_entity_coords_no_offset(self.ped, vector(target)) {
            Ok(()) => {}
            Err(error) => {
                self.blocked(
                    host,
                    timer,
                    "place_failed",
                    &format!("SET_ENTITY_COORDS_NO_OFFSET: {error}"),
                );
                return;
            }
        }
        let heading = game.set_entity_heading(self.ped, start.heading);
        let blocking = game.entity_flag(Native::SetBlockingOfNonTemporaryEvents, self.ped, true);
        let keep = game.entity_flag(Native::SetPedKeepTask, self.ped, true);
        // A real task proves the ped accepts scripted AI, not only coordinates.
        let walk_target = ahead(start, self.config.offset.max(1.0) + 4.0);
        let task = game.task_go_straight_to_coord(self.ped, vector(walk_target), 1.0, 4_000);
        self.walk_task_sent = task.is_ok();
        self.event(
            host,
            timer,
            "placed",
            &format!(
                "\"character\":{},\"ped\":{},\"position\":{},\"heading_ok\":{},\"blocking_ok\":{},\"keep_ok\":{},\"task\":\"{}\"",
                character.0,
                self.ped.host_token(),
                position_array_json(target),
                heading.is_ok(),
                blocking.is_ok(),
                keep.is_ok(),
                json_escape(&match &task {
                    Ok(()) => "ok".to_string(),
                    Err(error) => error.to_string(),
                }),
            ),
        );
        self.saw_walking = false;
        self.saw_running = false;
        self.max_speed = 0.0;
        self.enter(Phase::Walk, timer);
    }

    fn walk(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        if game.predicate(Native::GetIsLoadingScreenActive).unwrap_or(false) {
            return;
        }
        if !self.entity_alive(game, host, timer, "walk") {
            self.retry_avatar(host, timer);
            return;
        }
        let walking = game
            .entity_predicate(Native::IsPedWalking, self.ped)
            .unwrap_or(false);
        let running = game
            .entity_predicate(Native::IsPedRunning, self.ped)
            .unwrap_or(false);
        let speed = game
            .entity_float_query(Native::GetEntitySpeed, self.ped)
            .unwrap_or(0.0);
        self.saw_walking |= walking;
        self.saw_running |= running;
        self.max_speed = self.max_speed.max(speed);
        if self.elapsed(timer) < self.config.walk_ms {
            return;
        }
        let at = game.get_entity_coords(self.ped).ok();
        let still = game
            .entity_predicate(Native::IsPedStill, self.ped)
            .unwrap_or(false);
        self.event(
            host,
            timer,
            "walk_result",
            &format!(
                "\"task_sent\":{},\"saw_walking\":{},\"saw_running\":{},\"max_speed\":{:.3},\"still\":{},\"position\":{}",
                self.walk_task_sent,
                self.saw_walking,
                self.saw_running,
                self.max_speed,
                still,
                at.map_or_else(|| "null".to_string(), position_json),
            ),
        );
        let _ = game.entity_command(Native::ClearPedTasks, self.ped);
        self.replay_index = 0;
        self.replay_start_position = at.map_or(self.route[0].position, |at| [at.x, at.y, at.z]);
        self.enter(Phase::Replay, timer);
    }

    fn replay(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        if game.predicate(Native::GetIsLoadingScreenActive).unwrap_or(false) {
            return;
        }
        if !self.entity_alive(game, host, timer, "replay") {
            self.retry_avatar(host, timer);
            return;
        }
        let index = self.replay_index.min(self.route.len() - 1);
        let sample = self.route[index];
        let target = ahead(sample, self.config.offset);
        if let Err(error) = game.set_entity_coords_no_offset(self.ped, vector(target)) {
            self.blocked(
                host,
                timer,
                "replay_failed",
                &format!("SET_ENTITY_COORDS_NO_OFFSET at sample {index}: {error}"),
            );
            return;
        }
        let _ = game.set_entity_heading(self.ped, sample.heading);
        self.replay_index += 1;
        if index.is_multiple_of(10) {
            let at = game.get_entity_coords(self.ped).ok();
            self.event(
                host,
                timer,
                "replay_sample",
                &format!(
                    "\"index\":{},\"of\":{},\"source_timer\":{},\"position\":{}",
                    index,
                    self.route.len(),
                    sample.timer,
                    at.map_or_else(|| "null".to_string(), position_json),
                ),
            );
        }
        if self.elapsed(timer) < self.config.replay_ms {
            return;
        }
        let at = game.get_entity_coords(self.ped).ok();
        self.event(
            host,
            timer,
            "replay_result",
            &format!(
                "\"applied\":{},\"start\":{},\"end\":{},\"distance_m\":{:.3}",
                self.replay_index.min(self.route.len()),
                position_array_json(self.replay_start_position),
                at.map_or_else(|| "null".to_string(), position_json),
                at.map_or(0.0, |at| distance(self.replay_start_position, [at.x, at.y, at.z])),
            ),
        );
        let _ = game.entity_command(Native::ClearPedTasks, self.ped);
        self.enter(Phase::Stop, timer);
    }

    fn stop(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        if game.predicate(Native::GetIsLoadingScreenActive).unwrap_or(false) {
            return;
        }
        if !self.entity_alive(game, host, timer, "stop") {
            self.retry_avatar(host, timer);
            return;
        }
        if self.elapsed(timer) < self.config.stop_ms {
            return;
        }
        let speed = game
            .entity_float_query(Native::GetEntitySpeed, self.ped)
            .unwrap_or(0.0);
        let still = game
            .entity_predicate(Native::IsPedStill, self.ped)
            .unwrap_or(false);
        self.event(
            host,
            timer,
            "stop_result",
            &format!("\"speed\":{speed:.3},\"still\":{still}"),
        );
        self.enter(Phase::Despawn, timer);
        self.despawn_attempt(game, host, timer);
    }

    fn despawn(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        let Some((_, character)) = self.character else {
            self.enter(Phase::Done, timer);
            return;
        };
        let exists = game.does_entity_exist(self.ped).unwrap_or(true);
        if !exists {
            self.event(
                host,
                timer,
                "despawned",
                &format!(
                    "\"method\":\"{}\",\"character\":{},\"ped\":{},\"elapsed_ms\":{}",
                    self.despawn_method,
                    character.0,
                    self.ped.host_token(),
                    self.elapsed(timer)
                ),
            );
            self.enter(Phase::Done, timer);
            return;
        }
        if self.elapsed(timer) < self.config.despawn_ms {
            return;
        }
        match self.despawn_method {
            "none" => unreachable!("despawn starts with force_despawn_perschar"),
            "force_despawn_perschar" => {
                self.despawn_method = "delete_ped";
                let unneeded = game.set_entity_as_no_longer_needed(self.ped);
                let deleted = game.delete_ped(self.ped);
                self.event(
                    host,
                    timer,
                    "despawn_fallback",
                    &format!(
                        "\"no_longer_needed\":{},\"delete\":\"{}\"",
                        unneeded.is_ok(),
                        json_escape(&match &deleted {
                            Ok(()) => "ok".to_string(),
                            Err(error) => error.to_string(),
                        })
                    ),
                );
                self.enter(Phase::Despawn, timer);
            }
            _ => {
                self.event(
                    host,
                    timer,
                    "despawn_stuck",
                    &format!(
                        "\"method\":\"{}\",\"character\":{},\"ped\":{},\"exists\":true",
                        self.despawn_method,
                        character.0,
                        self.ped.host_token()
                    ),
                );
                self.enter(Phase::Done, timer);
            }
        }
    }

    fn despawn_attempt(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        let Some((_, character)) = self.character else {
            self.enter(Phase::Done, timer);
            return;
        };
        self.despawn_method = "force_despawn_perschar";
        let result = game.force_despawn_perschar(character);
        self.event(
            host,
            timer,
            "despawn_call",
            &format!(
                "\"method\":\"force_despawn_perschar\",\"character\":{},\"result\":\"{}\"",
                character.0,
                json_escape(&match &result {
                    Ok(()) => "ok".to_string(),
                    Err(error) => error.to_string(),
                })
            ),
        );
        self.enter(Phase::Despawn, timer);
    }

    fn entity_alive(
        &mut self,
        game: &mut NativeContext<'_>,
        host: &Host,
        timer: u32,
        phase: &str,
    ) -> bool {
        match game.does_entity_exist(self.ped) {
            Ok(true) => true,
            Ok(false) => {
                self.event(
                    host,
                    timer,
                    "entity_vanished",
                    &format!("\"phase\":\"{}\"", json_escape(phase)),
                );
                false
            }
            Err(error) => {
                self.event(
                    host,
                    timer,
                    "entity_query_failed",
                    &format!(
                        "\"phase\":\"{}\",\"detail\":\"{}\"",
                        json_escape(phase),
                        json_escape(&error.to_string())
                    ),
                );
                false
            }
        }
    }

    fn retry_avatar(&mut self, host: &Host, timer: u32) {
        self.character = None;
        self.ped = EntityRef::NONE;
        if self.candidate < self.candidates.len() {
            self.event(
                host,
                timer,
                "avatar_retry",
                &format!(
                    "\"next\":{:#010x},\"remaining\":{}",
                    self.candidates[self.candidate],
                    self.candidates.len() - self.candidate
                ),
            );
            self.enter(Phase::Spawn, timer);
        } else {
            self.blocked(
                host,
                timer,
                "avatar_vanished",
                "every candidate disappeared after placement; the game owns or unloads these characters",
            );
        }
    }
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
mod tests {
    use super::*;

    fn sample(x: f32, y: f32, z: f32, heading: f32) -> Sample {
        Sample {
            position: [x, y, z],
            heading,
            timer: 0,
        }
    }

    #[test]
    fn ahead_uses_the_game_heading_convention() {
        let north = ahead(sample(0.0, 0.0, 0.0, 0.0), 2.0);
        assert!((north[1] - 2.0).abs() < 1e-5);
        // Heading 90 is counter-clockwise from north, so it faces -X.
        let left = ahead(sample(0.0, 0.0, 0.0, 90.0), 2.0);
        assert!((left[0] + 2.0).abs() < 1e-3);
    }

    #[test]
    fn route_distance_sums_segments() {
        let route = [
            sample(0.0, 0.0, 0.0, 0.0),
            sample(3.0, 4.0, 0.0, 0.0),
            sample(3.0, 4.0, 0.0, 0.0),
        ];
        assert!((route_distance(&route) - 5.0).abs() < 1e-4);
    }

    #[test]
    fn json_escape_keeps_the_line_one_line() {
        assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }

    #[test]
    fn parses_hex_and_decimal_hashes() {
        assert_eq!(parse_hash("0x90F35B2F"), Some(0x90F3_5B2F));
        assert_eq!(parse_hash("1234"), Some(1234));
        assert_eq!(parse_hash("nope"), None);
    }
}
