use crate::*;

impl MarkerMod {
/// Keep exactly one local representation of the partner, or none.
pub(crate) fn maintain_avatars(
    &mut self,
    game: &mut NativeContext<'_>,
    host: &Host,
    frame: Option<MarkerFrame>,
) {
    let loading = game
        .predicate(Native::GetIsLoadingScreenActive)
        .unwrap_or(false)
        || game
            .predicate(Native::IsCinematicCamRendering)
            .unwrap_or(false);
    if loading {
        if !self.scene_blocked {
            self.scene_blocked = true;
            self.despawn_all(game, host, "scene loading");
            host.log_info(&format!("{MOD_NAME}: scene loading or cinematic, avatar held back"));
        }
        return;
    }
    if self.scene_blocked {
        self.scene_blocked = false;
        if let Some(peer) = self.presence.wanted.clone() {
            self.pending_spawn = Some(peer);
            self.next_spawn = Instant::now();
        }
    }
    if self.despawn_all {
        self.despawn_all = false;
        self.despawn_all(game, host, "session event");
    }
    if let Some(player) = self.pending_despawn.take()
        && let Some(avatar) = self.avatars.remove(&player)
    {
        self.despawn_avatar(game, host, avatar, "replaced");
    }
    let mut ready = Vec::new();
    let mut late = Vec::new();
    for (player, avatar) in &self.avatars {
        if !avatar.ped.is_none() {
            continue;
        }
        match game.get_perschar_ped_index(avatar.character) {
            Ok(ped)
                if !ped.is_none() && game.does_entity_exist(ped).unwrap_or(false) =>
            {
                ready.push((*player, ped));
            }
            _ if avatar.spawn_at.elapsed() > Duration::from_secs(4) => late.push(*player),
            _ => {}
        }
    }
    for (player, ped) in ready {
        if let Some(avatar) = self.avatars.get_mut(&player) {
            avatar.ped = ped;
            avatar.seated = None;
            let _ = game.set_entity_coords_no_offset(
                ped,
                Vector3 {
                    x: avatar.place[0],
                    y: avatar.place[1],
                    z: avatar.place[2],
                },
            );
            let _ = game.set_entity_heading(ped, avatar.heading);
            let _ = game.entity_flag(Native::SetBlockingOfNonTemporaryEvents, ped, true);
            let _ = game.entity_flag(Native::SetPedKeepTask, ped, true);
            host.log_info(&format!(
                "{MOD_NAME}: avatar {} ped {} appeared",
                player.get(),
                ped.host_token()
            ));
        }
    }
    for player in late {
        if let Some(avatar) = self.avatars.remove(&player) {
            host.log_info(&format!(
                "{MOD_NAME}: avatar {} produced no ped; retrying",
                player.get()
            ));
            self.despawn_avatar(game, host, avatar, "no ped");
            self.next_spawn = Instant::now() + Duration::from_secs(1);
        }
    }
    let missing: Vec<PlayerId> = self
        .avatars
        .iter()
        .filter(|(_, avatar)| {
            !avatar.ped.is_none() && !game.does_entity_exist(avatar.ped).unwrap_or(false)
        })
        .map(|(player, _)| *player)
        .collect();
    for player in missing {
        if let Some(avatar) = self.avatars.remove(&player) {
            host.log_info(&format!(
                "{MOD_NAME}: avatar {} disappeared; recreating",
                player.get()
            ));
            self.despawn_avatar(game, host, avatar, "vanished");
            self.next_spawn = Instant::now() + Duration::from_secs(1);
        }
    }
    if self.avatars.is_empty()
        && let Some(peer) = self.pending_spawn.clone()
    {
        if !host.mutation_allowed() {
            if !self.avatar_failure_logged {
                self.avatar_failure_logged = true;
                host.log_error(&format!(
                    "{MOD_NAME}: avatar spawning needs VI_COMPANION_MUTATION=1"
                ));
            }
            return;
        }
        if Instant::now() >= self.next_spawn {
            match self.spawn_avatar(game, host, &peer, frame) {
                Ok(()) => self.avatar_failure_logged = false,
                Err(error) => {
                    self.next_spawn = Instant::now() + Duration::from_secs(2);
                    if !self.avatar_failure_logged {
                        self.avatar_failure_logged = true;
                        host.log_error(&format!(
                            "{MOD_NAME}: avatar for {} not ready: {error}",
                            peer.name
                        ));
                    }
                }
            }
        }
    }
    if let Some(frame) = frame {
        if let Some(avatar) = self.avatars.get_mut(&frame.peer)
            && !avatar.ped.is_none()
            && game.does_entity_exist(avatar.ped).unwrap_or(false)
        {
            if avatar.seated.is_some() {
                avatar.last_pose = Some(Instant::now());
                return;
            }
            let speed = vector_length(frame.pose.velocity);
            let ratio = (speed / 1.4).clamp(0.0, 1.5);
            let _ = game.set_ped_desired_move_blend_ratio(avatar.ped, ratio);
            let _ = game.set_entity_coords_no_offset(
                avatar.ped,
                Vector3 {
                    x: frame.pose.position[0],
                    y: frame.pose.position[1],
                    z: frame.pose.position[2],
                },
            );
            let _ = game.set_entity_heading(avatar.ped, frame.pose.heading);
            if !avatar.visible {
                let _ = game.set_entity_visible(avatar.ped, true);
                avatar.visible = true;
            }
            avatar.last_pose = Some(Instant::now());
        }
    } else {
        for avatar in self.avatars.values_mut() {
            if avatar.seated.is_some() {
                continue;
            }
            let _ = game.set_ped_desired_move_blend_ratio(avatar.ped, 0.0);
            if avatar
                .last_pose
                .is_some_and(|at| at.elapsed() > Duration::from_secs(2))
                && avatar.visible
            {
                let _ = game.set_entity_visible(avatar.ped, false);
                avatar.visible = false;
            }
        }
    }
}

pub(crate) fn spawn_avatar(
    &mut self,
    game: &mut NativeContext<'_>,
    host: &Host,
    peer: &PlayerInfo,
    frame: Option<MarkerFrame>,
) -> Result<(), String> {
    let config = self.config.as_ref().ok_or_else(|| "no config".to_string())?;
    let local = local_position(game).ok_or_else(|| "no local ped".to_string())?;
    let (heading, place) = match frame {
        Some(frame) if distance(local, frame.pose.position) < 10.0 => {
            (frame.pose.heading, frame.pose.position)
        }
        _ => {
            let heading = game
                .player_ped_id()
                .ok()
                .and_then(|ped| game.get_entity_heading(ped).ok())
                .unwrap_or(0.0);
            (heading, ahead(local, heading, 2.0))
        }
    };
    let mut last_error = "no candidate".to_string();
    for hash in &config.avatars {
        match create_candidate(game, *hash) {
            Ok(Some((character, ped))) => {
                if !ped.is_none() {
                    let _ = game.set_entity_coords_no_offset(
                        ped,
                        Vector3 {
                            x: place[0],
                            y: place[1],
                            z: place[2],
                        },
                    );
                    let _ = game.set_entity_heading(ped, heading);
                    let _ = game.entity_flag(Native::SetBlockingOfNonTemporaryEvents, ped, true);
                    let _ = game.entity_flag(Native::SetPedKeepTask, ped, true);
                }
                self.avatars.insert(
                    peer.id,
                    Avatar {
                        player: peer.id,
                        name: peer.name.clone(),
                        hash: *hash,
                        character,
                        ped,
                        visible: !ped.is_none(),
                        last_pose: None,
                        place,
                        heading,
                        spawn_at: Instant::now(),
                        seated: None,
                        seat_attempt: None,
                    },
                );
                host.log_info(&format!(
                    "{MOD_NAME}: avatar {} created as {hash:#010x} (character {}, ped {})",
                    peer.id.get(),
                    character.0,
                    ped.host_token()
                ));
                return Ok(());
            }
            Ok(None) => last_error = format!("{hash:#010x}: already in the world"),
            Err(error) => last_error = format!("{hash:#010x}: {error}"),
        }
    }
    Err(last_error)
}

pub(crate) fn despawn_avatar(
    &mut self,
    game: &mut NativeContext<'_>,
    host: &Host,
    avatar: Avatar,
    why: &str,
) {
    let forced = game.force_despawn_perschar(avatar.character);
    let alive = !avatar.ped.is_none() && game.does_entity_exist(avatar.ped).unwrap_or(false);
    let mut method = "force_despawn_perschar";
    if alive {
        method = "delete_ped";
        let _ = game.set_entity_as_no_longer_needed(avatar.ped);
        let _ = game.delete_ped(avatar.ped);
    }
    let gone = avatar.ped.is_none() || !game.does_entity_exist(avatar.ped).unwrap_or(false);
    host.log_info(&format!(
        "{MOD_NAME}: avatar {} removed ({why}) by {method}, forced={}, gone={gone}",
        avatar.player.get(),
        forced.is_ok()
    ));
    self.pending_despawn = None;
}

pub(crate) fn despawn_all(&mut self, game: &mut NativeContext<'_>, host: &Host, why: &str) {
    let avatars = std::mem::take(&mut self.avatars);
    for avatar in avatars.into_values() {
        self.despawn_avatar(game, host, avatar, why);
    }
}

pub(crate) fn draw(
    &mut self,
    game: &mut NativeContext<'_>,
    host: &Host,
    frame: Option<MarkerFrame>,
) {
    if !host.has(abi::CAP_OVERLAY) {
        return;
    }
    let Some(net) = &self.net else { return };
    let Some(state) = &self.state else { return };
    let status = state.status().clone();
    let peer = state.peer().cloned();
    let colour = status.colour();
    let lines = match &frame {
        Some(frame) => vec![
            status.label(),
            format!(
                "{}  {:.1} m",
                peer.as_ref().map_or("peer", |peer| peer.name.as_str()),
                frame.distance_m
            ),
            format!(
                "{}  {:.0} deg",
                direction_label(frame.relative_deg),
                frame.relative_deg
            ),
            format!("sample {} ms  rtt {} ms", frame.age_ms, net.stats().rtt_ms),
        ],
        None => vec![
            status.label(),
            match &state.peer() {
                Some(peer) => format!("{} is not visible yet", peer.name),
                None => "second player not here".into(),
            },
        ],
    };
    let signature = format!("{lines:?}|{:?}", frame.map(|frame| frame.pose.position));
    if signature != self.last_signature {
        self.last_signature = signature;
        let picture = panel(&lines, colour);
        host.show(PANEL_LAYER, &picture, 24, 24);
    }
    match frame {
        Some(frame) => {
            let eye = WorldPosition {
                x: frame.pose.position[0],
                y: frame.pose.position[1],
                z: frame.pose.position[2] + 1.0,
            };
            if let Ok(Some(point)) = game.get_screen_coord_from_world_coord(eye)
                && let Some((width, height)) = host.display_size()
                && (0.0..=1.0).contains(&point.x)
                && (0.0..=1.0).contains(&point.y)
            {
                let x = (point.x * width as f32) as i32 - 8;
                let y = (point.y * height as f32) as i32 - 8;
                let marker = diamond(colour);
                host.show(MARKER_LAYER, &marker, x, y);
            } else {
                host.hide(MARKER_LAYER);
            }
        }
        None => host.hide(MARKER_LAYER),
    }
}
}
