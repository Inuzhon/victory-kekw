use super::super::*;

impl AvatarProbe {
pub(crate) fn despawn(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn despawn_attempt(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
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

pub(crate) fn entity_alive(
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

pub(crate) fn retry_avatar(&mut self, host: &Host, timer: u32) {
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
