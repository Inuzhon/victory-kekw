use super::super::*;

impl AvatarProbe {
pub(crate) fn record(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn spawn(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn place_and_walk(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn walk(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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
}
