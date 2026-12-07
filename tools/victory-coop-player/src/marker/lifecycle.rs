use crate::*;

impl MarkerMod {
pub(crate) fn new() -> Self {
    Self {
        config: None,
        net: None,
        state: None,
        presence: PeerPresence::default(),
        avatars: HashMap::new(),
        pending_spawn: None,
        pending_despawn: None,
        despawn_all: false,
        scene_blocked: false,
        next_spawn: Instant::now(),
        avatar_failure_logged: false,
        vehicle_bound: false,
        last_vehicle_publish: Instant::now(),
        last_vehicle_position: None,
        remote_vehicle: None,
        started: false,
        disabled: None,
        last_publish: Instant::now(),
        last_position: None,
        last_signature: String::new(),
        last_log: Instant::now(),
        last_vehicle_log: Instant::now(),
    }
}

pub(crate) fn start(&mut self, host: &Host) {
    if self.started {
        return;
    }
    self.started = true;
    let config = match Config::load() {
        Ok(config) => config,
        Err(error) => {
            self.disabled = Some(error.clone());
            host.log_error(&format!("{MOD_NAME}: {error}"));
            return;
        }
    };
    host.log_info(&format!(
        "{MOD_NAME} {VERSION}: role={}, endpoint={}, build={}, overlay={}",
        if matches!(config.role, Role::Host) { "host" } else { "client" },
        config.endpoint,
        config.build.short(),
        host.has(abi::CAP_OVERLAY)
    ));
    let started = match config.role {
        Role::Host => start_host(
            HostConfig::new(config.build)
                .local_player(config.name.clone())
                .with_bind(config.endpoint),
        ),
        Role::Client => start_client(ClientConfig::new(
            config.endpoint,
            config.build,
            config.name.clone(),
        )),
    };
    match started {
        Ok(net) => {
            if let Some(local) = net.local_addr() {
                host.log_info(&format!("{MOD_NAME}: local socket {local}"));
            }
            self.state = Some(MarkerState::new(MotionConfig::default()));
            self.net = Some(net);
        }
        Err(error) => {
            self.disabled = Some(format!("session did not start: {error}"));
            host.log_error(&format!("{MOD_NAME}: {error}"));
        }
    }
    self.config = Some(config);
}

pub(crate) fn publish(&mut self, game: &mut NativeContext<'_>, tick: Tick) {
    let Some(net) = &self.net else { return };
    if !net.stats().connected {
        return;
    }
    let player = net.player();
    if player.is_none() {
        return;
    }
    let Ok(ped) = game.player_ped_id() else { return };
    if ped.is_none() || !game.does_entity_exist(ped).unwrap_or(false) {
        return;
    }
    let Ok(at) = game.get_entity_coords(ped) else { return };
    let heading = game.get_entity_heading(ped).unwrap_or(0.0);
    let position = [at.x, at.y, at.z];
    let velocity = match self.last_position {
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
    let mut flags = 0;
    if game.entity_predicate(Native::IsPedRunning, ped).unwrap_or(false)
        || game
            .entity_predicate(Native::IsPedSprinting, ped)
            .unwrap_or(false)
    {
        flags |= victory_net::FLAG_RUNNING;
    }
    if game.entity_predicate(Native::IsPedJumping, ped).unwrap_or(false) {
        flags |= victory_net::FLAG_JUMPING;
    }
    if game
        .entity_predicate(Native::IsPedInAnyVehicle, ped)
        .unwrap_or(false)
    {
        flags |= victory_net::FLAG_IN_VEHICLE;
    }
    let snapshot = MovementSnapshot {
        player,
        seq: 0,
        time_ms: tick.game_timer,
        received_ms: 0,
        flags,
        position,
        velocity,
        heading,
    };
    let _ = net.publish(snapshot);
    self.last_position = Some((position, tick.game_timer));
}

pub(crate) fn debug(&self) -> bool {
    self.config.as_ref().is_some_and(|config| config.debug)
}

pub(crate) fn drain(&mut self, host: &Host) {
    let Some(net) = &self.net else { return };
    let mut events = Vec::new();
    net.drain_events(&mut events);
    for event in &events {
        if self.debug() {
            host.log_info(&format!("{MOD_NAME}: {event:?}"));
        }
        if let Some(state) = &mut self.state {
            state.update(event);
        }
        self.apply_event(event);
    }
}

pub(crate) fn apply_event(&mut self, event: &NetEvent) {
    match self.presence.apply(event) {
        PresenceChange::Spawn(peer) => {
            self.pending_despawn = Some(peer.id);
            self.pending_spawn = Some(peer);
            self.next_spawn = Instant::now();
            self.avatar_failure_logged = false;
        }
        PresenceChange::Despawn => {
            self.pending_spawn = None;
            self.despawn_all = true;
        }
        PresenceChange::Keep => {}
    }
}

/// Local ped, network sample and interpolated partner pose, independent
/// of whether an overlay is available.
pub(crate) fn remote_frame(
    &mut self,
    game: &mut NativeContext<'_>,
    host: &Host,
) -> Option<MarkerFrame> {
    let net = self.net.as_ref()?;
    let state = self.state.as_mut()?;
    let ped = game.player_ped_id().ok()?;
    if ped.is_none() {
        return None;
    }
    let at = game.get_entity_coords(ped).ok()?;
    let heading = game.get_entity_heading(ped).unwrap_or(0.0);
    let peer = state.peer().cloned();
    let latest = peer.as_ref().and_then(|peer| net.latest(peer.id));
    let now = net.now_ms();
    let frame = state.frame(now, [at.x, at.y, at.z], heading, latest);
    if frame.is_none() && peer.is_some() {
        state.mark_stale();
    }
    if frame.is_some() && self.avatar_failure_logged {
        self.avatar_failure_logged = false;
    }
    let _ = host;
    frame
}
}
