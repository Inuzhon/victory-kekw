use super::super::*;

impl AvatarProbe {
pub(crate) fn new() -> Self {
    let config = Config::load();
    Self {
        candidates: config.character.map_or_else(
            || DEFAULT_CANDIDATES.to_vec(),
            |hash| {
                let mut list = vec![hash];
                list.extend(DEFAULT_CANDIDATES.iter().copied().filter(|other| *other != hash));
                list
            },
        ),
        config,
        receipt: None,
        phase: Phase::Start,
        phase_started: 0,
        last_timer: 0,
        seq: 0,
        player: EntityRef::NONE,
        player_character: None,
        route: Vec::new(),
        candidate: 0,
        character: None,
        ped: EntityRef::NONE,
        spawn_already_existed: false,
        walk_task_sent: false,
        saw_walking: false,
        saw_running: false,
        max_speed: 0.0,
        replay_index: 0,
        replay_start_position: [0.0; 3],
        despawn_method: "none",
        spawn_failures: Vec::new(),
        finished: false,
    }
}

pub(crate) fn enter(&mut self, phase: Phase, timer: u32) {
    self.phase = phase;
    self.phase_started = timer;
}

pub(crate) fn elapsed(&self, timer: u32) -> u32 {
    timer.wrapping_sub(self.phase_started)
}

pub(crate) fn event(&mut self, host: &Host, timer: u32, kind: &str, fields: &str) {
    self.last_timer = timer;
    let escape = |text: &str| json_escape(text);
    let json = format!(
        "{{\"seq\":{},\"timer\":{},\"phase\":\"{}\",\"kind\":\"{}\",\"mod\":\"{}\",\"version\":\"{}\"{}}}",
        self.seq,
        timer,
        self.phase.name(),
        escape(kind),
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
        &format!(
            "\"code\":\"{}\",\"detail\":\"{}\"",
            json_escape(code),
            json_escape(detail)
        ),
    );
    self.enter(Phase::Done, timer);
}

pub(crate) fn start(&mut self, host: &Host, timer: u32) {
    self.enter(Phase::FindPlayer, timer);
    let about = host.about();
    let fields = format!(
        "\"mutation\":{},\"verified_natives\":{},\"capabilities\":{},\"host\":\"{}\",\"host_version\":\"{}\"",
        host.mutation_allowed(),
        host.verified_natives(),
        about.map_or(0, |about| about.capabilities),
        json_escape(about.map_or("", |about| about.name.as_str())),
        json_escape(about.map_or("", |about| about.version.as_str())),
    );
    self.event(host, timer, "start", &fields);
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
            "set VI_COMPANION_MUTATION=1 for the probe run",
        );
    }
}

pub(crate) fn find_player(&mut self, game: &mut NativeContext<'_>, host: &Host, timer: u32) {
    if self.elapsed(timer) > 120_000 {
        self.blocked(host, timer, "no_player", "no protagonist appeared within 120 s");
        return;
    }
    if game.predicate(Native::GetIsLoadingScreenActive).unwrap_or(true) {
        return;
    }
    if game
        .predicate(Native::IsCinematicCamRendering)
        .unwrap_or(false)
    {
        return;
    }
    let ped = match game.player_ped_id() {
        Ok(ped) => ped,
        Err(error) => {
            self.event(
                host,
                timer,
                "player_pending",
                &format!("\"error\":\"{}\"", json_escape(&error.to_string())),
            );
            return;
        }
    };
    if ped.is_none() {
        return;
    }
    match game.does_entity_exist(ped) {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            self.event(
                host,
                timer,
                "player_pending",
                &format!("\"error\":\"{}\"", json_escape(&error.to_string())),
            );
            return;
        }
    }
    self.player = ped;
    self.player_character = game
        .get_player_index()
        .and_then(|index| game.get_player_character_name_hash(index))
        .ok();
    let at = match game.get_entity_coords(ped) {
        Ok(at) if at.x.abs() > 1.0 || at.y.abs() > 1.0 => at,
        _ => return,
    };
    self.event(
        host,
        timer,
        "player",
        &format!(
            "\"ped\":{},\"character\":{},\"position\":{},\"loading\":{},\"cinematic\":{}",
            ped.host_token(),
            self.player_character
                .map_or_else(|| "null".to_string(), |hash| hash.to_string()),
            position_json(at),
            game.predicate(Native::GetIsLoadingScreenActive).unwrap_or(false),
            game.predicate(Native::IsCinematicCamRendering).unwrap_or(false),
        ),
    );
    self.route.clear();
    self.enter(Phase::Record, timer);
}
}
