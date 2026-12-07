use crate::*;

impl MarkerMod {
pub(crate) fn publish_vehicle(&mut self, game: &mut NativeContext<'_>, host: &Host, tick: Tick) {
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

pub(crate) fn receive_vehicle(&mut self, host: &Host) {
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

pub(crate) fn seat_remote_avatar(&mut self, game: &mut NativeContext<'_>, host: &Host) {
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

pub(crate) fn log_stats(&mut self, host: &Host) {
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
