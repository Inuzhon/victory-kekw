use super::*;

/// AUTO, then each card of the PC's with 2 GB of its own memory or more (no virtual displays,
/// no integrated GPUs), by its full name.
pub(crate) fn adapters() -> &'static [(&'static str, &'static str)] {
    static ALL: std::sync::OnceLock<&'static [(&'static str, &'static str)]> = std::sync::OnceLock::new();
    ALL.get_or_init(|| {
        let mut all: Vec<(&'static str, &'static str)> = vec![("", "AUTO")];
        #[cfg(windows)]
        // SAFETY: a factory of our own, adapters only described.
        unsafe {
            use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1};
            if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
                for i in 0.. {
                    let Ok(adapter) = factory.EnumAdapters1(i) else { break };
                    let Ok(desc) = adapter.GetDesc1() else { continue };
                    if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || (desc.DedicatedVideoMemory as u64) < (2 << 30) {
                        continue;
                    }
                    let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                    let name = String::from_utf16_lossy(&desc.Description[..len]).trim().to_owned();
                    if all.iter().any(|(v, _)| *v == name) {
                        continue;
                    }
                    let gb = (desc.DedicatedVideoMemory as u64 + (512 << 20)) >> 30;
                    let shown = format!("{} {gb} GB", name.trim_start_matches("NVIDIA ").trim_start_matches("GeForce ").to_ascii_uppercase());
                    all.push((Box::leak(name.into_boxed_str()), Box::leak(shown.into_boxed_str())));
                }
            }
        }
        Box::leak(all.into_boxed_slice())
    })
}

/// What the highlighted line does, in the three lines under the list (the more particular
/// notes, such as [`ABOUT_NO_DLSS`], go first). Every setting has one
/// (`every_line_says_what_it_does`).
pub(crate) fn about_item(var: &str) -> [&'static str; 3] {
    match var {
        "VICTORY_ADVISOR" => [
            "A LINE AT THE TOP SAYS WHAT HOLDS THE FRAME RATE BACK",
            "(THE CARD, THE CPU, SHADERS STILL BEING MADE) AND WHAT",
            "MAY HELP. F2 TURNS IT ON OR OFF WHILE YOU PLAY.",
        ],
        DLSS => [
            "NVIDIA DLSS: THE GAME DRAWS A SMALLER PICTURE AND DLSS",
            "UPSCALES IT. QUALITY LOOKS BEST, PERFORMANCE IS FASTER.",
            "NEEDS AN RTX CARD. OFF: THE PICTURE AS THE GAME DRAWS IT.",
        ],
        FRAMEGEN => [
            "ADDS FRAMES MADE BETWEEN THE GAME FRAMES: SMOOTHER",
            "MOTION, A LITTLE MORE DELAY ON YOUR INPUT. 2X SHOWS TWICE",
            "THE FRAMES. 3X AND MORE NEED AN RTX 50 CARD (OR A MOD).",
        ],
        "VICTORY_MENU_FG_TYPE" => [
            "WHICH FRAME GENERATION: DLSS ON RTX 40 AND LATER, OR",
            "AMD FSR 3 ON OLDER CARDS (2X ONLY). AUTO PICKS THE ONE",
            "YOUR CARD RUNS.",
        ],
        "VICTORY_MOVIE_GATE" => [
            "ON: FRAME GENERATION PAUSES WHILE THE GAME PLAYS A MOVIE.",
            "IN THE WORLD THE GAME WORKS ON A MOVIE NEARLY EVERY FRAME,",
            "SO ON MAY LEAVE FRAME GENERATION OFF THE WHOLE TIME.",
        ],
        "VICTORY_MENU_FPS" => [
            "THE MOST FRAMES A SECOND SHOWN. 30 IS WHAT THE GAME RUNS",
            "AT ON THE CONSOLE. A CAP KEEPS FRAMES EVEN AND THE CARD",
            "COOLER. NONE: AS MANY AS THE PC MAKES.",
        ],
        "VICTORY_FPS_LINE" => [
            "THE LINE AT THE TOP OF THE SCREEN WITH THE FRAME RATE",
            "AND THE TIME EACH FRAME TAKES.",
            "",
        ],
        "VICTORY_PANEL" => [
            "FRAME TIMES, CPU, GPU AND MEMORY, UPDATED ONCE A SECOND.",
            "F3 SHOWS OR HIDES THE PANEL WHILE YOU PLAY.",
            "",
        ],
        WINDOW_MODE => [
            "Borderless fits the game to the monitor and keeps its aspect ratio.",
            "Fill screen stretches the picture to the monitor. Windowed restores the window.",
            "Alt+Enter also switches between windowed and full screen.",
        ],
        "VICTORY_CONTROLS" => [
            "AUTO: CONTROLLER PROMPTS, KEYBOARD ONES WHEN MOUSE AND",
            "KEYBOARD IS ON. GAMEPAD, DUALSENSE: CONTROLLERS ONLY.",
            "KEYBOARD: THE GAME ALWAYS SEES THE KEYBOARD AND MOUSE.",
        ],
        "VICTORY_MOUSE_CAPTURE" => [
            "CAPTURES THE POINTER FOR LEGACY MOUSE INPUT.",
            "NATIVE MOUSE LOOK CAPTURES DURING GAMEPLAY.",
            "F9 RELEASES OR RECAPTURES IT.",
        ],
        "VICTORY_MNK" => [
            "ON: PLAY WITH A KEYBOARD AND MOUSE (THE KEYS ARE IN KEY",
            "BINDINGS), AND THE GAME SHOWS KEYBOARD PROMPTS.",
            "OFF: CONTROLLERS ONLY, WITH CONTROLLER PROMPTS.",
        ],
        BINDS => [
            "ENTER OPENS THE LIST OF ACTIONS AND THEIR KEYS, TO PUT",
            "ANOTHER KEY OR MOUSE BUTTON ON ONE. NEEDS MOUSE AND",
            "KEYBOARD ON.",
        ],
        "VICTORY_VEHICLE_AUTO_CENTER" => [
            "ON: THE GAME SWINGS THE CAMERA BACK BEHIND A VEHICLE",
            "YOU DRIVE. OFF: THE CAMERA STAYS WHERE YOU TURNED IT.",
            "",
        ],
        "VICTORY_IME_ENGLISH" => [
            "ON: AN ENGLISH KEYBOARD LAYOUT IS USED IN THE GAME",
            "WINDOW, SO ANOTHER LANGUAGE INPUT DOES NOT TAKE THE KEYS.",
            "",
        ],
        ADAPTER => [
            "WHICH GRAPHICS CARD RUNS THE GAME, ON A PC WITH MORE",
            "THAN ONE. AUTO LETS WINDOWS AND THE GAME PICK.",
            "",
        ],
        "VICTORY_MENU_CONSOLE" => [
            "WHICH CONSOLE THE GAME RUNS AS. SERIES X: MORE DETAIL AT",
            "A BIGGER SIZE. SERIES S: LESS DETAIL, SMALLER, FASTER ON",
            "SMALLER CARDS.",
        ],
        X_RES => [
            "THE SIZE THE GAME DRAWS AT AS A SERIES X. SMALLER IS",
            "FASTER. 1080P TO 1440P: DRAWN AT 1080P, SHOWN AT 1440P.",
            "",
        ],
        S_RES => ABOUT_S_RES,
        "VICTORY_DLSS_PRESET" => [
            "THE DLSS MODEL THAT UPSCALES. DEFAULT: THE ONE THE GAME",
            "SHIPS WITH. AUTO: WHAT NVIDIA ADVISES FOR THE DLSS MODE.",
            "OR PICK ONE YOURSELF.",
        ],
        "VICTORY_AMBIENT" => [
            "LIGHT FOR PLACES THE GAME LIGHTS WITH ITS RAY TRACING,",
            "MADE WITHOUT IT. HIGHER IS BRIGHTER IN SHADE.",
            "OFF: NONE, SO ROOMS AND SHADOWS ARE DARKER.",
        ],
        "VICTORY_PROBE_NEUTRAL" => [
            "ON: PLAIN GRAY LIGHT WHERE THE LIGHT ESTIMATE HAS NONE,",
            "IN PLACE OF A COLOURED CAST. NO EFFECT WITH RAY TRACING",
            "ON OR LIGHT ESTIMATE OFF.",
        ],
        "VICTORY_AMBIENT_SPECULAR" => [
            "ON: REFLECTIONS GET A STAND-IN FOR WHAT THEY WOULD SHOW,",
            "IN PLACE OF THE SKY. IT CAN TAKE ODD COLOURS: OFF IF",
            "REFLECTIONS LOOK WRONG.",
        ],
        "VICTORY_AMBIENT_AIR" => [
            "THE MOST LIGHT THE FOG AND HAZE MAY HAVE. LOWER KEEPS",
            "FOG FROM GLOWING TOO BRIGHT. NONE: AS THE GAME MAKES IT.",
            "",
        ],
        "VICTORY_BVH_BUILDER" => [
            "THE RAY TRACING OF THE GAME: LIGHT, SHADOWS, REFLECTIONS.",
            "LOOKS BEST, BUT SLOWER, AND IT NEEDS MORE CARD MEMORY.",
            "OFF: LIGHT ESTIMATE STANDS IN.",
        ],
        "VICTORY_HW_RT" => [
            "THE RAYS OF THE GAME ON THE RAY TRACING CORES OF THE CARD.",
            "A TRIAL: IN PLACE OF RAY TRACING ABOVE, NOT WITH IT.",
            "THE RAY TRACING SHADERS ARE TRANSLATED AGAIN.",
        ],
        "VICTORY_WATER_LIGHT" => [
            "ON: THE WATER GETS THE LIGHT OF ITS OWN DEPTH. OFF: THE",
            "WATER IS DARKER AND BLUER, A LITTLE FASTER.",
            "",
        ],
        "VICTORY_LEAVE_OUT" => [
            "FACE ONLY UPDATES FACE GEOMETRY.",
            "LEFT OUT SKIPS FACE RELOCATION AND HEAT HAZE.",
            "RUN BOTH ALSO RUNS THE HEAT HAZE, WHICH CAN SMEAR.",
        ],
        "VICTORY_EARLY_DEPTH" => [
            "ON: PIXELS HIDDEN BEHIND OTHERS ARE DROPPED BEFORE THEY",
            "ARE COLOURED, AS ON THE CONSOLE. FASTER. OFF IS FOR",
            "TESTS.",
        ],
        "VICTORY_WC_NO_BACK" => [
            "ON: WHAT SHADERS WRITE INTO BIG BUFFERS STAYS ON THE",
            "CARD, NOT COPIED BACK TO THE PC EACH FRAME. FASTER.",
            "OFF ONLY TO TEST A MISSING PART OF THE PICTURE.",
        ],
        "VICTORY_SOFT_VIEWS" => [
            "ON: MEMORY THE GAME MAPS TWICE IS KEPT AS COPIES, NOT",
            "AS WINDOWS VIEWS, WHICH FROZE THE GAME AT CUTS.",
            "",
        ],
        "VICTORY_TEXTURE_NO_WAIT" => [
            "ON: A TEXTURE STILL LOADING IS SHOWN WITH WHAT IS THERE,",
            "NOT WAITED FOR. FEWER STALLS, A BLURRY TEXTURE FOR A",
            "MOMENT.",
        ],
        "VICTORY_PAINTED_EVERY" => [
            "TEXTURES THE GAME PAINTS AGAIN WITHOUT SAYING SO ARE",
            "LOOKED AT THIS OFTEN. OFTENER SHOWS CHANGES SOONER,",
            "BUT COSTS TIME. OFF: THE USUAL CHECKS.",
        ],
        "VICTORY_RELAY" => [
            "SENDS THE DRAWING OF THE GAME TO THE CARD FROM A THREAD",
            "OF OURS. HIGHER STAGES ARE FASTER, AND MAY SHOW BROKEN",
            "TRIANGLES ON SOME PCS: LOWER IT IF THEY DO.",
        ],
        "VICTORY_CARD_STEPS" => [
            "STEPS THAT WAITED FOR THE CARD ON THE CPU ARE DONE ON THE",
            "CARD IN ORDER. HIGHER STAGES ARE FASTER: LOWER IT IF",
            "THE PICTURE BREAKS.",
        ],
        "VICTORY_PLACED_FILLS" => [
            "ON: A FILL THAT READS WHAT A COPY JUST WROTE TAKES IT",
            "FROM THE CARD, NOT AFTER A WAIT. FASTER ON SOME PCS.",
            "",
        ],
        "VICTORY_NARROW_BARRIERS" => [
            "ON: THE WAITS BETWEEN GPU WORK COVER ONLY WHAT IS USED,",
            "NOT EVERYTHING. CAN BE FASTER. A TEST: OFF IF THE",
            "PICTURE BREAKS.",
        ],
        "VICTORY_INDIRECT_BATCH" => [
            "DRAWS THE GAME HAS THE CARD WORK OUT ARE SENT IN BATCHES.",
            "HIGHER STAGES BATCH MORE: FASTER. LOWER IT IF PARTS OF",
            "THE PICTURE GO MISSING.",
        ],
        "VICTORY_CARD_BUFFERS_MIN_KB" => [
            "THE SMALLEST GAME BUFFER CHECKED FOR CHANGES ON THE CARD",
            "IN PLACE OF THE CPU. 64 CHECKS MORE OF THEM THERE: LESS",
            "CPU TIME, MORE CARD MEMORY.",
        ],
        "VICTORY_PORT_CONSTANTS" => [
            "ON: THE SMALL GRAPHICS HEAP OF THE GAME LIVES IN CARD",
            "MEMORY IN PLACE, NOT AS COPIES. A TEST: OFF IF THE",
            "PICTURE BREAKS.",
        ],
        "VICTORY_THIN" => [
            "ON: THE DRAWING CALLS OF THE GAME ARE RECORDED ON OUR",
            "THREADS. USUALLY FASTER. FRAME GENERATION NEEDS IT, OR",
            "ASYNC SUBMIT.",
        ],
        "VICTORY_JOIN_PARTS" => [
            "HOW MANY PARTS OF THE GAME WORK ARE SENT TO THE CARD AS",
            "ONE. 8 SENDS FEWER, BIGGER PIECES: LESS CPU TIME.",
            "",
        ],
        "VICTORY_ASYNC_SUBMIT" => [
            "ON: WORK FOR THE CARD IS SENT FROM A THREAD OF OURS, IN",
            "ORDER. LETS FRAME GENERATION RUN WITH THIN LISTS OFF.",
            "",
        ],
        MFG => ABOUT_MFG,
        FORCE_MFG => ABOUT_FORCE_MFG,
        "VICTORY_SHADOW_LIFT" => ABOUT_SHADOW_LIFT,
        _ => [""; 3],
    }
}

pub(crate) fn category_of(row: usize) -> Category {
    let Some(item) = ITEMS.get(row) else {
        return match row - ITEMS.len() {
            EXPORT | IMPORT => Category::Saves,
            MODS => Category::Mods,
            ENVIRONMENT => Category::Environment,
            _ => Category::Maintenance,
        };
    };
    match item.var {
        WINDOW_MODE | ADAPTER | CONSOLE | X_RES | S_RES => Category::Display,
        DLSS | "VICTORY_DLSS_PRESET" | "VICTORY_SHADOW_LIFT" | "VICTORY_WATER_LIGHT" |
        "VICTORY_LEAVE_OUT" => Category::Picture,
        FRAMEGEN | "VICTORY_MENU_FG_TYPE" | "VICTORY_MOVIE_GATE" | MFG | FORCE_MFG |
        "VICTORY_MENU_FPS" | "VICTORY_FPS_LINE" | "VICTORY_PANEL" | "VICTORY_ADVISOR" => Category::Frames,
        "VICTORY_BVH_BUILDER" | "VICTORY_HW_RT" | "VICTORY_AMBIENT" | "VICTORY_PROBE_NEUTRAL" |
        "VICTORY_AMBIENT_SPECULAR" | "VICTORY_AMBIENT_AIR" => Category::Rays,
        "VICTORY_CONTROLS" | "VICTORY_MOUSE_CAPTURE" | "VICTORY_MNK" | BINDS |
        "VICTORY_VEHICLE_AUTO_CENTER" | "VICTORY_IME_ENGLISH" => Category::Controls,
        _ => Category::Performance,
    }
}

pub(crate) fn get(var: &str) -> String {
    std::env::var(var).unwrap_or_default()
}

/// Where the menu saves: the file `VICTORY_MENU_FILE` names (`victory play` sets it); else,
/// however the game was started (a script, another launcher), the one `victory play` reads at
/// every start, `victory-settings.txt` in `VICTORY_HOME` or `%LOCALAPPDATA%\victory`.
pub(crate) fn settings_file() -> Option<std::path::PathBuf> {
    env_path("VICTORY_MENU_FILE").or_else(|| victory_home().map(|home| home.join("victory-settings.txt")))
}

pub(crate) fn env_path(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(std::path::PathBuf::from)
}

/// The per-user home or the launcher-selected portable home.
pub(crate) fn victory_home() -> Option<std::path::PathBuf> {
    env_path("VICTORY_HOME").or_else(|| env_path("LOCALAPPDATA").map(|base| base.join("victory")))
}

pub(crate) fn warmup_seconds() -> Option<u64> {
    get("VICTORY_WARMUP_RESTART").parse().ok().filter(|s| *s > 0)
}

/// Marks this victory.exe as warmed up, whether it went down. Only a
/// written mark can end the warm-up: the launcher arms a new one whenever
/// none exists (`apps/victory/src/play.rs`, `warmup_mark`), so the write's
/// result is what decides whether the restart is safe to do.
pub(crate) fn mark_written(mark: &std::path::Path) -> bool {
    if let Some(dir) = mark.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(mark, "this victory.exe was warmed up (its first start, then a restart)\r\n").is_ok()
}

/// The start's notice lines for the warm-up start ([`warmup_seconds`]).
pub(crate) fn warmup_notice(seconds: u64) -> Vec<String> {
    vec![
        "FIRST START OF THIS VERSION: A ONE-TIME WARM-UP".to_owned(),
        format!("THE GAME RESTARTS BY ITSELF {seconds} SECONDS AFTER IT"),
        "LOADS INTO THE GAME (PRESS A AT THE TITLE SCREEN)".to_owned(),
        "THIS HAPPENS ONCE PER NEW VERSION, AND IS NEEDED:".to_owned(),
        "WITHOUT IT THE FIRST RUN STAYS AT ABOUT 14 FPS".to_owned(),
        String::new(),
    ]
}

/// Starts `command_line` in a console window of its own, with that console's input and output.
/// (`std::process::Command` always hands its child this process's standard handles: the restarted
/// launcher then wrote into the old launcher's pipe and log, not its own window, and kept the old
/// launcher waiting on that pipe.)
pub(crate) fn new_console(command_line: &str, cwd: Option<&std::ffi::OsStr>) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW};
    let mut line: Vec<u16> = command_line.encode_utf16().chain(Some(0)).collect();
    let cwd = cwd.map(|p| p.encode_wide().chain(Some(0)).collect::<Vec<_>>());
    // SAFETY: plain structs, zero is their empty value.
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `line` is a writable, terminated UTF-16 string; no handles inherited; this
    // process's environment. The optional directory stays alive through the call.
    let made = unsafe {
        CreateProcessW(
            std::ptr::null(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NEW_CONSOLE,
            std::ptr::null(),
            cwd.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
            &startup,
            &mut process,
        )
    };
    if made == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the two handles CreateProcessW gave, closed once.
    unsafe {
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    }
    Ok(())
}

/// Whether a change of `item` shows at once. Frame generation does when this run started with
/// it ready (the launcher asks for that whenever Streamline is there).
pub(crate) fn live(item: &Item) -> bool {
    item.live || (item.var == "VICTORY_MENU_FRAMEGEN" && crate::streamline::framegen_live())
}

pub(crate) fn setting_values(item: &Item) -> &'static [(&'static str, &'static str)] {
    let values = item.values();
    if item.var == FRAMEGEN && matches!(crate::streamline::framegen_kind(), Some("FSR 3" | "FSR 4")) {
        &values[..2]
    } else {
        values
    }
}

/// Whether the frame-rate line is shown at the top while the menu is closed
/// (`VICTORY_FPS_LINE=0`: not; the menu changes it).
pub(crate) fn fps_line_on() -> &'static AtomicBool {
    static ON: OnceLock<AtomicBool> = OnceLock::new();
    ON.get_or_init(|| AtomicBool::new(std::env::var_os("VICTORY_FPS_LINE").is_none_or(|v| v != "0")))
}

/// That line: the frames rendered a second and, while frame generation shows more, those shown.
pub(crate) fn fps_line() -> Option<String> {
    if !fps_line_on().load(Ordering::Relaxed) {
        return None;
    }
    // The stats panel has that corner (F3), and says the same.
    if super::super::panel::shown().load(Ordering::Relaxed) {
        return None;
    }
    let fps = f64::from(super::super::METER_FPS_TENTHS.load(Ordering::Relaxed)) / 10.0;
    if fps <= 0.0 {
        return None;
    }
    Some(match crate::streamline::shown_per_frame() {
        1 => format!("FPS: {fps:.1}"),
        per => format!("FPS: {fps:.1}  FG: {:.1}", fps * f64::from(per)),
    })
}

/// The index of `value` among the item's values (an unknown value: shown as
/// itself, at the end).
pub(crate) fn index_of(item: &Item, value: &str) -> Option<usize> {
    if item.var == "VICTORY_SHADOW_LIFT" && value.is_empty() || item.var == WINDOW_MODE && value == "0" {
        return Some(0);
    }
    item.values().iter().position(|(v, _)| *v == value)
}

pub(crate) fn hud_value(var: &str) -> Option<&'static str> {
    let flag = match var {
        "VICTORY_FPS_LINE" => fps_line_on(),
        "VICTORY_PANEL" => super::super::panel::shown(),
        "VICTORY_ADVISOR" => super::super::panel::advisor_shown(),
        _ => return None,
    };
    Some(if flag.load(Ordering::Relaxed) { "1" } else { "0" })
}

/// What the menu shows for `value`: its label, an unknown value as itself,
/// and a value the launcher did not set (a start without play.ps1) as
/// "NOT SET" rather than a blank.
pub(crate) fn shown_value(item: &Item, value: &str) -> String {
    match index_of(item, value) {
        Some(i) => item.values()[i].1.to_owned(),
        None if value.is_empty() => "NOT SET".to_owned(),
        None => value.to_ascii_uppercase(),
    }
}

/// Routes the title window's translated UTF-16 input while the environment editor has focus.
pub fn settings_env_character(unit: u16) -> bool {
    if !ENV_EDITOR_OPEN.load(Ordering::Acquire) { return false; }
    MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner()).push(MenuKey::Text(unit));
    true
}

/// Whether F1 is open, and whether a controller toggle is queued or being processed.
pub fn settings_pad_capture() -> (bool, bool) {
    let pending = PAD_TOGGLES.load(Ordering::Acquire) != 0;
    (crate::SETTINGS_MENU_OPEN.load(Ordering::Relaxed), pending)
}

/// Queue a controller action from GameInput's pad sampler. When the pad loses
/// focus or disconnects, cancel its unconsumed actions. Keyboard events retain
/// their original order in both cases.
pub fn settings_pad_key(key: Option<u16>) {
    let mut keys = MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    match key {
        Some(vk) => {
            if vk == VK_F1 {
                PAD_TOGGLES.fetch_add(1, Ordering::Relaxed);
            }
            keys.push(MenuKey::Pad(vk));
        }
        None => {
            PAD_GENERATION.fetch_add(1, Ordering::Release);
            keys.retain(|key| {
                if matches!(key, MenuKey::Pad(VK_F1)) {
                    PAD_TOGGLES.fetch_sub(1, Ordering::Release);
                }
                !matches!(key, MenuKey::Pad(_))
            });
        }
    }
}

pub(crate) fn focused() -> bool {
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return false;
        }
        GetWindowThreadProcessId(hwnd, Some(&mut process));
    }
    process == std::process::id()
}

/// Keys and mouse buttons pressed, gathered on a thread of their own every 10 ms: a frame
/// lasts 50 ms and more, and a short press or click would fall between two frames.
pub(crate) fn watch_keys() {
    static WATCH: std::sync::Once = std::sync::Once::new();
    WATCH.call_once(|| {
        let _ = std::thread::Builder::new().name("settings menu keys".into()).spawn(|| {
            const WATCHED: [u16; 15] = [VK_F1, VK_F3, VK_UP, VK_DOWN, VK_LEFT, VK_RIGHT, VK_RETURN,
                VK_ESCAPE, VK_LBUTTON, VK_RBUTTON, PREVIOUS_CATEGORY, NEXT_CATEGORY, VK_DELETE, VK_HOME, VK_END];
            let ours = focused();
            let mut was = [false; WATCHED.len()];
            for (i, &vk) in WATCHED.iter().enumerate() {
                // SAFETY: a plain query.
                was[i] = ours && unsafe { GetAsyncKeyState(i32::from(vk)) } < 0;
            }
            loop {
                std::thread::sleep(Duration::from_millis(10));
                let ours = focused();
                let open = Menu::open();
                for (i, &vk) in WATCHED.iter().enumerate() {
                    // SAFETY: a plain query.
                    let down = ours && unsafe { GetAsyncKeyState(i32::from(vk)) } < 0;
                    // SAFETY: Alt+Enter belongs to the title window's full-screen shortcut.
                    let alt_enter = vk == VK_RETURN && unsafe { GetAsyncKeyState(i32::from(VK_MENU)) } < 0;
                    if down && !was[i] && !alt_enter && (open || matches!(vk, VK_F1 | VK_F3)) {
                        if vk == VK_F3 {
                            super::super::panel::shown().fetch_xor(true, Ordering::Relaxed);
                        } else {
                            MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner()).push(MenuKey::Keyboard(vk));
                        }
                    }
                    was[i] = down;
                }
            }
        });
    });
}

/// Maps client-area coordinates `(cx, cy)` inside `(client_w, client_h)` to swap-chain
/// coordinates `(bx, by)` inside `(width, height)`.
pub(crate) fn client_to_backbuffer(cx: i32, cy: i32, client_w: i32, client_h: i32, width: u32, height: u32) -> Option<(u32, u32)> {
    if client_w <= 0 || client_h <= 0 || width == 0 || height == 0 {
        return None;
    }
    if cx < 0 || cy < 0 || cx >= client_w || cy >= client_h {
        return None;
    }
    let bx = ((cx as u64 * u64::from(width)) / client_w as u64) as u32;
    let by = ((cy as u64 * u64::from(height)) / client_h as u64) as u32;
    Some((bx.min(width - 1), by.min(height - 1)))
}


