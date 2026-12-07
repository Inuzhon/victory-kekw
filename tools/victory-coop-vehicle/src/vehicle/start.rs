use super::super::*;

impl VehicleProbe {
pub(crate) fn new() -> Self {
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

pub(crate) fn enter(&mut self, phase: Phase, timer: u32) {
    self.phase = phase;
    self.started = timer;
}

pub(crate) fn elapsed(&self, timer: u32) -> u32 {
    timer.wrapping_sub(self.started)
}

pub(crate) fn event(&mut self, host: &Host, timer: u32, kind: &str, fields: &str) {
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

pub(crate) fn blocked(&mut self, host: &Host, timer: u32, code: &str, detail: &str) {
    self.event(
        host,
        timer,
        "blocked",
        &format!("\"code\":\"{}\",\"detail\":\"{}\"", json_escape(code), json_escape(detail)),
    );
    self.enter(Phase::Done, timer);
}

pub(crate) fn start(&mut self, host: &Host, timer: u32) {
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

pub(crate) fn find_vehicle(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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
}
