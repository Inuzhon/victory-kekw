use super::*;

/// A scripted key's virtual key: a letter, a digit, or `Enter`, `Esc`,
/// `Tab`, `Back`, `Up`, `Down`, `Left`, `Right`.
pub(crate) fn key_code(name: &str) -> Option<u8> {
    Some(match name.trim() {
        "Enter" => 0x0D,
        "Esc" => 0x1B,
        "Tab" => 0x09,
        "Back" => 0x08,
        "Up" => 0x26,
        "Down" => 0x28,
        "Left" => 0x25,
        "Right" => 0x27,
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => k.as_bytes()[0].to_ascii_uppercase(),
        _ => return None,
    })
}

/// `VICTORY_KEYS_FROM=world`: scripted keys count from the world's first
/// frame (the first of 500 draws or more, `victory_gpu::world_since`)
/// instead of from when input starts, and none is pressed before it. A
/// route then begins at the same place whatever the loading took.
pub(crate) fn from_world() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_KEYS_FROM").is_ok_and(|v| v.trim().eq_ignore_ascii_case("world"));
        if on {
            tracing::info!("scripted keys count from the world's first frame (VICTORY_KEYS_FROM=world)");
        }
        on
    })
}

/// What `VICTORY_KEYS` times count from: when input started, or with
/// [`from_world`] the world's first frame (none before it).
pub(crate) fn script_base(start: Instant, world: Option<Instant>, from_world: bool) -> Option<Instant> {
    if from_world { world } else { Some(start) }
}

/// Debugging aid: `VICTORY_KEYS=<seconds>:<key>,...` holds each key for
/// 0.2 s that long after input starts (`<from>-<to>:<key>`: all that
/// time; with `VICTORY_KEYS_FROM=world`, after the world's first frame),
/// with or without focus. Keys as [`key_code`] names them (the stand-in
/// pad's table maps them to buttons). Also the keys of [`live`]
/// (`VICTORY_KEYS_FILE`).
pub(crate) fn scripted() -> Vec<u8> {
    static SCRIPT: LazyLock<(Instant, Vec<(Duration, Duration, u8)>)> = LazyLock::new(|| {
        let list = std::env::var("VICTORY_KEYS").unwrap_or_default();
        let keys = list.split(',').filter_map(|entry| {
            let (at, key) = entry.split_once(':')?;
            let vk = key_code(key)?;
            let time = |t: &str| Duration::try_from_secs_f64(t.trim().parse().ok()?).ok();
            let (from, to) = match at.split_once('-') {
                Some((from, to)) => (time(from)?, time(to)?),
                None => (time(at)?, time(at)? + Duration::from_millis(200)),
            };
            Some((from, to, vk))
        });
        (Instant::now(), keys.collect())
    });
    let (start, keys) = &*SCRIPT;
    let mut down: Vec<u8> = match script_base(*start, victory_gpu::world_since(), from_world()) {
        Some(base) => {
            let now = base.elapsed();
            keys.iter().filter(|&&(from, to, _)| (from..to).contains(&now)).map(|&(_, _, vk)| vk).collect()
        }
        None => Vec::new(),
    };
    for vk in live() {
        if !down.contains(&vk) {
            down.push(vk);
        }
    }
    down.retain(|&vk| !victory_mods::input::key_captured(vk));
    down
}

/// A key [`live`] holds: from `from` for `hold`.
pub(crate) struct LiveKey {
    pub(crate) from: Instant,
    pub(crate) hold: Duration,
    pub(crate) vk: u8,
}

/// One line of `VICTORY_KEYS_FILE`: `<key> [<hold s> [<after s>]]`, held
/// 0.2 s by default, starting `after` seconds after it is read (0 by
/// default). `None` for a line that says nothing of the kind.
pub(crate) fn live_line(line: &str, read: Instant) -> Option<LiveKey> {
    let mut words = line.split_whitespace();
    let vk = key_code(words.next()?)?;
    let mut seconds = || words.next().and_then(|w| w.parse::<f64>().ok()).and_then(|s| Duration::try_from_secs_f64(s).ok());
    let hold = seconds().unwrap_or(Duration::from_millis(200)).min(Duration::from_secs(60));
    let after = seconds().unwrap_or_default().min(Duration::from_secs(600));
    Some(LiveKey { from: read + after, hold, vk })
}

/// Debugging aid for a driver outside the process:
/// `VICTORY_KEYS_FILE=<file>`, a text file the driver appends lines to
/// while the title runs, each `<key> [<hold seconds> [<after seconds>]]`
/// (keys as [`key_code`] names them), e.g. `Enter`, `W 3` (walk ahead for
/// three seconds) or `Enter 0.2 5`. A thread of ours reads what was
/// appended every 50 ms; lines in the file before the run are skipped.
/// With or without focus, as [`scripted`]; not held back by
/// `VICTORY_KEYS_FROM` (a driver passes the menus this way). The keys
/// held now.
pub(crate) fn live() -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::Mutex;
    static KEYS: Mutex<Vec<LiveKey>> = Mutex::new(Vec::new());
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let Some(path) = std::env::var_os("VICTORY_KEYS_FILE") else { return };
        tracing::info!(file = %std::path::Path::new(&path).display(), "keys are read from a file as it grows (VICTORY_KEYS_FILE)");
        let _ = std::thread::Builder::new().name("victory-keys-file".into()).spawn(move || {
            // Skip what is there already.
            let mut at = std::fs::metadata(&path).map_or(0, |m| m.len());
            let mut rest = String::new();
            loop {
                std::thread::sleep(Duration::from_millis(50));
                let Ok(mut file) = std::fs::File::open(&path) else { continue };
                let len = file.metadata().map_or(0, |m| m.len());
                if len < at {
                    // Emptied or replaced: read it from the start.
                    at = 0;
                    rest.clear();
                }
                if len == at || file.seek(SeekFrom::Start(at)).is_err() {
                    continue;
                }
                let mut bytes = Vec::new();
                let Ok(n) = file.read_to_end(&mut bytes) else { continue };
                at += n as u64;
                rest.push_str(&String::from_utf8_lossy(&bytes));
                let read = Instant::now();
                // Whole lines only; a line still being written waits.
                let Some(end) = rest.rfind('\n') else { continue };
                let lines: String = rest.drain(..=end).collect();
                let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
                for line in lines.lines().filter(|l| !l.trim().is_empty()) {
                    match live_line(line, read) {
                        Some(key) => keys.push(key),
                        None => tracing::warn!(line, "VICTORY_KEYS_FILE: not a key line"),
                    }
                }
            }
        });
    });
    let now = Instant::now();
    let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
    keys.retain(|k| now < k.from + k.hold);
    keys.iter().filter(|k| k.from <= now).map(|k| k.vk).collect()
}
