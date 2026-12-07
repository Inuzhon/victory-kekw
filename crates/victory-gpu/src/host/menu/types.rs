use super::*;

/// A setting: the variable, its name in the menu, the values it takes
/// (`""`: not set, the build's own default), and whether a change applies at once.
pub(crate) struct Item {
    pub(super) var: &'static str,
    pub(super) label: &'static str,
    pub(super) values: &'static [(&'static str, &'static str)],
    pub(super) live: bool,
}

pub(crate) struct Buffers {
    pub(super) format: DXGI_FORMAT,
    pub(super) size: (u32, u32),
    pub(super) pitch: u32,
    pub(super) card: ID3D12Resource,
    pub(super) used: bool,
}

#[derive(Default)]
pub(crate) struct Overlay {
    pub(super) buffers: Option<Buffers>,
    pub(super) failed_at: Option<(DXGI_FORMAT, (u32, u32))>,
}

pub(crate) struct Target<'a> {
    pub(super) host: &'a Host,
    pub(super) list: &'a HostList,
    pub(super) back: &'a ID3D12Resource,
    pub(super) format: DXGI_FORMAT,
}

/// The menu of a presenter.
pub(crate) struct Menu {
    /// The values chosen, by item (as at start until changed).
    pub(super) values: Vec<String>,
    /// The values at start, then at the last save: [`Menu::save`] writes what differs.
    pub(super) started: Vec<String>,
    /// The values at start, never changed: one the list lacks stays in [`Menu::change`]'s cycle.
    pub(super) launched: Vec<String>,
    /// The line picked: an item, or an action after them.
    pub(super) at: usize,
    pub(super) note: String,
    pub(super) changed: bool,
    pub(super) overlay: Overlay,
    pub(super) fps_overlay: Overlay,
    pub(super) fps_text: String,
    /// The saves in `Saves` that can be imported (read when the menu opens), and the line
    /// picked in their list (`imports.len()`: the line back), shown while `picking`.
    pub(super) imports: Vec<String>,
    pub(super) import_at: usize,
    pub(super) picking: bool,
    /// The key bindings list, while it is shown.
    pub(super) binds: Option<binds::Binds>,
    pub(super) mods: Option<mods::Page>,
    pub(super) environment: Option<environment::Environment>,
    pub(super) window: usize,
    pub(super) hud: [Option<&'static str>; 3],
    /// Swap-chain dimensions captured by `draw`.
    pub(super) backbuffer: (u32, u32),
    /// Last mapped swap-chain cursor position, so stationary cursor doesn't fight Up/Down.
    pub(super) last_cursor: Option<(u32, u32)>,
}


/// What the start a restart asks for does before the game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Then {
    /// Nothing: the game at once.
    Play,
    /// Makes every shader first (`VICTORY_PRELOAD=1`, for that start alone).
    Preload,
    /// Deletes the shaders and pipelines made so far first (`VICTORY_CLEAR_SHADERS=1`, for that
    /// start alone).
    ClearShaders,
}

#[derive(Clone, Copy)]
pub(crate) enum MenuKey {
    Keyboard(u16),
    Pad(u16),
    Text(u16),
}


pub(crate) const PREVIOUS_CATEGORY: u16 = b'Q' as u16;

pub(crate) const NEXT_CATEGORY: u16 = b'E' as u16;

/// The action that preloads shaders, and what is said of it while it is picked.
pub(crate) const PRELOAD: usize = 0;

pub(crate) const ABOUT_PRELOAD: [&str; 3] = [
    "MAKES EVERY SHADER AHEAD, THEN STARTS THE GAME AGAIN.",
    "TAKES A WHILE: MAYBE A LONG TIME, DEPENDING ON HARDWARE.",
    "A LATER UPDATE OF THIS BUILD MAY NEED A NEW PRELOAD.",
];

/// The action that deletes the shaders and pipelines made so far (`VICTORY_CLEAR_SHADERS=1` at
/// the start it asks for, `victory clear-shaders`), and what is said of it while it is picked.
pub(crate) const CLEAR: usize = 1;

// The first start after a clear may draw without parts of the picture (a head, in a
// test of the same clear on an RTX 4070: pipelines not made yet, as on a fresh
// install); the next start, or a preload, has them (#629).
pub(crate) const ABOUT_CLEAR: [&str; 3] = [
    "DELETES THE SHADERS AND PIPELINES MADE SO FAR AND RESTARTS.",
    "THE FIRST START AFTER IT MAY MISS PARTS OF THE PICTURE:",
    "START ONCE MORE, OR PRELOAD SHADERS. SAVES ARE KEPT.",
];

/// The note after the first Enter on it: the second one does it.
pub(crate) const CONFIRM_CLEAR: &str = "ENTER AGAIN: SAVE, CLOSE THE GAME AND CLEAR SHADERS";

/// The line that sets every setting back to the play defaults.
pub(crate) const RESET: usize = 2;

/// The actions that export and import the game's save (`crate::save_share`), and what is said
/// of them while they are picked.
pub(crate) const EXPORT: usize = 3;

pub(crate) const IMPORT: usize = 4;

pub(crate) const ABOUT_EXPORT: [&str; 3] = [
    "MAKES A ZIP OF YOUR SAVE IN THE SAVES FOLDER.",
    "SAVES IS BESIDE THE GAME OR UNDER PORTABLE DATA.",
    "YOUR SAVE STAYS AS IT IS. GAME SETTINGS ARE LEFT OUT.",
];

pub(crate) const ABOUT_IMPORT: [&str; 3] = [
    "PUT A SAVE ZIP INTO THE SAVES FOLDER AND PRESS ENTER.",
    "SAVES IS BESIDE THE GAME OR UNDER PORTABLE DATA.",
    "PICK IT FROM THE LIST. YOUR GAME SETTINGS ARE KEPT.",
];

/// The list IMPORT SAVE opens: the saves in `Saves`, then a line back to the settings.
pub(crate) const PICK_NONE: &str = "Put a save ZIP into the Saves folder to import it.";

pub(crate) const PICK_BACK: &str = "Back to Saves";

pub(crate) const ABOUT_PICK: [&str; 3] = [
    "THE SAVE ZIPS IN THE SAVES FOLDER, NEWEST FIRST.",
    "ENTER TWICE: THE GAME RESTARTS WITH THE SAVE PICKED.",
    "YOUR OLD SAVE IS ZIPPED INTO SAVES FIRST, SO IT IS KEPT.",
];

/// The note after the first Enter on a save in the list: the second one imports it.
pub(crate) const CONFIRM_IMPORT: &str = "ENTER AGAIN: IMPORT IT AND RESTART THE GAME";

/// The setting that turns MFG Unlocker on, and what is said of it while it is picked.
pub(crate) const MFG: &str = "VICTORY_MFG_UNLOCKER";

/// The setting that forces 3x DLSS frame generation on an RTX 40 card through MFG Unlocker, and
/// what is said of it while it is picked.
pub(crate) const FORCE_MFG: &str = "VICTORY_FORCE_MFG_RTX40";

pub(crate) const ABOUT_FORCE_MFG: [&str; 3] = [
    "RTX 40: 3X DLSS FRAME GEN THROUGH MFG UNLOCKER (A MOD).",
    "NO FLIP METERING ON RTX 40: PACING IS LESS EVEN THAN 2X.",
    "IF THE CARD GIVES FEWER, 2X STAYS. APPLIES AT NEXT START.",
];

pub(crate) const ABOUT_MFG: [&str; 3] = [
    "A MOD, NOT OURS: DLSS FRAME GEN ON RTX 20 AND 30 CARDS.",
    "ON: DOWNLOADED FROM ITS GITHUB, RUN WITH DLSS FRAME GEN.",
    "NVIDIA DOES NOT SUPPORT IT. IF THE GAME FAILS, TURN IT OFF.",
];

/// The DLSS setting, and what is said while it is picked on in a start without NVIDIA's files.
pub(crate) const DLSS: &str = "VICTORY_MENU_DLSS";

pub(crate) const ABOUT_NO_DLSS: [&str; 3] = [
    "NVIDIA DLSS FILES MISSING (ABOUT 70 MB FROM NVIDIA).",
    "IN VICTORY PLAY, SAVE AND RESTART NOW TO DOWNLOAD.",
    "FOR THE SCRIPT LAUNCHER, RUN GET-NVIDIA-DLSS.CMD.",
];

/// Frame generation that this run did not start with: it is made ready only at a start with it
/// on (a start with it ready but off held some PCs at 14 fps, #515, #574), so turning it on takes
/// a restart; a run started with it on changes it, or turns it off, live.
pub(crate) const ABOUT_FRAMEGEN_RESTART: [&str; 3] = [
    "RESTART REQUIRED TO ENABLE FRAME GENERATION: THIS RUN",
    "STARTED WITHOUT IT. SAVE AND RESTART NOW TURNS IT ON.",
    "AFTER THAT IT CHANGES, OR TURNS OFF, LIVE.",
];

pub(crate) const FRAMEGEN: &str = "VICTORY_MENU_FRAMEGEN";

pub(crate) const WINDOW_MODE: &str = "VICTORY_FULLSCREEN";

/// The console, and the picture row of each: only the one of the console picked is shown.
pub(crate) const CONSOLE: &str = "VICTORY_MENU_CONSOLE";

pub(crate) const X_RES: &str = "VICTORY_MENU_RES";

pub(crate) const S_RES: &str = "VICTORY_MENU_S_RES";

/// The Series S scene sizes and the DLSS mode of each (the picture is 1920x1080). Only DLSS
/// changes it: the title's own FidelityFX path from 540 stopped it at the start (0xc0000094,
/// a division by zero in the title, 2026-11-28), so with DLSS off the scene stays at 720.
/// No 1080 and no DLAA: with its scene at 1920x1080 the Series S title stops during the boot
/// screens (`streamline::Mode::on_console`, #707, #710).
pub(crate) const S_MODES: [(&str, &str); 4] = [("720", "quality"), ("626", "balanced"), ("540", "performance"), ("360", "ultraperformance")];

pub(crate) const ABOUT_S_RES: [&str; 3] = [
    "THE SIZE THE GAME RENDERS AT. THE PICTURE IS 1920X1080.",
    "OTHER THAN 720 NEEDS DLSS: 720 QUALITY, 626 BALANCED, 540",
    "PERFORMANCE, 360 ULTRA PERF. NO DLAA: IT STOPS THE GAME.",
];

/// The note after the first Enter on it: the second one does it.
pub(crate) const CONFIRM_PRELOAD: &str = "ENTER AGAIN: SAVE, CLOSE THE GAME AND PRELOAD";

/// The card the game runs on (`VICTORY_ADAPTER`, a part of its name; empty: the one the monitor
/// is plugged into, else the one with the most memory). Read at the start: a change restarts.
pub(crate) const ADAPTER: &str = "VICTORY_ADAPTER";

pub(crate) const ON_UNSET: &[(&str, &str)] = &[("1", "ON"), ("", "OFF")];

pub(crate) const UNSET_ON: &[(&str, &str)] = &[("", "OFF"), ("1", "ON")];

pub(crate) const STAGES: &[(&str, &str)] = &[("2", "2"), ("1", "1"), ("0", "0 OFF")];

pub(crate) const ABOUT_SHADOW_LIFT: [&str; 3] = [
    "BRIGHTENS DARK SCENE PIXELS BEFORE THE INTERFACE.",
    "0% IS OFF, 100% IS THE MAXIMUM GRAY LIFT.",
    "APPLIES LIVE AND SAVES WITHOUT RESTARTING.",
];

/// The first value of each is what the launcher starts with.
#[rustfmt::skip]
pub(crate) const ITEMS: &[Item] = &[
    // At the top: what holds the frame rate back, and what helps (panel.rs, `Advisor`; F2).
    Item { var: "VICTORY_ADVISOR", label: "Performance advisor (F2)", values: &[("0", "OFF"), ("1", "ON")], live: true },
    // The launcher's own choices.
    Item { var: "VICTORY_MENU_DLSS", label: "DLSS", values: &[("quality", "QUALITY"), ("balanced", "BALANCED"), ("performance", "PERFORMANCE"), ("ultraperformance", "ULTRA PERFORMANCE"), ("dlaa", "DLAA (NATIVE)"), ("off", "OFF")], live: false },
    Item { var: "VICTORY_MENU_FRAMEGEN", label: "Frame generation", values: &[("0", "OFF"), ("2", "2X"), ("3", "3X"), ("4", "4X"), ("5", "5X"), ("6", "6X (MOST)")], live: false },
    // DLSS Frame Generation where it runs (RTX 40 and later), else AMD's FSR 3 (2X only).
    Item { var: "VICTORY_MENU_FG_TYPE", label: "Frame generation provider", values: &[("auto", "AUTO"), ("dlss", "DLSS"), ("fsr", "FSR 3 (OLDER CARDS)"), ("fsr4", "FSR 4 (EXPERIMENTAL)")], live: false },
    // Frame generation paused while the title works a Bink movie. In the world it does that
    // about every frame, so ON leaves frame generation off for the whole game (streamline.rs).
    Item { var: "VICTORY_MOVIE_GATE", label: "Pause frame generation in movies", values: UNSET_ON, live: false },
    // Someone else's mod (apps\victory\src\play.rs): downloaded at the next start, then loaded.
    Item { var: MFG, label: "MFG Unlocker mod", values: UNSET_ON, live: false },
    Item { var: FORCE_MFG, label: "Force 3× on RTX 40", values: UNSET_ON, live: false },
    Item { var: "VICTORY_MENU_FPS", label: "Frame rate cap", values: &[("1000", "NONE"), ("120", "120"), ("60", "60"), ("30", "30 (THE GAME)")], live: false },
    Item { var: "VICTORY_FPS_LINE", label: "FPS counter", values: &[("1", "ON"), ("0", "OFF")], live: true },
    Item { var: "VICTORY_PANEL", label: "Statistics panel (F3)", values: &[("0", "OFF"), ("1", "ON")], live: true },
    Item { var: WINDOW_MODE, label: "Display mode", values: &[("", "Windowed"), ("1", "Borderless"), ("stretch", "Fill screen")], live: false },
    Item { var: "VICTORY_CONTROLS", label: "Input prompts", values: &[("", "AUTO"), ("keyboard", "KEYBOARD"), ("gamepad", "GAMEPAD"), ("dualsense", "DUALSENSE (NATIVE)")], live: false },
    Item { var: "VICTORY_MOUSE_CAPTURE", label: "Mouse capture", values: UNSET_ON, live: false },
    // Keys and sensitivity in bindings.ini in %LOCALAPPDATA%\victory (apps\victory\src\play.rs).
    Item { var: "VICTORY_MNK", label: "Mouse and keyboard", values: UNSET_ON, live: false },
    Item { var: BINDS, label: "Key bindings", values: &[("", "ENTER OPENS")], live: false },
    Item { var: "VICTORY_VEHICLE_AUTO_CENTER", label: "Vehicle camera auto-centre", values: UNSET_ON, live: true },
    Item { var: "VICTORY_IME_ENGLISH", label: "English keyboard layout", values: UNSET_ON, live: false },
    // The PC's cards (`adapters`): the list here is only a stand-in.
    Item { var: ADAPTER, label: "GPU", values: &[("", "AUTO")], live: false },
    Item { var: "VICTORY_MENU_CONSOLE", label: "Console profile", values: &[("series-x", "SERIES X"), ("series-s", "SERIES S (FASTER)")], live: false },
    Item { var: X_RES, label: "Series X resolution", values: &[("1440", "2560X1440"), ("1080to1440", "1080P TO 1440P"), ("4k", "3840X2160")], live: false },
    // In place of SERIES X PICTURE when CONSOLE is Series S.
    Item { var: S_RES, label: "Series S resolution", values: &[("720", "1280X720 (THE GAME)"), ("626", "1113X626"), ("540", "960X540"), ("360", "640X360 (FASTEST)")], live: false },
    // The layer's switches.
    // AUTO = what NVIDIA's own override recommends per the mode the picture
    // is actually upscaled at (M for performance, L for ultra performance,
    // K for the rest); DEFAULT is the model the game ships with.
    Item { var: "VICTORY_DLSS_PRESET", label: "DLSS model", values: &[("", "DEFAULT"), ("auto", "AUTO (BY MODE)"), ("k", "K"), ("j", "J"), ("m", "M"), ("l", "L")], live: false },
    Item { var: "VICTORY_AMBIENT", label: "Light estimate", values: &[("0.8", "0.8"), ("1", "1"), ("0.5", "0.5"), ("", "OFF")], live: false },
    Item { var: "VICTORY_SHADOW_LIFT", label: "Gray shadow lift", values: &[("0", "0% (OFF)"), ("0.03", "10%"), ("0.06", "20%"), ("0.09", "30%"), ("0.12", "40%"), ("0.15", "50%"), ("0.18", "60%"), ("0.21", "70%"), ("0.24", "80%"), ("0.27", "90%"), ("0.3", "100% (MAX)")], live: true },
    Item { var: "VICTORY_PROBE_NEUTRAL", label: "Neutral probe light", values: &[("0.3", "ON"), ("0", "OFF")], live: false },
    Item { var: "VICTORY_AMBIENT_SPECULAR", label: "Reflection estimate", values: ON_UNSET, live: false },
    Item { var: "VICTORY_AMBIENT_AIR", label: "Fog light cap", values: &[("1", "1"), ("1.5", "1.5"), ("2", "2"), ("", "NONE")], live: false },
    Item { var: "VICTORY_BVH_BUILDER", label: "Ray tracing", values: UNSET_ON, live: false },
    // Being measured: off by default (crate::hwrt).
    Item { var: "VICTORY_HW_RT", label: "Hardware ray tracing", values: UNSET_ON, live: false },
    // Left out by default on 32-lane hosts to avoid dark blocks underwater (#739);
    // "1" (ON) runs them for testing.
    Item { var: "VICTORY_WATER_LIGHT", label: "Water lighting", values: UNSET_ON, live: false },
    Item {
        var: "VICTORY_LEAVE_OUT",
        label: "Face geometry and heat haze",
        values: &[
            ("731a39171b568298", "FACE ONLY"),
            ("02384a60fda6f2d0,731a39171b568298", "LEFT OUT"),
            ("", "RUN BOTH"),
        ],
        live: false,
    },
    Item { var: "VICTORY_EARLY_DEPTH", label: "Early depth test", values: ON_UNSET, live: false },
    Item { var: "VICTORY_WC_NO_BACK", label: "Skip large GPU readbacks", values: ON_UNSET, live: false },
    Item { var: "VICTORY_SOFT_VIEWS", label: "Soft memory views", values: &[("copies", "ON"), ("", "OFF")], live: false },
    Item { var: "VICTORY_TEXTURE_NO_WAIT", label: "Skip texture waits", values: ON_UNSET, live: false },
    Item { var: "VICTORY_PAINTED_EVERY", label: "Repainted textures", values: &[("", "OFF"), ("1", "EVERY FRAME"), ("4", "EVERY 4 FRAMES")], live: false },
    Item { var: "VICTORY_RELAY", label: "GPU relay", values: STAGES, live: false },
    Item { var: "VICTORY_CARD_STEPS", label: "GPU passes", values: STAGES, live: false },
    Item { var: "VICTORY_PLACED_FILLS", label: "Constants after placed copies", values: UNSET_ON, live: false },
    Item { var: "VICTORY_NARROW_BARRIERS", label: "Narrow GPU barriers", values: UNSET_ON, live: false },
    Item { var: "VICTORY_INDIRECT_BATCH", label: "Batch indirect draws", values: STAGES, live: false },
    Item { var: "VICTORY_CARD_BUFFERS_MIN_KB", label: "GPU buffer compare threshold (KB)", values: &[("64", "64"), ("1024", "1024")], live: false },
    Item { var: "VICTORY_PORT_CONSTANTS", label: "In-place constants heap", values: UNSET_ON, live: false },
    // THIN records the title's list calls on our threads: switches for it and for what goes with it.
    // Faces without skin come from the first start, before the pipelines are made, with THIN on or off
    // (PR 66: RTX 5070, 5070 Ti and 5080); on a Ryzen 5 9600X with an RTX 5080 THIN was the faster
    // (23.6 frames a second against 21.1, warm cache). Frame generation needs the line of submissions:
    // without THIN, ASYNC SUBMIT gives it.
    Item { var: "VICTORY_THIN", label: "Thin command lists", values: ON_UNSET, live: false },
    Item { var: "VICTORY_JOIN_PARTS", label: "Join command list parts", values: &[("8", "8"), ("", "1 (OFF)")], live: false },
    Item { var: "VICTORY_ASYNC_SUBMIT", label: "Async submission", values: UNSET_ON, live: false },
];

/// What the action lines without a note of their own do.
pub(crate) const ABOUT_SAVE_RESTART: [&str; 3] = [
    "SAVES THESE SETTINGS AND STARTS THE GAME AGAIN WITH THEM.",
    "PROGRESS SINCE YOUR LAST GAME SAVE IS LOST.",
    "",
];

pub(crate) const ABOUT_SAVE_NEXT: [&str; 3] = [
    "SAVES THESE SETTINGS FOR THE NEXT START. EACH CHANGE IS",
    "SAVED AS YOU MAKE IT TOO: THIS ONLY MAKES SURE.",
    "",
];

pub(crate) const ABOUT_RESET: [&str; 3] = [
    "DELETES YOUR SAVED SETTINGS: THE LAUNCHER DEFAULTS COME",
    "BACK AT THE NEXT START. YOUR GAME SAVES ARE KEPT.",
    "",
];

pub(crate) const ABOUT_CLOSE: [&str; 3] = [
    "CLOSES THIS MENU. CHANGES ARE SAVED AS YOU MAKE THEM.",
    "",
    "",
];

pub(crate) const ABOUT_SAVE_QUIT: [&str; 3] = [
    "SAVES THESE SETTINGS AND CLOSES THE GAME.",
    "PROGRESS SINCE YOUR LAST GAME SAVE IS LOST.",
    "",
];

/// The lines after the settings; the three that save are the last.
pub(crate) const ACTIONS: [&str; 11] = [
    "Preload shaders and restart",
    "Clear shader cache and restart",
    "Restore launch defaults",
    "Export save",
    "Import save",
    "Close settings",
    "Save and exit game",
    "Save and restart game",
    "Save for next start",
    mods::TITLE,
    "Open environment",
];

pub(crate) const MODS: usize = 9;

pub(crate) const ENVIRONMENT: usize = 10;

pub(crate) const ABOUT_MODS: [&str; 3] = ["LUA PACKAGES AND PALMHOOK COMPANIONS.", "CHOOSE WHICH MODS TO USE AT THE NEXT START.", ""];

pub(crate) const ABOUT_ENVIRONMENT: [&str; 3] = ["Edit local VICTORY_ settings in .env.", "Changes apply on the next launch.", ""];

/// The line that closes the menu, and the lines that save: and close the game, and start it
/// again, and no more.
pub(crate) const CLOSE: usize = 5;

pub(crate) const SAVE_QUIT: usize = 6;

pub(crate) const SAVE_RESTART: usize = 7;

pub(crate) const SAVE_NEXT: usize = 8;

/// The line under MOUSE AND KEYBOARD that opens the list of key bindings ([`binds`]):
/// a setting of one value, never saved.
pub(crate) const BINDS: &str = "VICTORY_MENU_KEY_BINDINGS";

pub(crate) const BINDS_BACK: &str = "Back to Controls";

pub(crate) const BINDS_OFF: &str = "TURN ON MOUSE AND KEYBOARD AND RESTART FIRST";

/// A wait for a key ended because another program came in front ([`binds::Heard::Lost`]).
pub(crate) const BINDS_LOST: &str = "NOT CHANGED: THE GAME WINDOW WAS NOT IN FRONT";

pub(crate) const ABOUT_BINDS: [&str; 3] = [
    "THE KEY OR MOUSE BUTTON PRESSED REPLACES THE LINE KEYS.",
    "ESC CANCELS. LEFT/RIGHT CHANGES THE SENSITIVITY.",
    "SAVED TO BINDINGS.INI AND USED AT ONCE.",
];

/// The first start of a new victory.exe: the seconds it plays before it starts
/// again by itself (`VICTORY_WARMUP_RESTART`, set by the launcher while the exe
/// has no mark under `%LOCALAPPDATA%\victory\warmed`). On the RTX 5070, every
/// new build's first run stayed at a flat 14 fps (Present ~40 ms) for as long as
/// it ran, and every later run was normal (27-29 fps), even after a first run of
/// 45 seconds; a copy of an exe already run was fast at once (2026-11-27). Likely
/// the driver's cache of the program; not ours to fix, so it is run through once.
/// Draws in a frame from which the warm-up's time counts: the game's scenes
/// (loading into the world: about 300, in the world: thousands), not its
/// title screen and menus (about 10).
pub(crate) const SCENE_DRAWS: u64 = 100;


pub(crate) static MENU_KEYS: Mutex<Vec<MenuKey>> = Mutex::new(Vec::new());

pub(crate) static ENV_EDITOR_OPEN: AtomicBool = AtomicBool::new(false);

// A toggle stays pending until the frame has applied it or focus loss cancels it.
// The input sampler can run many times before a single presented frame.
pub(crate) static PAD_TOGGLES: AtomicUsize = AtomicUsize::new(0);

// Invalidate pad events even if a frame has already taken them out of the queue.
pub(crate) static PAD_GENERATION: AtomicUsize = AtomicUsize::new(0);
