use super::super::*;

impl VehicleProbe {
pub(crate) fn drive(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn stop(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn swap(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn exit_vehicle(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn cleanup(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn vehicle_position(&mut self, game: &mut NativeContext<'_>) -> [f32; 3] {
    game.get_entity_coords(self.vehicle)
        .map(|at| [at.x, at.y, at.z])
        .unwrap_or([0.0; 3])
}
}
