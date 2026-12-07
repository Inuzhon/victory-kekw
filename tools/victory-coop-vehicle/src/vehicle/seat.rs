use super::super::*;

impl VehicleProbe {
pub(crate) fn enter_vehicle(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn spawn_avatar(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn seat(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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
}
