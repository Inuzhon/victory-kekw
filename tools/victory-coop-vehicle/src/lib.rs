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
    fn new() -> Self {
        Self {
            config: Config::load(),
            receipt: None,
            phase: Phase::Start,
            started: 0,
            seq: 0,
            player: EntityRef::NONE,
            vehicle: EntityRef::NONE,
            vehicle_model: 0,
            vehicle_start: [0.0; 3],
            vehicle_heading: 0.0,
            character: None,
            avatar: EntityRef::NONE,
            avatar_seat: -2,
            swap_seat: 1,
            drive_start: [0.0; 3],
            teleported: false,
            exited: false,
            failures: Vec::new(),
            finished: false,
        }
    }

    fn enter(&mut self, phase: Phase, timer: u32) {
        self.phase = phase;
        self.started = timer;
    }

    fn elapsed(&self, timer: u32) -> u32 {
        timer.wrapping_sub(self.started)
    }

    fn event(&mut self, host: &Host, timer: u32, kind: &str, fields: &str) {
        let json = format!(
            "{{\"seq\":{},\"timer\":{},\"phase\":\"{}\",\"kind\":\"{}\",\"mod\":\"{}\",\"version\":\"{}\"{}}}",
            self.seq,
            timer,
            self.phase.name(),
            kind,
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
            &format!("\"code\":\"{}\",\"detail\":\"{}\"", json_escape(code), json_escape(detail)),
        );
        self.enter(Phase::Done, timer);
    }

    fn start(&mut self, host: &Host, timer: u32) {
        self.enter(Phase::FindVehicle, timer);
        self.event(
            host,
            timer,
            "start",
            &format!(
                "\"mutation\":{},\"verified_natives\":{},\"radius\":{:.1}",
                host.mutation_allowed(),
                host.verified_natives(),
                self.config.radius
            ),
        );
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
                "set VI_COMPANION_MUTATION=1 for the vehicle probe",
            );
        }
    }

    fn find_vehicle(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        if self.elapsed(timer) > 90_000 {
            self.blocked(
                host,
                timer,
                "no_vehicle",
                "load a free-scene save with a car within the configured radius, or drive one first",
            );
            return;
        }
        if game
            .predicate(Native::GetIsLoadingScreenActive)
            .unwrap_or(false)
            || game
                .predicate(Native::IsCinematicCamRendering)
                .unwrap_or(false)
        {
            return;
        }
        let ped = match game.player_ped_id() {
            Ok(ped) if !ped.is_none() && game.does_entity_exist(ped).unwrap_or(false) => ped,
            _ => return,
        };
        self.player = ped;
        if !self.teleported
            && self.elapsed(timer) > 5_000
            && let Some(origin) = self.config.origin
        {
            self.teleported = true;
            self.enter(Phase::FindVehicle, timer);
            let player_index = game.get_player_index().unwrap_or(0);
            let result = game.start_player_teleport(
                player_index,
                Vector3 {
                    x: origin[0],
                    y: origin[1],
                    z: origin[2],
                },
                0.0,
            );
            self.event(
                host,
                timer,
                "teleport",
                &format!(
                    "\"origin\":{},\"call\":\"{}\"",
                    position_array(origin),
                    json_escape(&match &result {
                        Ok(()) => "ok".to_string(),
                        Err(error) => error.to_string(),
                    })
                ),
            );
            return;
        }
        if game.is_player_teleport_active().unwrap_or(false) {
            return;
        }
        let at = match game.get_entity_coords(ped) {
            Ok(at) => at,
            Err(_) => return,
        };
        let centre = Vector3 {
            x: at.x,
            y: at.y,
            z: at.z,
        };
        let mut found = game
            .get_closest_vehicle(centre, self.config.radius, ModelHash(0), 70)
            .unwrap_or(EntityRef::NONE);
        if found.is_none() {
            found = game
                .invoke(Native::GetLastDrivenVehicle, &[])
                .ok()
                .and_then(|value| match value {
                    Value::Entity(entity) if !entity.is_none() => Some(entity),
                    _ => None,
                })
                .unwrap_or(EntityRef::NONE);
        }
        if found.is_none() || !game.does_entity_exist(found).unwrap_or(false) {
            return;
        }
        self.vehicle = found;
        self.vehicle_model = game
            .get_entity_model(found)
            .map(|model| model.0)
            .unwrap_or(0);
        if let Ok(vehicle_at) = game.get_entity_coords(found) {
            self.vehicle_start = [vehicle_at.x, vehicle_at.y, vehicle_at.z];
        }
        self.vehicle_heading = game.get_entity_heading(found).unwrap_or(0.0);
        let driver = game
            .get_ped_in_vehicle_seat(found, -1)
            .unwrap_or(EntityRef::NONE);
        let boat = model_flag(game, Native::IsThisModelABoat, self.vehicle_model);
        let train = model_flag(game, Native::IsThisModelATrain, self.vehicle_model);
        let wheels = game
            .entity_predicate(Native::IsVehicleOnAllWheels, found)
            .unwrap_or(false);
        let stopped = game
            .entity_predicate(Native::IsVehicleStopped, found)
            .unwrap_or(false);
        self.event(
            host,
            timer,
            "vehicle",
            &format!(
                "\"entity\":{},\"model\":{},\"position\":{},\"heading\":{:.3},\"driver\":{},\"boat\":{boat},\"train\":{train},\"on_wheels\":{wheels},\"stopped\":{stopped}",
                found.host_token(),
                self.vehicle_model,
                position_array(self.vehicle_start),
                self.vehicle_heading,
                driver.host_token()
            ),
        );
        if boat || train {
            self.event(
                host,
                timer,
                "vehicle_rejected",
                &format!("\"model\":{},\"reason\":\"boat or train\"", self.vehicle_model),
            );
            self.vehicle = EntityRef::NONE;
            return;
        }
        self.enter(Phase::Enter, timer);
    }

    fn enter_vehicle(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        let result = game.set_ped_into_vehicle(self.player, self.vehicle, -1);
        let driver = game
            .get_ped_in_vehicle_seat(self.vehicle, -1)
            .unwrap_or(EntityRef::NONE);
        let in_vehicle = game
            .entity_predicate(Native::IsPedInAnyVehicle, self.player)
            .unwrap_or(false);
        self.event(
            host,
            timer,
            "player_entered",
            &format!(
                "\"call\":\"{}\",\"driver_is_player\":{},\"in_vehicle\":{},\"seat_free\":{}",
                json_escape(&match &result {
                    Ok(()) => "ok".to_string(),
                    Err(error) => error.to_string(),
                }),
                driver == self.player,
                in_vehicle,
                game.is_vehicle_seat_free(self.vehicle, -1).unwrap_or(false)
            ),
        );
        if !in_vehicle || driver != self.player {
            self.blocked(
                host,
                timer,
                "driver_seat_failed",
                "SET_PED_INTO_VEHICLE(player, vehicle, -1) did not make the player the driver",
            );
            return;
        }
        self.spawn_avatar(game, host, timer);
    }

    fn spawn_avatar(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        let mut candidates = self.config.hash.map_or_else(|| CANDIDATES.to_vec(), |hash| vec![hash]);
        if let Some(hash) = self.config.hash {
            candidates.extend(CANDIDATES.iter().copied().filter(|other| *other != hash));
        }
        let mut last_error = "no candidate".to_string();
        for hash in candidates {
            match create_candidate(game, hash) {
                Ok(Some((character, ped))) => {
                    self.character = Some(character);
                    self.avatar = ped;
                    self.avatar_seat = -2;
                    let at = game.get_entity_coords(self.vehicle).unwrap_or(palmhook::WorldPosition {
                        x: self.vehicle_start[0],
                        y: self.vehicle_start[1],
                        z: self.vehicle_start[2],
                    });
                    let _ = game.set_entity_coords_no_offset(
                        ped,
                        Vector3 {
                            x: at.x + 1.5,
                            y: at.y,
                            z: at.z,
                        },
                    );
                    self.event(
                        host,
                        timer,
                        "avatar",
                        &format!(
                            "\"hash\":{},\"character\":{},\"ped\":{},\"position\":{}",
                            hash,
                            character.0,
                            ped.host_token(),
                            position_json(at)
                        ),
                    );
                    self.enter(Phase::Seat, timer);
                    return;
                }
                Ok(None) => last_error = format!("{hash:#010x}: already in the world"),
                Err(error) => last_error = format!("{hash:#010x}: {error}"),
            }
        }
        self.blocked(host, timer, "avatar_failed", &last_error);
    }

    fn seat(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        let Some(character) = self.character else {
            self.blocked(host, timer, "avatar_missing", "no character to seat");
            return;
        };
        if self.avatar.is_none() {
            match game.get_perschar_ped_index(character) {
                Ok(ped) if !ped.is_none() && game.does_entity_exist(ped).unwrap_or(false) => {
                    self.avatar = ped;
                    self.event(
                        host,
                        timer,
                        "avatar_ped",
                        &format!("\"ped\":{}", ped.host_token()),
                    );
                }
                _ if self.elapsed(timer) > 6_000 => {
                    self.blocked(
                        host,
                        timer,
                        "avatar_no_ped",
                        "the character was created but GET_PERSCHAR_PED_INDEX never returned a ped",
                    );
                    return;
                }
                _ => return,
            }
        }
        if self.avatar_seat < -1 {
            let seat = (0..=3)
                .find(|seat| game.is_vehicle_seat_free(self.vehicle, *seat).unwrap_or(false));
            let Some(seat) = seat else {
                self.blocked(
                    host,
                    timer,
                    "no_free_seat",
                    "the selected vehicle has no free passenger seat",
                );
                return;
            };
            self.avatar_seat = seat;
            let result = game.set_ped_into_vehicle(self.avatar, self.vehicle, seat);
            self.event(
                host,
                timer,
                "seat_call",
                &format!(
                    "\"seat\":{seat},\"call\":\"{}\"",
                    json_escape(&match &result {
                        Ok(()) => "ok".to_string(),
                        Err(error) => error.to_string(),
                    })
                ),
            );
            self.enter(Phase::Seat, timer);
            return;
        }
        let seated = game
            .get_ped_in_vehicle_seat(self.vehicle, self.avatar_seat)
            .unwrap_or(EntityRef::NONE);
        let using = game
            .get_vehicle_ped_is_using(self.avatar)
            .unwrap_or(EntityRef::NONE);
        if seated == self.avatar && using == self.vehicle {
            self.event(
                host,
                timer,
                "seated",
                &format!(
                    "\"seat\":{},\"seat_is_avatar\":true,\"using_vehicle\":true",
                    self.avatar_seat
                ),
            );
            self.enter(Phase::Drive, timer);
            self.drive_start = self.vehicle_position(game);
            let _ = game.set_vehicle_on_ground_properly(self.vehicle);
            let _ = game.set_vehicle_engine_on(self.vehicle, true);
            let _ = game.entity_flag(Native::SetVehicleHandbrake, self.vehicle, false);
            return;
        }
        if self.elapsed(timer) > 2_000 {
            self.event(
                host,
                timer,
                "seated",
                &format!(
                    "\"seat\":{},\"seat_is_avatar\":{},\"using_vehicle\":{},\"seat_free\":{}",
                    self.avatar_seat,
                    seated == self.avatar,
                    using == self.vehicle,
                    game.is_vehicle_seat_free(self.vehicle, self.avatar_seat).unwrap_or(true)
                ),
            );
            self.blocked(
                host,
                timer,
                "passenger_seat_failed",
                "SET_PED_INTO_VEHICLE did not keep the avatar in the passenger seat",
            );
            return;
        }
        let _ = game.set_ped_into_vehicle(self.avatar, self.vehicle, self.avatar_seat);
    }

    fn drive(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        let current = self.vehicle_position(game);
        let airborne = !game
            .entity_predicate(Native::IsVehicleOnAllWheels, self.vehicle)
            .unwrap_or(true);
        if self.elapsed(timer) < self.config.drive_ms {
            if airborne || current[2] > self.drive_start[2] + 2.0 {
                let _ = game.set_vehicle_forward_speed(self.vehicle, 0.0);
                let _ = game.entity_flag(Native::SetVehicleHandbrake, self.vehicle, true);
                self.event(
                    host,
                    timer,
                    "drive_aborted",
                    &format!(
                        "\"airborne\":{airborne},\"start_z\":{:.3},\"z\":{:.3}",
                        self.drive_start[2], current[2]
                    ),
                );
                self.failures.push("drive aborted before the car left the ground".into());
                self.enter(Phase::Stop, timer);
                return;
            }
            let _ = game.set_vehicle_forward_speed(self.vehicle, 2.0);
            return;
        }
        let end = self.vehicle_position(game);
        let moved = distance(self.drive_start, end);
        let seated = game
            .get_ped_in_vehicle_seat(self.vehicle, self.avatar_seat)
            .unwrap_or(EntityRef::NONE);
        let using = game
            .get_vehicle_ped_is_using(self.avatar)
            .unwrap_or(EntityRef::NONE);
        self.event(
            host,
            timer,
            "drive_result",
            &format!(
                "\"moved_m\":{moved:.3},\"start\":{},\"end\":{},\"seat_is_avatar\":{},\"using_vehicle\":{}",
                position_array(self.drive_start),
                position_array(end),
                seated == self.avatar,
                using == self.vehicle
            ),
        );
        let _ = game.set_vehicle_forward_speed(self.vehicle, 0.0);
        let _ = game.entity_flag(Native::SetVehicleHandbrake, self.vehicle, true);
        if moved < 0.5 {
            self.failures.push("vehicle did not move".into());
        }
        self.enter(Phase::Stop, timer);
    }

    fn stop(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        if self.elapsed(timer) < 800 {
            return;
        }
        let speed = game
            .entity_predicate(Native::IsVehicleStopped, self.vehicle)
            .unwrap_or(false);
        self.event(host, timer, "stop_result", &format!("\"stopped\":{speed}"));
        self.swap_seat = (1..=3)
            .find(|seat| {
                *seat != self.avatar_seat
                    && game.is_vehicle_seat_free(self.vehicle, *seat).unwrap_or(false)
            })
            .unwrap_or(self.avatar_seat);
        if self.swap_seat == self.avatar_seat {
            self.event(
                host,
                timer,
                "swap_unavailable",
                "\"detail\":\"no other free seat\"",
            );
        }
        self.enter(Phase::Swap, timer);
    }

    fn swap(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        if self.swap_seat != self.avatar_seat {
            let old = self.avatar_seat;
            let result = game.set_ped_into_vehicle(self.avatar, self.vehicle, self.swap_seat);
            let at_new = game
                .get_ped_in_vehicle_seat(self.vehicle, self.swap_seat)
                .unwrap_or(EntityRef::NONE);
            let old_free = game
                .is_vehicle_seat_free(self.vehicle, old)
                .unwrap_or(false);
            self.event(
                host,
                timer,
                "swap",
                &format!(
                    "\"from\":{old},\"to\":{},\"call\":\"{}\",\"new_is_avatar\":{},\"old_free\":{old_free}",
                    self.swap_seat,
                    json_escape(&match &result {
                        Ok(()) => "ok".to_string(),
                        Err(error) => error.to_string(),
                    }),
                    at_new == self.avatar
                ),
            );
            if at_new != self.avatar {
                self.failures.push("seat swap failed".into());
            }
            self.avatar_seat = self.swap_seat;
        }
        self.enter(Phase::Exit, timer);
        self.exit_vehicle(game, host, timer);
    }

    fn exit_vehicle(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        let base = self.vehicle_position(game);
        let radians = self.vehicle_heading.to_radians();
        let outside = [
            base[0] - radians.sin() * 3.0,
            base[1] + radians.cos() * 3.0,
            base[2] + 0.5,
        ];
        let _ = game.entity_command(Native::ClearPedTasks, self.avatar);
        let warped = game.set_entity_coords_no_offset(
            self.avatar,
            Vector3 {
                x: outside[0],
                y: outside[1],
                z: outside[2],
            },
        );
        let in_vehicle = game
            .entity_predicate(Native::IsPedInAnyVehicle, self.avatar)
            .unwrap_or(false);
        let using = game
            .get_vehicle_ped_is_using(self.avatar)
            .unwrap_or(EntityRef::NONE);
        self.exited = !in_vehicle && using.is_none();
        self.event(
            host,
            timer,
            "exit_result",
            &format!(
                "\"warp\":\"{}\",\"in_vehicle\":{in_vehicle},\"using_vehicle\":{},\"outside\":{}",
                json_escape(&match &warped {
                    Ok(()) => "ok".to_string(),
                    Err(error) => error.to_string(),
                }),
                using.host_token(),
                position_array(outside)
            ),
        );
        if !self.exited {
            self.failures
                .push("no leave-vehicle native; the avatar stayed in the seat".into());
        }
        self.enter(Phase::Cleanup, timer);
    }

    fn cleanup(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
        if let Some(character) = self.character.take() {
            let forced = game.force_despawn_perschar(character);
            let alive = game.does_entity_exist(self.avatar).unwrap_or(false);
            if alive {
                let _ = game.set_entity_as_no_longer_needed(self.avatar);
                let _ = game.delete_ped(self.avatar);
            }
            self.event(
                host,
                timer,
                "avatar_cleanup",
                &format!(
                    "\"character\":{},\"forced\":{},\"gone\":{}",
                    character.0,
                    forced.is_ok(),
                    !game.does_entity_exist(self.avatar).unwrap_or(false)
                ),
            );
        }
        let base = self.vehicle_position(game);
        let _ = game.set_entity_coords_no_offset(
            self.player,
            Vector3 {
                x: base[0] + 2.0,
                y: base[1],
                z: base[2] + 0.5,
            },
        );
        let driver = game
            .get_ped_in_vehicle_seat(self.vehicle, -1)
            .unwrap_or(EntityRef::NONE);
        let player_in_vehicle = game
            .entity_predicate(Native::IsPedInAnyVehicle, self.player)
            .unwrap_or(false);
        let driver_again = driver == self.player;
        self.event(
            host,
            timer,
            "player_cleanup",
            &format!(
                "\"driver_is_player\":{driver_again},\"player_in_vehicle\":{player_in_vehicle}"
            ),
        );
        self.event(
            host,
            timer,
            "limitations",
            &format!(
                "\"create_vehicle\":\"not in the catalog\",\"binding\":\"model {} at {} heading {:.3}\",\"failures\":[\"{}\"]",
                self.vehicle_model,
                position_array(self.vehicle_start),
                self.vehicle_heading,
                json_escape(&self.failures.join("; "))
            ),
        );
        self.enter(Phase::Done, timer);
    }

    fn vehicle_position(&mut self, game: &mut NativeContext<'_>) -> [f32; 3] {
        game.get_entity_coords(self.vehicle)
            .map(|at| [at.x, at.y, at.z])
            .unwrap_or([0.0; 3])
    }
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
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_decimal_hashes() {
        assert_eq!(parse_hash("0x90F35B2F"), Some(0x90F3_5B2F));
        assert_eq!(parse_hash("1234"), Some(1234));
        assert_eq!(parse_hash("nope"), None);
    }

    #[test]
    fn distance_is_euclidean() {
        assert!((distance([0.0, 0.0, 0.0], [3.0, 4.0, 0.0]) - 5.0).abs() < 1e-5);
    }

    #[test]
    fn json_escape_keeps_one_line() {
        assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }
}
