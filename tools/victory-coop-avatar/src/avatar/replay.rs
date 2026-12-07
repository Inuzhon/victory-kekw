use super::super::*;

impl AvatarProbe {
pub(crate) fn replay(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn stop(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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
}
