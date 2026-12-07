//! GTA6-52: one existing car, one partner in a passenger seat.
//!
//! The current Palmhook catalog has no `CREATE_VEHICLE`, so the probe does not
//! pretend to invent a car. It takes the closest vehicle (or the last car the
//! player drove), warps the player into the driver seat, spawns a story
//! character, seats it on a free passenger seat, drives a short distance,
//! swaps seats, tries to leave, and cleans both entities up.
//!
//! The receipt records the exact native results and the seat occupancy at
//! every step. If the game refuses an entry, a seat or an exit, the card gets
//! the narrow missing call instead of a vague "vehicle did not work".
//!
//! For two game copies the stable binding is: model hash + the car's position
//! and heading at the moment the host announces it. The probe records all
//! three so GTA6-53 can match the same car without a spawn native.
//!
//! Settings: `VI_COOP_VEHICLE_LOG`, `VI_COOP_VEHICLE_RADIUS` (default 25 m),
//! `VI_COOP_VEHICLE_DRIVE_MS` (default 3 s), `VI_COOP_VEHICLE_HASH`.

use palmhook::companion::{Host, Mod, Tick};
use palmhook::hashes::characters;
use palmhook::{
    EntityRef, ModelHash, Native, NativeContext, PersistentCharacterId, Value, Vector3,
};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

mod vehicle;

const MOD_NAME: &str = "victory-coop-vehicle";
const VERSION: &str = "0.1.0";
const CANDIDATES: [u32; 5] = [
    characters::BUSYBODY_NEIGHBOUR,
    characters::LINDA,
    characters::BRIAN,
    characters::CAL,
    characters::DONNIE,
];

struct Config {
    log: PathBuf,
    radius: f32,
    drive_ms: u32,
    hash: Option<u32>,
    origin: Option<[f32; 3]>,
}

impl Config {
    fn load() -> Self {
        Self {
            log: log_path(),
            radius: env_f32("VI_COOP_VEHICLE_RADIUS", 25.0, 3.0, 200.0),
            drive_ms: env_u32("VI_COOP_VEHICLE_DRIVE_MS", 3_000, 500, 20_000),
            hash: std::env::var("VI_COOP_VEHICLE_HASH")
                .ok()
                .and_then(|text| parse_hash(text.trim())),
            origin: std::env::var("VI_COOP_VEHICLE_ORIGIN")
                .ok()
                .and_then(|text| parse_origin(&text)),
        }
    }
}

fn log_path() -> PathBuf {
    if let Ok(path) = std::env::var("VI_COOP_VEHICLE_LOG")
        && !path.trim().is_empty()
    {
        return PathBuf::from(path);
    }
    let root = std::env::var_os("VICTORY_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("victory")))
        .unwrap_or_else(std::env::temp_dir);
    root.join("mods").join("coop-vehicle.jsonl")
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

fn parse_origin(text: &str) -> Option<[f32; 3]> {
    let mut values = text.split(',').filter_map(|part| part.trim().parse::<f32>().ok());
    let origin = [values.next()?, values.next()?, values.next()?];
    if values.next().is_some() || origin.iter().any(|value| !value.is_finite()) {
        return None;
    }
    Some(origin)
}

fn parse_hash(text: &str) -> Option<u32> {
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        text.parse::<u32>().ok()
    }
}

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
            .name("coop-vehicle-receipt".into())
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
    FindVehicle,
    Enter,
    Seat,
    Drive,
    Stop,
    Swap,
    Exit,
    Cleanup,
    Done,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::FindVehicle => "find_vehicle",
            Self::Enter => "enter",
            Self::Seat => "seat",
            Self::Drive => "drive",
            Self::Stop => "stop",
            Self::Swap => "swap",
            Self::Exit => "exit",
            Self::Cleanup => "cleanup",
            Self::Done => "done",
        }
    }
}

struct VehicleProbe {
    config: Config,
    receipt: Option<Receipt>,
    phase: Phase,
    started: u32,
    seq: u64,
    player: EntityRef,
    vehicle: EntityRef,
    vehicle_model: u32,
    vehicle_start: [f32; 3],
    vehicle_heading: f32,
    character: Option<PersistentCharacterId>,
    avatar: EntityRef,
    avatar_seat: i32,
    swap_seat: i32,
    drive_start: [f32; 3],
    teleported: bool,
    exited: bool,
    failures: Vec<String>,
    finished: bool,
}

impl VehicleProbe {

}

impl Mod for VehicleProbe {
    fn tick(&mut self, game: &mut NativeContext<'_>, host: &Host, tick: Tick) {
        let timer = tick.game_timer;
        if self.phase == Phase::Start {
            self.start(host, timer);
        }
        match self.phase {
            Phase::Start | Phase::Done => {}
            Phase::FindVehicle => self.find_vehicle(game, host, timer),
            Phase::Enter => self.enter_vehicle(game, host, timer),
            Phase::Seat => self.seat(game, host, timer),
            Phase::Drive => self.drive(game, host, timer),
            Phase::Stop => self.stop(game, host, timer),
            Phase::Swap => self.swap(game, host, timer),
            Phase::Exit => self.exit_vehicle(game, host, timer),
            Phase::Cleanup => self.cleanup(game, host, timer),
        }
        if self.phase == Phase::Done && !self.finished {
            self.finished = true;
            self.event(host, timer, "done", "");
        }
    }

    fn shutdown(&mut self, host: &Host) {
        if let Some(receipt) = &mut self.receipt {
            receipt.close();
        }
        host.log_info(&format!("{MOD_NAME}: stopped"));
    }
}

palmhook::export_mod!(MOD_NAME, VehicleProbe::new());

fn create_candidate(
    game: &mut NativeContext<'_>,
    hash: u32,
) -> Result<Option<(PersistentCharacterId, EntityRef)>, palmhook::NativeError> {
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

fn model_flag(game: &mut NativeContext<'_>, native: Native, model: u32) -> bool {
    game.invoke(native, &[Value::Hash(model)])
        .ok()
        .and_then(|value| match value {
            Value::Boolean(value) => Some(value),
            _ => None,
        })
        .unwrap_or(false)
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn position_array(at: [f32; 3]) -> String {
    format!("[{:.3},{:.3},{:.3}]", at[0], at[1], at[2])
}

fn position_json(at: palmhook::WorldPosition) -> String {
    format!("[{:.3},{:.3},{:.3}]", at.x, at.y, at.z)
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests;
