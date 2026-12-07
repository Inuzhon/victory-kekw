//! The F1 settings menu. F1 shows and hides it while our window has the
//! focus; Q/E pick a section, Up/Down pick a setting, Left/Right change it, Enter runs the line
//! picked (save, save and restart, preload shaders, clear the shader cache,
//! reset, close), Esc closes. Preloading saves, ends this run and has the
//! launcher make every shader before the title starts again
//! (`VICTORY_PRELOAD=1`, `victory preload`); clearing does the same but has it
//! delete the shaders and pipelines made so far instead
//! (`VICTORY_CLEAR_SHADERS=1`, `victory clear-shaders`). Both ask for a second
//! Enter first. While it is
//! shown the title sees no keyboard (`crate::SETTINGS_MENU_OPEN`, read by the
//! input module). By default a pad still works. With `VICTORY_MENU_PAD=1`,
//! press both stick buttons on the physical pad in slot 0 to toggle F1. Use the D-pad to
//! navigate, A to select, and B to go back.
//!
//! A change is saved at once to the file
//! `VICTORY_MENU_FILE` names (`scripts\play-nvidia.ps1` sets it to
//! `victory-settings.txt` in the repository's folder and applies it at every
//! start). Settings marked Live also take effect in the running game. "SAVE AND RESTART" starts the
//! launcher again (`VICTORY_MENU_PLAY`, with `VICTORY_MENU_ARGS`) and ends
//! this run. The `VICTORY_MENU_...` settings are the launcher's own choices
//! (DLSS mode, frame generation, frame rate, console, picture size), which it
//! turns into the layer's switches; the others are the switches themselves.
//!
//! The presenter copies the rendered menu to the centre of its back buffer.

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F3, VK_HOME, VK_LBUTTON,
    VK_LEFT, VK_MENU, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_UP,
};

use super::font::colours;
use super::{Host, HostList, transition};
mod layout;
mod mods;
mod environment;

use layout::{Canvas, Category, Control, Geometry, Hit, Page, ROWS, Row};

const PREVIOUS_CATEGORY: u16 = b'Q' as u16;
const NEXT_CATEGORY: u16 = b'E' as u16;
/// The action that preloads shaders, and what is said of it while it is picked.
const PRELOAD: usize = 0;
const ABOUT_PRELOAD: [&str; 3] = [
    "MAKES EVERY SHADER AHEAD, THEN STARTS THE GAME AGAIN.",
    "TAKES A WHILE: MAYBE A LONG TIME, DEPENDING ON HARDWARE.",
    "A LATER UPDATE OF THIS BUILD MAY NEED A NEW PRELOAD.",
];
/// The action that deletes the shaders and pipelines made so far (`VICTORY_CLEAR_SHADERS=1` at
/// the start it asks for, `victory clear-shaders`), and what is said of it while it is picked.
const CLEAR: usize = 1;
// The first start after a clear may draw without parts of the picture (a head, in a
// test of the same clear on an RTX 4070: pipelines not made yet, as on a fresh
// install); the next start, or a preload, has them (#629).
const ABOUT_CLEAR: [&str; 3] = [
    "DELETES THE SHADERS AND PIPELINES MADE SO FAR AND RESTARTS.",
    "THE FIRST START AFTER IT MAY MISS PARTS OF THE PICTURE:",
    "START ONCE MORE, OR PRELOAD SHADERS. SAVES ARE KEPT.",
];
/// The note after the first Enter on it: the second one does it.
const CONFIRM_CLEAR: &str = "ENTER AGAIN: SAVE, CLOSE THE GAME AND CLEAR SHADERS";
/// The line that sets every setting back to the play defaults.
const RESET: usize = 2;
/// The actions that export and import the game's save (`crate::save_share`), and what is said
/// of them while they are picked.
const EXPORT: usize = 3;
const IMPORT: usize = 4;
const ABOUT_EXPORT: [&str; 3] = [
    "MAKES A ZIP OF YOUR SAVE IN THE SAVES FOLDER.",
    "SAVES IS BESIDE THE GAME OR UNDER PORTABLE DATA.",
    "YOUR SAVE STAYS AS IT IS. GAME SETTINGS ARE LEFT OUT.",
];
const ABOUT_IMPORT: [&str; 3] = [
    "PUT A SAVE ZIP INTO THE SAVES FOLDER AND PRESS ENTER.",
    "SAVES IS BESIDE THE GAME OR UNDER PORTABLE DATA.",
    "PICK IT FROM THE LIST. YOUR GAME SETTINGS ARE KEPT.",
];
/// The list IMPORT SAVE opens: the saves in `Saves`, then a line back to the settings.
const PICK_NONE: &str = "Put a save ZIP into the Saves folder to import it.";
const PICK_BACK: &str = "Back to Saves";
const ABOUT_PICK: [&str; 3] = [
    "THE SAVE ZIPS IN THE SAVES FOLDER, NEWEST FIRST.",
    "ENTER TWICE: THE GAME RESTARTS WITH THE SAVE PICKED.",
    "YOUR OLD SAVE IS ZIPPED INTO SAVES FIRST, SO IT IS KEPT.",
];
/// The note after the first Enter on a save in the list: the second one imports it.
const CONFIRM_IMPORT: &str = "ENTER AGAIN: IMPORT IT AND RESTART THE GAME";
/// The setting that turns MFG Unlocker on, and what is said of it while it is picked.
const MFG: &str = "VICTORY_MFG_UNLOCKER";
/// The setting that forces 3x DLSS frame generation on an RTX 40 card through MFG Unlocker, and
/// what is said of it while it is picked.
const FORCE_MFG: &str = "VICTORY_FORCE_MFG_RTX40";
const ABOUT_FORCE_MFG: [&str; 3] = [
    "RTX 40: 3X DLSS FRAME GEN THROUGH MFG UNLOCKER (A MOD).",
    "NO FLIP METERING ON RTX 40: PACING IS LESS EVEN THAN 2X.",
    "IF THE CARD GIVES FEWER, 2X STAYS. APPLIES AT NEXT START.",
];
const ABOUT_MFG: [&str; 3] = [
    "A MOD, NOT OURS: DLSS FRAME GEN ON RTX 20 AND 30 CARDS.",
    "ON: DOWNLOADED FROM ITS GITHUB, RUN WITH DLSS FRAME GEN.",
    "NVIDIA DOES NOT SUPPORT IT. IF THE GAME FAILS, TURN IT OFF.",
];
/// The DLSS setting, and what is said while it is picked on in a start without NVIDIA's files.
const DLSS: &str = "VICTORY_MENU_DLSS";
const ABOUT_NO_DLSS: [&str; 3] = [
    "NVIDIA DLSS FILES MISSING (ABOUT 70 MB FROM NVIDIA).",
    "IN VICTORY PLAY, SAVE AND RESTART NOW TO DOWNLOAD.",
    "FOR THE SCRIPT LAUNCHER, RUN GET-NVIDIA-DLSS.CMD.",
];
/// Frame generation that this run did not start with: it is made ready only at a start with it
/// on (a start with it ready but off held some PCs at 14 fps, #515, #574), so turning it on takes
/// a restart; a run started with it on changes it, or turns it off, live.
const ABOUT_FRAMEGEN_RESTART: [&str; 3] = [
    "RESTART REQUIRED TO ENABLE FRAME GENERATION: THIS RUN",
    "STARTED WITHOUT IT. SAVE AND RESTART NOW TURNS IT ON.",
    "AFTER THAT IT CHANGES, OR TURNS OFF, LIVE.",
];
const FRAMEGEN: &str = "VICTORY_MENU_FRAMEGEN";
const WINDOW_MODE: &str = "VICTORY_FULLSCREEN";
/// The console, and the picture row of each: only the one of the console picked is shown.
const CONSOLE: &str = "VICTORY_MENU_CONSOLE";
const X_RES: &str = "VICTORY_MENU_RES";
const S_RES: &str = "VICTORY_MENU_S_RES";
/// The Series S scene sizes and the DLSS mode of each (the picture is 1920x1080). Only DLSS
/// changes it: the title's own FidelityFX path from 540 stopped it at the start (0xc0000094,
/// a division by zero in the title, 2026-11-28), so with DLSS off the scene stays at 720.
/// No 1080 and no DLAA: with its scene at 1920x1080 the Series S title stops during the boot
/// screens (`streamline::Mode::on_console`, #707, #710).
const S_MODES: [(&str, &str); 4] = [("720", "quality"), ("626", "balanced"), ("540", "performance"), ("360", "ultraperformance")];
const ABOUT_S_RES: [&str; 3] = [
    "THE SIZE THE GAME RENDERS AT. THE PICTURE IS 1920X1080.",
    "OTHER THAN 720 NEEDS DLSS: 720 QUALITY, 626 BALANCED, 540",
    "PERFORMANCE, 360 ULTRA PERF. NO DLAA: IT STOPS THE GAME.",
];
/// The note after the first Enter on it: the second one does it.
const CONFIRM_PRELOAD: &str = "ENTER AGAIN: SAVE, CLOSE THE GAME AND PRELOAD";
/// The last line of the box: where this build comes from.

/// A setting: the variable, its name in the menu, the values it takes
/// (`""`: not set, the build's own default), and whether a change applies at once.
struct Item {
    var: &'static str,
    label: &'static str,
    values: &'static [(&'static str, &'static str)],
    live: bool,
}

impl Item {
    /// Its values: [`ADAPTER`]'s are the PC's cards, found at the first look.
    fn values(&self) -> &'static [(&'static str, &'static str)] {
        if self.var == ADAPTER { adapters() } else { self.values }
    }
}

/// The card the game runs on (`VICTORY_ADAPTER`, a part of its name; empty: the one the monitor
/// is plugged into, else the one with the most memory). Read at the start: a change restarts.
const ADAPTER: &str = "VICTORY_ADAPTER";

/// AUTO, then each card of the PC's with 2 GB of its own memory or more (no virtual displays,
/// no integrated GPUs), by its full name.
fn adapters() -> &'static [(&'static str, &'static str)] {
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

const ON_UNSET: &[(&str, &str)] = &[("1", "ON"), ("", "OFF")];
const UNSET_ON: &[(&str, &str)] = &[("", "OFF"), ("1", "ON")];
const STAGES: &[(&str, &str)] = &[("2", "2"), ("1", "1"), ("0", "0 OFF")];
const ABOUT_SHADOW_LIFT: [&str; 3] = [
    "BRIGHTENS DARK SCENE PIXELS BEFORE THE INTERFACE.",
    "0% IS OFF, 100% IS THE MAXIMUM GRAY LIFT.",
    "APPLIES LIVE AND SAVES WITHOUT RESTARTING.",
];

/// The first value of each is what the launcher starts with.
#[rustfmt::skip]
const ITEMS: &[Item] = &[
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
/// What the highlighted line does, in the three lines under the list (the more particular
/// notes, such as [`ABOUT_NO_DLSS`], go first). Every setting has one
/// (`every_line_says_what_it_does`).
fn about_item(var: &str) -> [&'static str; 3] {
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

/// What the action lines without a note of their own do.
const ABOUT_SAVE_RESTART: [&str; 3] = [
    "SAVES THESE SETTINGS AND STARTS THE GAME AGAIN WITH THEM.",
    "PROGRESS SINCE YOUR LAST GAME SAVE IS LOST.",
    "",
];
const ABOUT_SAVE_NEXT: [&str; 3] = [
    "SAVES THESE SETTINGS FOR THE NEXT START. EACH CHANGE IS",
    "SAVED AS YOU MAKE IT TOO: THIS ONLY MAKES SURE.",
    "",
];
const ABOUT_RESET: [&str; 3] = [
    "DELETES YOUR SAVED SETTINGS: THE LAUNCHER DEFAULTS COME",
    "BACK AT THE NEXT START. YOUR GAME SAVES ARE KEPT.",
    "",
];
const ABOUT_CLOSE: [&str; 3] = [
    "CLOSES THIS MENU. CHANGES ARE SAVED AS YOU MAKE THEM.",
    "",
    "",
];
const ABOUT_SAVE_QUIT: [&str; 3] = [
    "SAVES THESE SETTINGS AND CLOSES THE GAME.",
    "PROGRESS SINCE YOUR LAST GAME SAVE IS LOST.",
    "",
];
/// The lines after the settings; the three that save are the last.
const ACTIONS: [&str; 11] = [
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
const MODS: usize = 9;
const ENVIRONMENT: usize = 10;
const ABOUT_MODS: [&str; 3] = ["LUA PACKAGES AND PALMHOOK COMPANIONS.", "CHOOSE WHICH MODS TO USE AT THE NEXT START.", ""];
const ABOUT_ENVIRONMENT: [&str; 3] = ["Edit local VICTORY_ settings in .env.", "Changes apply on the next launch.", ""];
/// The line that closes the menu, and the lines that save: and close the game, and start it
/// again, and no more.
const CLOSE: usize = 5;
const SAVE_QUIT: usize = 6;
const SAVE_RESTART: usize = 7;
const SAVE_NEXT: usize = 8;
/// The line under MOUSE AND KEYBOARD that opens the list of key bindings ([`binds`]):
/// a setting of one value, never saved.
const BINDS: &str = "VICTORY_MENU_KEY_BINDINGS";
const BINDS_BACK: &str = "Back to Controls";
const BINDS_OFF: &str = "TURN ON MOUSE AND KEYBOARD AND RESTART FIRST";
/// A wait for a key ended because another program came in front ([`binds::Heard::Lost`]).
const BINDS_LOST: &str = "NOT CHANGED: THE GAME WINDOW WAS NOT IN FRONT";
const ABOUT_BINDS: [&str; 3] = [
    "THE KEY OR MOUSE BUTTON PRESSED REPLACES THE LINE KEYS.",
    "ESC CANCELS. LEFT/RIGHT CHANGES THE SENSITIVITY.",
    "SAVED TO BINDINGS.INI AND USED AT ONCE.",
];

fn category_of(row: usize) -> Category {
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

/// What the start a restart asks for does before the game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Then {
    /// Nothing: the game at once.
    Play,
    /// Makes every shader first (`VICTORY_PRELOAD=1`, for that start alone).
    Preload,
    /// Deletes the shaders and pipelines made so far first (`VICTORY_CLEAR_SHADERS=1`, for that
    /// start alone).
    ClearShaders,
}

impl Then {
    /// The PowerShell that sets the start's variable, before the launcher's command.
    fn switch(self) -> &'static str {
        match self {
            Then::Play => "",
            Then::Preload => "$env:VICTORY_PRELOAD='1'; ",
            Then::ClearShaders => "$env:VICTORY_CLEAR_SHADERS='1'; ",
        }
    }
}

fn get(var: &str) -> String {
    std::env::var(var).unwrap_or_default()
}

/// Where the menu saves: the file `VICTORY_MENU_FILE` names (`victory play` sets it); else,
/// however the game was started (a script, another launcher), the one `victory play` reads at
/// every start, `victory-settings.txt` in `VICTORY_HOME` or `%LOCALAPPDATA%\victory`.
fn settings_file() -> Option<std::path::PathBuf> {
    env_path("VICTORY_MENU_FILE").or_else(|| victory_home().map(|home| home.join("victory-settings.txt")))
}

fn env_path(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(std::path::PathBuf::from)
}

/// The per-user home or the launcher-selected portable home.
pub(super) fn victory_home() -> Option<std::path::PathBuf> {
    env_path("VICTORY_HOME").or_else(|| env_path("LOCALAPPDATA").map(|base| base.join("victory")))
}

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
const SCENE_DRAWS: u64 = 100;

pub(crate) fn warmup_seconds() -> Option<u64> {
    get("VICTORY_WARMUP_RESTART").parse().ok().filter(|s| *s > 0)
}

/// Marks this victory.exe as warmed up, whether it went down. Only a
/// written mark can end the warm-up: the launcher arms a new one whenever
/// none exists (`apps/victory/src/play.rs`, `warmup_mark`), so the write's
/// result is what decides whether the restart is safe to do.
fn mark_written(mark: &std::path::Path) -> bool {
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
fn new_console(command_line: &str, cwd: Option<&std::ffi::OsStr>) -> std::io::Result<()> {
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
fn live(item: &Item) -> bool {
    item.live || (item.var == "VICTORY_MENU_FRAMEGEN" && crate::streamline::framegen_live())
}

fn setting_values(item: &Item) -> &'static [(&'static str, &'static str)] {
    let values = item.values();
    if item.var == FRAMEGEN && matches!(crate::streamline::framegen_kind(), Some("FSR 3" | "FSR 4")) {
        &values[..2]
    } else {
        values
    }
}

/// Whether the frame-rate line is shown at the top while the menu is closed
/// (`VICTORY_FPS_LINE=0`: not; the menu changes it).
fn fps_line_on() -> &'static AtomicBool {
    static ON: OnceLock<AtomicBool> = OnceLock::new();
    ON.get_or_init(|| AtomicBool::new(std::env::var_os("VICTORY_FPS_LINE").is_none_or(|v| v != "0")))
}

/// That line: the frames rendered a second and, while frame generation shows more, those shown.
fn fps_line() -> Option<String> {
    if !fps_line_on().load(Ordering::Relaxed) {
        return None;
    }
    // The stats panel has that corner (F3), and says the same.
    if super::panel::shown().load(Ordering::Relaxed) {
        return None;
    }
    let fps = f64::from(super::METER_FPS_TENTHS.load(Ordering::Relaxed)) / 10.0;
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
fn index_of(item: &Item, value: &str) -> Option<usize> {
    if item.var == "VICTORY_SHADOW_LIFT" && value.is_empty() || item.var == WINDOW_MODE && value == "0" {
        return Some(0);
    }
    item.values().iter().position(|(v, _)| *v == value)
}

fn hud_value(var: &str) -> Option<&'static str> {
    let flag = match var {
        "VICTORY_FPS_LINE" => fps_line_on(),
        "VICTORY_PANEL" => super::panel::shown(),
        "VICTORY_ADVISOR" => super::panel::advisor_shown(),
        _ => return None,
    };
    Some(if flag.load(Ordering::Relaxed) { "1" } else { "0" })
}

/// What the menu shows for `value`: its label, an unknown value as itself,
/// and a value the launcher did not set (a start without play.ps1) as
/// "NOT SET" rather than a blank.
fn shown_value(item: &Item, value: &str) -> String {
    match index_of(item, value) {
        Some(i) => item.values()[i].1.to_owned(),
        None if value.is_empty() => "NOT SET".to_owned(),
        None => value.to_ascii_uppercase(),
    }
}

#[derive(Clone, Copy)]
enum MenuKey {
    Keyboard(u16),
    Pad(u16),
    Text(u16),
}

static MENU_KEYS: Mutex<Vec<MenuKey>> = Mutex::new(Vec::new());
static ENV_EDITOR_OPEN: AtomicBool = AtomicBool::new(false);

/// Routes the title window's translated UTF-16 input while the environment editor has focus.
pub fn settings_env_character(unit: u16) -> bool {
    if !ENV_EDITOR_OPEN.load(Ordering::Acquire) { return false; }
    MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner()).push(MenuKey::Text(unit));
    true
}

// A toggle stays pending until the frame has applied it or focus loss cancels it.
// The input sampler can run many times before a single presented frame.
static PAD_TOGGLES: AtomicUsize = AtomicUsize::new(0);
// Invalidate pad events even if a frame has already taken them out of the queue.
static PAD_GENERATION: AtomicUsize = AtomicUsize::new(0);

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

fn focused() -> bool {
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
fn watch_keys() {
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
                            super::panel::shown().fetch_xor(true, Ordering::Relaxed);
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
fn client_to_backbuffer(cx: i32, cy: i32, client_w: i32, client_h: i32, width: u32, height: u32) -> Option<(u32, u32)> {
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


struct Buffers {
    format: DXGI_FORMAT,
    size: (u32, u32),
    pitch: u32,
    card: ID3D12Resource,
    used: bool,
}

impl Buffers {
    fn new(host: &Host, format: DXGI_FORMAT, size: (u32, u32)) -> Option<Self> {
        let pitch = (size.0 * colours(format)?[0].len() as u32).next_multiple_of(256);
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: u64::from(pitch) * u64::from(size.1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut card: Option<ID3D12Resource> = None;
        // SAFETY: local descriptors and output pointer; the default-heap buffer is promoted on first copy.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut card)
                .ok()?;
        }
        Some(Self { format, size, pitch, card: card?, used: false })
    }

    fn upload(&mut self, host: &Host, list: &HostList, paint: &Canvas) -> bool {
        let bytes = u64::from(self.pitch) * u64::from(self.size.1);
        let Some((upload, pointer)) = host.upload_buffer(bytes) else { return false };
        // SAFETY: this new mapped buffer is the size passed to the allocator and has no GPU readers yet.
        let output = unsafe { std::slice::from_raw_parts_mut(pointer, bytes as usize) };
        paint.write(self.format, self.pitch as usize, output);
        // Keep this upload until its own copy is settled, even if a key repeats before Present completes.
        list.keep(&upload);
        // SAFETY: an open list and sized buffers. The first copy promotes a COMMON buffer to COPY_DEST.
        unsafe {
            if self.used {
                crate::barstat::rb(&list.list, &[transition(&self.card, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
            }
            list.list.CopyResource(&self.card, &upload);
            crate::barstat::rb(&list.list, &[transition(&self.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        }
        self.used = true;
        true
    }

    fn copy(&self, list: &HostList, back: &ID3D12Resource, (x, y): (u32, u32)) {
        if !self.used { return; }
        // Every submitted list retains its source, including across resizes.
        list.keep(&self.card);
        // SAFETY: the source is COPY_SOURCE, the back buffer is COPY_DEST and the geometry fits both.
        unsafe {
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&self.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: self.format, Width: self.size.0, Height: self.size.1, Depth: 1, RowPitch: self.pitch,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.list.CopyTextureRegion(&to, x, y, 0, &from, None);
        }
    }
}

#[derive(Default)]
struct Overlay {
    buffers: Option<Buffers>,
    failed_at: Option<(DXGI_FORMAT, (u32, u32))>,
}

struct Target<'a> {
    host: &'a Host,
    list: &'a HostList,
    back: &'a ID3D12Resource,
    format: DXGI_FORMAT,
}

impl Overlay {
    fn draw(&mut self, target: &Target<'_>, geometry: Geometry, dirty: bool, paint: impl FnOnce() -> Option<Canvas>) -> bool {
        let key = (target.format, geometry.size);
        if self.failed_at == Some(key) {
            return false;
        }
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.size) != key) {
            self.buffers = Buffers::new(target.host, target.format, geometry.size);
            self.failed_at = self.buffers.is_none().then_some(key);
        }
        let Some(buffers) = &mut self.buffers else { return false };
        let written = !(dirty || !buffers.used) || paint().is_some_and(|canvas| buffers.upload(target.host, target.list, &canvas));
        buffers.copy(target.list, target.back, geometry.origin);
        written
    }
}

/// The menu of a presenter.
pub(super) struct Menu {
    /// The values chosen, by item (as at start until changed).
    values: Vec<String>,
    /// The values at start, then at the last save: [`Menu::save`] writes what differs.
    started: Vec<String>,
    /// The values at start, never changed: one the list lacks stays in [`Menu::change`]'s cycle.
    launched: Vec<String>,
    /// The line picked: an item, or an action after them.
    at: usize,
    note: String,
    changed: bool,
    overlay: Overlay,
    fps_overlay: Overlay,
    fps_text: String,
    /// The saves in `Saves` that can be imported (read when the menu opens), and the line
    /// picked in their list (`imports.len()`: the line back), shown while `picking`.
    imports: Vec<String>,
    import_at: usize,
    picking: bool,
    /// The key bindings list, while it is shown.
    binds: Option<binds::Binds>,
    mods: Option<mods::Page>,
    environment: Option<environment::Environment>,
    window: usize,
    hud: [Option<&'static str>; 3],
    /// Swap-chain dimensions captured by `draw`.
    backbuffer: (u32, u32),
    /// Last mapped swap-chain cursor position, so stationary cursor doesn't fight Up/Down.
    last_cursor: Option<(u32, u32)>,
}

impl Menu {
    pub(super) fn new() -> Menu {
        // Start the key thread now: F1 must be seen while the menu is closed.
        watch_keys();
        // `VICTORY_MENU_OPEN=1`: shown from the start (to look at it in a run nobody presses keys in).
        if std::env::var_os("VICTORY_MENU_OPEN").is_some_and(|v| v == "1") {
            crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
        }
        let values: Vec<String> = ITEMS
            .iter()
            .map(|i| {
                let v = hud_value(i.var).map_or_else(|| get(i.var), str::to_owned);
                if i.var == "VICTORY_VEHICLE_AUTO_CENTER" && v != "1" {
                    String::new()
                } else {
                    v
                }
            })
            .collect();
        let mut menu = Menu {
            started: values.clone(), launched: values.clone(), values, at: 0,
            note: String::new(), changed: true, overlay: Overlay::default(),
            fps_overlay: Overlay::default(), fps_text: String::new(),
            imports: Vec::new(), import_at: 0, picking: false, binds: None, mods: None, environment: None,
            window: 0, backbuffer: (0, 0), last_cursor: None, hud: [None; 3],
        };
        menu.select_category(Category::Display);
        menu
    }

    fn open() -> bool {
        crate::SETTINGS_MENU_OPEN.load(Ordering::Relaxed)
    }

    /// The value of the setting `var` as the menu holds it now.
    fn value(&self, var: &str) -> &str {
        ITEMS.iter().position(|i| i.var == var).map_or("", |i| self.values[i].as_str())
    }

    fn window_mode(&self) -> usize {
        use windows_sys::Win32::UI::WindowsAndMessaging::GetPropW;
        if self.window == 0 { return 0; }
        // SAFETY: plain query on the root window associated with the presenter.
        unsafe { GetPropW(self.window as _, crate::SETTINGS_DISPLAY_MODE_PROP) as usize }
    }

    fn is_live(&self, item: &Item) -> bool {
        live(item) || item.var == WINDOW_MODE && self.window_mode() != 0
    }

    /// Row `row` is left out: the picture row of the console not picked.
    fn hidden(&self, row: usize) -> bool {
        let series_s = self.value(CONSOLE) == "series-s";
        ITEMS.get(row).is_some_and(|i| if series_s { i.var == X_RES } else { i.var == S_RES })
    }

fn category(&self) -> Category {
        if self.mods.is_some() { Category::Mods }
        else if self.environment.is_some() { Category::Environment }
        else { category_of(self.at) }
    }

    fn select_category(&mut self, category: Category) {
        self.mods = None;
        self.environment = None;
        ENV_EDITOR_OPEN.store(false, Ordering::Release);
        self.binds = None;
        self.picking = false;
        self.note.clear();
        if category == Category::Mods {
            self.activate_action(MODS, false);
            if self.mods.is_none() {
                self.at = ITEMS.len() + MODS;
            }
        } else if category == Category::Environment {
            self.activate_action(ENVIRONMENT, false);
            if self.environment.is_none() {
                self.at = ITEMS.len() + ENVIRONMENT;
            }
        } else if let Some(first) = self.category_rows(category).first() {
            self.at = *first;
        }
        self.changed = true;
    }

    fn category_rows(&self, category: Category) -> Vec<usize> {
        (0..ITEMS.len() + ACTIONS.len())
            .filter(|&row| category_of(row) == category && !self.hidden(row))
            .collect()
    }

    fn rows(&self) -> Vec<usize> {
        self.category_rows(category_of(self.at))
    }

    fn visible_rows(&self) -> (usize, Vec<usize>, usize) {
        if let Some(environment) = &self.environment { return environment.visible(); }
        let (at, rows) = if let Some(page) = &self.mods {
            (page.at, (0..=page.catalog.packages.len()).collect::<Vec<_>>())
        } else if self.picking {
            (self.import_at, (0..=self.imports.len()).collect())
        } else if let Some(b) = &self.binds {
            (b.at, (0..=binds::ROWS.len()).collect())
        } else {
            (self.at, self.rows())
        };
        let total = rows.len();
        let at = rows.iter().position(|&row| row == at).unwrap_or(0);
        let first = at.saturating_sub(ROWS / 2).min(total.saturating_sub(ROWS));
        (first, rows[first..(first + ROWS).min(total)].to_vec(), total)
    }

    /// The row shown `step` (+1 / -1) from the one picked, round the ends.
    fn step(&self, step: isize) -> usize {
        let rows = self.rows();
        let n = rows.len() as isize;
        match rows.iter().position(|r| *r == self.at) {
            Some(p) => rows[(p as isize + step).rem_euclid(n) as usize],
            None => rows.iter().copied().find(|r| *r > self.at).unwrap_or(rows[0]),
        }
    }

fn view(&self) -> Page<'_> {
        if let Some(environment) = &self.environment { return environment.view(); }
        let (first, visible, total) = self.visible_rows();
        let category = self.category();
        let mut page = Page {
            category, title: "", rows: Vec::new(), first, total,
            about: String::new(), note: &self.note, empty: "", back: true, help: "",
        };
        if let Some(mods) = &self.mods {
            page.rows = visible.into_iter().map(|row| mods.row(row)).collect();
            page.about = if mods.catalog.packages.is_empty() {
                "Put packages in mods/lua, mods/companions or mods/models.".into()
            } else {
                "Select a package to enable or disable it for the next start.".into()
            };
            page.note = mods.note();
        } else if self.picking {
            page.title = "Import save";
            page.about = ABOUT_PICK.join(" ");
            if self.imports.is_empty() { page.empty = PICK_NONE; }
            page.rows = visible.into_iter().map(|row| Row::action(
                self.imports.get(row).map_or_else(|| PICK_BACK.to_owned(), String::clone),
                self.import_at == row,
            )).collect();
        } else if let Some(b) = &self.binds {
            page.title = "Key bindings";
            page.about = ABOUT_BINDS.join(" ");
            page.rows = visible.into_iter().map(|row| {
                let Some(&(name, label)) = binds::ROWS.get(row) else {
                    return Row::action(BINDS_BACK.into(), b.at == row);
                };
                let value = b.value(name);
                Row {
                    label: label.to_owned(),
                    value: if value.is_empty() { "None".into() } else { value },
                    state: "Live",
                    control: if name == binds::SENSITIVITY { Control::Choice } else { Control::Action },
                    selected: b.at == row,
                }
            }).collect();
        } else {
            page.back = false;
            page.about = self.about(std::env::var_os("VICTORY_STREAMLINE_DIR").is_some()).join(" ");
            page.rows = visible.into_iter().map(|row| self.setting_row(row)).collect();
        }
        page
    }

    fn setting_row(&self, row: usize) -> Row {
        let selected = row == self.at;
        let Some(item) = ITEMS.get(row) else {
            return Row::action(ACTIONS[row - ITEMS.len()].to_owned(), selected);
        };
        if item.var == BINDS {
            return Row::action(item.label.to_owned(), selected);
        }
        let state = if self.is_live(item) { "Live" }
            else if self.values[row] != self.launched[row] { "Restart required" }
            else { "On restart" };
        Row {
            label: item.label.to_owned(), value: shown_value(item, self.current_value(row)),
            state, control: Control::Choice, selected,
        }
    }

    fn about(&self, streamline_configured: bool) -> [&'static str; 3] {
        let Some(item) = ITEMS.get(self.at) else {
            return match self.at - ITEMS.len() {
                MODS => ABOUT_MODS,
                ENVIRONMENT => ABOUT_ENVIRONMENT,
                PRELOAD => ABOUT_PRELOAD,
                CLEAR => ABOUT_CLEAR,
                EXPORT => ABOUT_EXPORT,
                IMPORT => ABOUT_IMPORT,
                SAVE_RESTART => ABOUT_SAVE_RESTART,
                SAVE_NEXT => ABOUT_SAVE_NEXT,
                SAVE_QUIT => ABOUT_SAVE_QUIT,
                RESET => ABOUT_RESET,
                CLOSE => ABOUT_CLOSE,
                _ => ["", "", ""],
            };
        };
        match item.var {
            DLSS if !matches!(self.values[self.at].as_str(), "" | "off") && !streamline_configured => ABOUT_NO_DLSS,
            FRAMEGEN if !live(item) && !matches!(self.values[self.at].as_str(), "" | "0") => ABOUT_FRAMEGEN_RESTART,
            _ => about_item(item.var),
        }
    }

    /// While a binding waits for its key: the key or button pressed is written.
    fn hear_binding(&mut self) {
        let Some(b) = self.binds.as_mut() else { return };
        let vk = match b.heard() {
            binds::Heard::Key(vk) => vk,
            binds::Heard::Lost => {
                self.note = BINDS_LOST.to_owned();
                self.changed = true;
                return;
            }
            binds::Heard::Nothing => return,
        };
        let (name, label) = binds::ROWS[b.at];
        let key = binds::name(vk);
        self.note = if b.set(name, &key) { format!("{label}: {}", key.to_ascii_uppercase()) } else { "COULD NOT SAVE BINDINGS.INI".to_owned() };
        self.changed = true;
    }

    /// The list IMPORT SAVE opens, in the box's lines.

    /// Changes item `i` by `step` (+1 / -1) through its values, and the one it started with if
    /// the list lacks it (set by hand, as `VICTORY_AMBIENT=1.5`): after the last one.
    fn change(&mut self, i: usize, step: isize) -> bool {
        let item = &ITEMS[i];
        let listed = setting_values(item);
        let own = self.launched.get(i).filter(|v| index_of(item, v).is_none());
        let n = (listed.len() + usize::from(own.is_some())) as isize;
        let current = self.current_value(i);
        let now = index_of(item, current).filter(|&j| j < listed.len())
            .or_else(|| own.is_some_and(|v| v == current).then_some(listed.len()))
            .map_or(-1, |x| x as isize);
        let mut next = if now < 0 { if step > 0 { 0 } else { n - 1 } } else { (now + step).rem_euclid(n) };
        // No DLAA on Series S (`S_MODES`): the DLSS line goes past it.
        if item.var == DLSS && listed.get(next as usize).is_some_and(|(v, _)| *v == "dlaa") && self.value(CONSOLE) == "series-s" {
            next = (next + step.signum()).rem_euclid(n);
        }
        // Past the list: `own`, the only value there.
        self.values[i] = listed.get(next as usize).map_or_else(|| own.cloned().unwrap_or_default(), |(v, _)| (*v).to_owned());
        let applied = self.is_live(item) && self.apply_live(i);
        self.note.clear();
        if item.var == FRAMEGEN && !live(item) && !matches!(self.values[i].as_str(), "" | "0") {
            "RESTART REQUIRED TO ENABLE FRAME GENERATION".clone_into(&mut self.note);
        }
        self.match_series_s(item.var);
        applied
    }

    fn current_value(&self, row: usize) -> &str {
        let item = &ITEMS[row];
        let value = self.values[row].as_str();
        if item.var == FRAMEGEN && setting_values(item).len() == 2 && !matches!(value, "" | "0") {
            "2"
        } else {
            hud_value(item.var).unwrap_or(value)
        }
    }

    /// On Series S the scene's size and DLSS's mode are one choice: a change of either
    /// (`changed`) sets the other. DLSS off is the game's 720, and 720 picked leaves it off.
    fn match_series_s(&mut self, changed: &str) {
        let (Some(dlss), Some(res)) = (ITEMS.iter().position(|i| i.var == DLSS), ITEMS.iter().position(|i| i.var == S_RES)) else {
            return;
        };
        if self.value(CONSOLE) != "series-s" {
            return;
        }
        // DLAA, picked on Series X before the console changed: the game's 720 at quality.
        if self.values[dlss] == "dlaa" {
            "quality".clone_into(&mut self.values[dlss]);
            "720".clone_into(&mut self.values[res]);
            return;
        }
        let off = matches!(self.values[dlss].as_str(), "" | "off");
        if changed == DLSS {
            let size = S_MODES.iter().find(|(_, m)| *m == self.values[dlss]).map_or("720", |(s, _)| *s);
            size.clone_into(&mut self.values[res]);
        } else if changed == S_RES
            && !(off && self.values[res] == "720")
            && let Some((_, mode)) = S_MODES.iter().find(|(s, _)| *s == self.values[res])
        {
            (*mode).clone_into(&mut self.values[dlss]);
        }
    }

    /// A setting the build reads at each use: changed in this run's environment at once.
    fn apply_live(&self, i: usize) -> bool {
        let (var, value) = (ITEMS[i].var, &self.values[i]);
        if var == WINDOW_MODE {
            use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;
            let mode = match value.as_str() { "1" => 2, "stretch" => 3, _ => 1 };
            // SAFETY: the title's procedure consumes this scalar request on its owner thread.
            return unsafe { PostMessageW(self.window as _, crate::SETTINGS_DISPLAY_MODE_MESSAGE, mode, 0) != 0 };
        }
        // SAFETY: the variables changed here are read by this build with
        // std::env::var at each use; Windows' environment block is locked by
        // the process heap's routines, and std holds its own lock.
        unsafe {
            if value.is_empty() {
                std::env::remove_var(var);
            } else {
                std::env::set_var(var, value);
            }
        }
        match var {
            // Off (0) or the frames shown for each one rendered, from the next present on.
            "VICTORY_MENU_FRAMEGEN" => crate::streamline::set_framegen(value.parse().unwrap_or(0)),
            "VICTORY_FPS_LINE" => fps_line_on().store(value != "0", Ordering::Relaxed),
            "VICTORY_PANEL" => super::panel::shown().store(value == "1", Ordering::Relaxed),
            "VICTORY_ADVISOR" => super::panel::advisor_shown().store(value == "1", Ordering::Relaxed),
            _ => {}
        }
        true
    }

    /// Writes the changed values over those in the settings file.
    fn save(&mut self) -> bool {
        if let Some(path) = env_path(victory_core::envfile::ACTIVE_PATH) {
            let changes = ITEMS.iter().enumerate().filter(|(i, _)| self.values[*i] != self.started[*i])
                .map(|(i, item)| (item.var, Some(self.values[i].as_str())));
            let result = victory_core::envfile::edit(&path, changes);
            return self.report_save(&path, result);
        }
        let Some(path) = settings_file() else {
            self.note = "NO FOLDER FOR THE SETTINGS FILE".to_owned();
            return false;
        };
        self.save_to(&path)
    }

    fn write_settings(&self, path: &Path) -> io::Result<()> {
        // Preserve an existing symlink to the settings file when replacing its contents.
        let target;
        let path = if std::fs::symlink_metadata(path).is_ok_and(|entry| entry.is_symlink()) {
            target = std::fs::canonicalize(path)?;
            target.as_path()
        } else {
            path
        };
        let previous = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        let mut kept: Vec<(String, String)> = previous
            .lines()
            .filter_map(|l| l.split_once('=').map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())))
            .filter(|(k, _)| k.starts_with("VICTORY_"))
            .collect();
        for (i, item) in ITEMS.iter().enumerate() {
            if self.values[i] == self.started[i] {
                continue;
            }
            kept.retain(|(k, _)| k != item.var);
            // A launcher's choice back to NOT SET: no line. An empty one would override the
            // launcher's own option (`VICTORY_MENU_CONSOLE=` reads as Series X).
            let value = &self.values[i];
            if value.is_empty() && item.var.starts_with("VICTORY_MENU_") && index_of(item, value).is_none() {
                continue;
            }
            kept.push((item.var.to_owned(), value.clone()));
        }
        let mut text = String::from("# Saved by the F1 menu; applied over the play settings at every start (an empty value: unset).\r\n");
        for (k, v) in &kept {
            text.push_str(&format!("{k}={v}\r\n"));
        }
        let dir = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        // Publish only after the complete settings file has been written.
        let mut pending = tempfile::NamedTempFile::new_in(dir)?;
        pending.write_all(text.as_bytes())?;
        pending.as_file().sync_all()?;
        pending.persist(path).map(|_| ()).map_err(|error| error.error)
    }

    fn save_to(&mut self, path: &Path) -> bool {
        self.report_save(path, self.write_settings(path))
    }

    fn report_save(&mut self, path: &Path, result: io::Result<()>) -> bool {
        match result {
            Ok(()) => {
                tracing::info!(path = %path.display(), "settings menu: saved");
                self.started = self.values.clone();
                self.note = if std::env::var_os("VICTORY_MENU_FILE").is_some() {
                    "SAVED. APPLIES AT THE NEXT START"
                } else {
                    // Started some other way (a script, another launcher): the file `victory play`
                    // reads at every start, which this start did not.
                    "SAVED. APPLIES WHEN VICTORY.EXE STARTS THE GAME"
                }
                .to_owned();
                true
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "settings menu: not saved");
                self.note = "COULD NOT SAVE THE SETTINGS FILE".to_owned();
                false
            }
        }
    }

    /// Starts the launcher again in a new console, a few seconds on, and ends this run.
    /// `then` says what that start does before the game ([`Then::switch`]).
    fn restart(&mut self, then: Then) {
        self.restart_as(then, false);
    }

    /// [`Menu::restart`]; `own_command`: without the launcher's line (a start of victory.exe by
    /// hand), with the command this process was started with (a save import, which must not
    /// leave the game running; the settings' restarts keep asking for the launcher).
    fn restart_as(&mut self, then: Then, own_command: bool) {
        let quoted = |s: &std::ffi::OsStr| format!("'{}'", s.to_string_lossy().replace('\'', "''"));
        let (play, args) = match std::env::var_os("VICTORY_MENU_PLAY") {
            // By its variable, not its text: PowerShell also reads typographic quotes as quotes,
            // and a launcher's path with one broke the quoted command (#563).
            Some(_) => ("$env:VICTORY_MENU_PLAY".to_owned(), get("VICTORY_MENU_ARGS")),
            None => {
                let Some(exe) = std::env::current_exe().ok().filter(|_| own_command) else {
                    self.note = "SAVED. START THE LAUNCHER AGAIN YOURSELF".to_owned();
                    return;
                };
                let args: Vec<String> = std::env::args_os().skip(1).map(|a| quoted(&a)).collect();
                (quoted(exe.as_os_str()), args.join(" "))
            }
        };
        let cwd = std::env::var_os("VICTORY_MENU_CWD").filter(|p| !p.is_empty());
        // What that start does first is asked by a variable both launchers read (victory.exe's
        // preload is `--preload`, the script's `-Preload`: the script's flag given to victory.exe
        // was refused, and the window closed before it could be read, 2026-11-27). A launcher that
        // fails keeps its window until Enter.
        let command = format!(
            "Start-Sleep 3; {}& {play} {args}; if ($LASTEXITCODE) {{ Read-Host 'The start failed (see above). Press Enter to close this window' }}",
            then.switch()
        );
        let shell = format!(
            "powershell.exe -NoProfile -ExecutionPolicy Bypass -Command \"{}\"",
            command.replace('"', "\\\"")
        );
        match new_console(&shell, cwd.as_deref()) {
            Ok(()) => {
                tracing::info!(command, ?then, "settings menu: restarting");
                crate::run_trace::finish();
                // Ended at once: std::process::exit runs the DLLs' unloading, which with
                // Streamline loaded did not come back (a windowless leftover process).
                // SAFETY: this process, with nothing of its own left to save.
                unsafe {
                    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
                    TerminateProcess(GetCurrentProcess(), 0);
                }
                std::process::exit(0);
            }
            Err(e) => {
                tracing::warn!(error = %e, "settings menu: restart failed");
                self.note = "SAVED, BUT THE RESTART FAILED".to_owned();
            }
        }
    }

    /// The warm-up start ([`warmup_seconds`]): once the game has drawn whole
    /// scenes for that long, this exe is marked as warmed up
    /// (`VICTORY_WARMUP_MARK`) and the game starts again. The time counts
    /// from the first frame of [`SCENE_DRAWS`] draws or more, not from the
    /// start: a player who waited on the title screen ("press A", about ten
    /// draws a frame) was restarted after 20 seconds and still had the 14 fps
    /// first run after it (2026-11-27).
    fn warmup(&mut self) {
        static BEGAN: OnceLock<std::time::Instant> = OnceLock::new();
        static DONE: AtomicBool = AtomicBool::new(false);
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let Some(seconds) = warmup_seconds() else { return };
        if DONE.load(Ordering::Relaxed) {
            return;
        }
        let ever = crate::list::draws_ever();
        let this_frame = ever.saturating_sub(LAST.swap(ever, Ordering::Relaxed));
        if BEGAN.get().is_none() && this_frame < SCENE_DRAWS {
            return;
        }
        if BEGAN.get_or_init(std::time::Instant::now).elapsed() < Duration::from_secs(seconds) {
            return;
        }
        DONE.store(true, Ordering::Relaxed);
        let mark = std::path::PathBuf::from(get("VICTORY_WARMUP_MARK"));
        let marked = mark.as_os_str().is_empty() || mark_written(&mark);
        if marked {
            tracing::info!(seconds, mark = %mark.display(), "first start of this victory.exe: warmed up; the game starts again");
            self.restart(Then::Play);
        } else {
            // The launcher arms a warm-up whenever no mark exists: one the
            // host could not write would have the game come back here for
            // ever, so this start goes on at its slow pace instead.
            tracing::warn!(mark = %mark.display(), "first start: the warmed mark could not be written; the game goes on, no restart");
            self.note = "WARMED UP, BUT THE MARK WOULD NOT WRITE: THIS RUN GOES ON".to_owned();
        }
    }

    /// Reads which saves `Saves` holds, keeping the one picked if it is still there.
    fn read_imports(&mut self) {
        let picked = self.imports.get(self.import_at).cloned();
        self.imports = crate::save_share::share().map(|s| crate::save_share::exports(&s)).unwrap_or_default();
        self.import_at = picked.and_then(|p| self.imports.iter().position(|n| *n == p)).unwrap_or(0);
    }

    /// Writes the game's save into a new zip in `Saves`.
    fn export_save(&mut self) {
        let (Some(data), Some(share)) = (crate::save_share::data(), crate::save_share::share()) else {
            self.note = "SAVE FOLDERS NOT KNOWN IN THIS START".to_owned();
            return;
        };
        let name = format!("save {}", crate::save_share::stamp());
        match crate::save_share::export(&data, &share, &name) {
            Ok(to) => {
                tracing::info!(to = %to.display(), "settings menu: save exported");
                self.note = format!("Exported to Saves: {name}.zip");
                self.read_imports();
            }
            Err(e) => {
                tracing::warn!(error = %e, share = %share.display(), "settings menu: save not exported");
                self.note = if e.kind() == std::io::ErrorKind::NotFound {
                    "NOTHING TO EXPORT: THE GAME HAS NOT SAVED YET"
                } else {
                    "EXPORT FAILED. THE SAVES FOLDER CANNOT BE WRITTEN"
                }
                .to_owned();
            }
        }
    }

    /// Stages the save picked to be put in place at the next start, and starts the game again.
    fn import_save(&mut self) {
        let (Some(data), Some(share)) = (crate::save_share::data(), crate::save_share::share()) else {
            self.note = "SAVE FOLDERS NOT KNOWN IN THIS START".to_owned();
            return;
        };
        let Some(name) = self.imports.get(self.import_at).cloned() else {
            self.note = "NO SAVE TO IMPORT: PUT ONE IN SAVES FIRST".to_owned();
            return;
        };
        if let Err(e) = crate::save_share::stage(&data, &share, &name) {
            tracing::warn!(error = %e, name, "settings menu: save import not staged");
            self.note = if e.kind() == std::io::ErrorKind::NotFound {
                "IMPORT FAILED: NO SAVE IN THAT ZIP"
            } else {
                "IMPORT FAILED: THAT ZIP IS DAMAGED OR NOT A SAVE"
            }
            .to_owned();
            return;
        }
        tracing::info!(name, "settings menu: save import staged; put in place at the next start");
        // At once, before an autosave of this run (the staged save replaces the live one at
        // the start, so the import itself is safe either way). Back here only if it failed.
        self.note.clear();
        self.restart_as(Then::Play, true);
        if !self.note.is_empty() {
            self.note = "IMPORTED, BUT THE RESTART FAILED: CLOSE THE GAME NOW".to_owned();
        }
    }

    /// Removes the settings file: the launcher's own settings at the next start.
    fn reset(&mut self) {
        if let Some(environment) = env_path(victory_core::envfile::ACTIVE_PATH)
            && let Err(error) = victory_core::envfile::edit(&environment, ITEMS.iter().map(|item| (item.var, None))) {
            tracing::warn!(path = %environment.display(), %error, "settings menu: .env reset failed");
            self.note = "COULD NOT RESET .ENV".to_owned();
            return;
        }
        if let Some(path) = settings_file() {
            self.reset_at(&path);
        } else {
            self.note = "NO FOLDER FOR THE SETTINGS FILE".to_owned();
        }
    }

    fn reset_at(&mut self, path: &Path) {
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), %error, "settings menu: reset failed");
            self.note = "COULD NOT RESET THE SETTINGS FILE".to_owned();
            return;
        }
        self.note = "RESET. PLAY DEFAULTS AT THE NEXT START".to_owned();
    }

    /// Changes a setting and saves it at once: many players changed settings and closed the
    /// menu without the save lines, and lost them. The save lines stay (and restart, preload).
    fn change_and_save(&mut self, i: usize, step: isize) {
        let applied = self.change(i, step);
        if self.save() && applied {
            self.note = "SAVED. ON NOW".to_owned();
        }
    }

    /// Closes the F1 menu and clears transient menu state.
    fn close_menu(&mut self) {
        self.mods = None;
        self.environment = None;
        ENV_EDITOR_OPEN.store(false, Ordering::Release);
        crate::SETTINGS_MENU_OPEN.store(false, Ordering::Relaxed);
        crate::SETTINGS_MENU_WHEEL.store(0, Ordering::Relaxed);
        self.note.clear();
        self.picking = false;
        self.binds = None;
        self.last_cursor = None;
        self.changed = true;
    }

    /// Queries the foreground window cursor and maps it to swap-chain coordinates `(bx, by)`.
    fn cursor(&self) -> Option<(u32, u32)> {
        let (width, height) = self.backbuffer;
        if width == 0 || height == 0 {
            return None;
        }
        // SAFETY: plain window and cursor queries against the foreground window.
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return None;
            }
            let mut process = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            if process != std::process::id() {
                return None;
            }
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_err() || !ScreenToClient(hwnd, &mut pt).as_bool() {
                return None;
            }
            let mut rect = RECT::default();
            if GetClientRect(hwnd, &mut rect).is_err() {
                return None;
            }
            client_to_backbuffer(pt.x, pt.y, rect.right - rect.left, rect.bottom - rect.top, width, height)
        }
    }

    fn hit_test(&self, pos: (u32, u32)) -> Option<Hit> {
        Geometry::new(self.backbuffer)?.hit(pos, &self.visible_rows().1)
    }

    /// Updates hover selection only when the cursor actually moved (`!= last_cursor`).
    fn handle_hover(&mut self, cursor: Option<(u32, u32)>) -> Option<Hit> {
        if self.binds.as_ref().is_some_and(|b| b.waiting.is_some())
            || self.environment.as_ref().is_some_and(environment::Environment::editing) {
            return None;
        }
        let Some(pos) = cursor else {
            self.last_cursor = None;
            return None;
        };
        let hit = self.hit_test(pos);
        if self.last_cursor != Some(pos) {
            self.last_cursor = Some(pos);
            if let Some(Hit::Row(row, _)) = hit {
                let row_changed = if let Some(page) = &mut self.environment {
                    let changed = page.at != row;
                    page.at = row;
                    changed
                } else if let Some(page) = &mut self.mods {
                    let changed = page.at != row;
                    page.at = row;
                    changed
                } else if self.picking {
                    let changed = self.import_at != row;
                    self.import_at = row;
                    changed
                } else if let Some(b) = self.binds.as_mut() {
                    let changed = b.at != row;
                    b.at = row;
                    changed
                } else {
                    let changed = self.at != row;
                    self.at = row;
                    changed
                };
                if row_changed {
                    if [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str()) {
                        self.note.clear();
                    }
                    self.changed = true;
                }
            }
        }
        hit
    }

    /// Runs Enter / Left-Click logic in `picking` mode for the selected `import_at`.
    fn activate_pick(&mut self, confirmed: bool) {
        if self.import_at >= self.imports.len() {
            self.picking = false;
            self.note.clear();
        } else if !confirmed {
            self.note = CONFIRM_IMPORT.to_owned();
        } else {
            self.import_save();
        }
    }

    /// Runs Enter / Left-Click logic for main-menu action index `action` (`0..ACTIONS.len()`).
    fn activate_action(&mut self, action: usize, confirmed: bool) {
        match action {
            ENVIRONMENT => {
                let path = env_path(victory_core::envfile::ACTIVE_PATH)
                    .or_else(|| victory_home().map(|home| home.join(".env")));
                match path.map(environment::Environment::open).transpose() {
                    Ok(Some(page)) => { self.environment = Some(page); self.note.clear(); }
                    Ok(None) => self.note = "NO LOCATION FOR .ENV".into(),
                    Err(error) => {
                        tracing::warn!(%error, "could not read .env");
                        self.note = format!("Could not open .env: {error}");
                    }
                }
            }
            MODS => match mods::Page::open() {
                Ok(page) => { self.mods = Some(page); self.note.clear(); }
                Err(error) => {
                    tracing::warn!(%error, "could not read mod profile");
                    self.note = "COULD NOT READ MOD PROFILE. SEE GAME LOG".into();
                }
            },
            SAVE_RESTART => {
                if self.save() {
                    self.restart(Then::Play);
                }
            }
            SAVE_NEXT => {
                self.save();
            }
            SAVE_QUIT => {
                if self.save() {
                    tracing::info!("settings menu: saved, closing the game");
                    crate::run_trace::finish();
                    // Ended at once, as a restart ends it (`restart_as` says why).
                    // SAFETY: this process, with nothing of its own left to save.
                    #[cfg(windows)]
                    unsafe {
                        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
                        TerminateProcess(GetCurrentProcess(), 0);
                    }
                    std::process::exit(0);
                }
            }
            PRELOAD if !confirmed => self.note = CONFIRM_PRELOAD.to_owned(),
            PRELOAD => {
                if self.save() {
                    self.restart(Then::Preload);
                }
            }
            CLEAR if !confirmed => self.note = CONFIRM_CLEAR.to_owned(),
            CLEAR => {
                if self.save() {
                    self.restart(Then::ClearShaders);
                }
            }
            RESET => self.reset(),
            EXPORT => self.export_save(),
            IMPORT => {
                self.read_imports();
                self.import_at = 0;
                self.picking = true;
            }
            _ => self.close_menu(),
        }
    }

    /// Handles a Left-Click at optional box hit `hit`.
    fn handle_left_click(&mut self, hit: Option<Hit>) {
        if self.binds.as_ref().is_some_and(|b| b.waiting.is_some())
            || self.environment.as_ref().is_some_and(environment::Environment::editing) {
            return;
        }
        let confirmed = [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str());
        if confirmed {
            self.note.clear();
        }
        let (row, step) = match hit {
            Some(Hit::Category(category)) => {
                if self.category() != category || self.binds.is_some() || self.picking {
                    self.select_category(category);
                } else if confirmed {
                    self.changed = true;
                }
                return;
            }
            Some(Hit::Close) => { self.close_menu(); return; }
            Some(Hit::Row(row, step)) => (row, step),
            None => { self.changed |= confirmed; return; }
        };
        if let Some(page) = &mut self.environment {
            page.at = row;
            page.select();
            ENV_EDITOR_OPEN.store(page.editing(), Ordering::Release);
        } else if let Some(page) = &mut self.mods {
            page.at = row;
            let state = (step != 0).then_some(step > 0);
            if page.activate(state) { self.mods = None; }
        } else if self.picking {
            let same_row = self.import_at == row;
            self.import_at = row;
            self.activate_pick(confirmed && same_row);
        } else if let Some(b) = self.binds.as_mut() {
            b.at = row;
            if row == binds::ROWS.len() {
                self.binds = None;
                self.note.clear();
            } else if binds::ROWS[row].0 == binds::SENSITIVITY {
                if step != 0 {
                    self.note = match b.sensitivity(step) {
                        Some(v) => format!("MOUSE SENSITIVITY: {v}"),
                        None => "COULD NOT SAVE BINDINGS.INI".to_owned(),
                    };
                }
            } else {
                b.listen();
                self.note = format!("PRESS A KEY OR MOUSE BUTTON: {}", binds::ROWS[row].1);
            }
        } else {
            let same_row = self.at == row;
            self.at = row;
            if row >= ITEMS.len() {
                self.activate_action(row - ITEMS.len(), confirmed && same_row);
            } else if ITEMS[row].var == BINDS {
                self.open_bindings();
            } else if step != 0 {
                self.change_and_save(row, step);
            }
        }
        self.changed = true;
    }

    fn open_bindings(&mut self) {
        self.binds = binds::Binds::open();
        self.note = if self.binds.is_some() { String::new() } else { BINDS_OFF.to_owned() };
    }

    /// Handles a Right-Click while the menu is open (back from binds/picking, or close main menu).
    fn handle_right_click(&mut self) {
        if self.binds.as_ref().is_some_and(|b| b.waiting.is_some()) {
            return;
        }
        if let Some(page) = &mut self.environment && page.editing() {
            page.key(VK_ESCAPE);
            ENV_EDITOR_OPEN.store(false, Ordering::Release);
            self.changed = true;
        } else if self.mods.take().is_some() || self.binds.take().is_some() {
            self.note.clear();
            self.changed = true;
        } else if self.picking {
            self.picking = false;
            self.note.clear();
            self.changed = true;
        } else {
            self.close_menu();
        }
    }

    /// Steps selection by `notches` wheel clicks (positive = up, negative = down).
    fn scroll(&mut self, notches: i32) {
        if notches == 0 || self.binds.as_ref().is_some_and(|b| b.waiting.is_some()) {
            return;
        }
        let dir = if notches > 0 { -1 } else { 1 };
        let count = notches.unsigned_abs().min(64);
        for _ in 0..count {
            if let Some(page) = &mut self.environment {
                page.step(dir);
            } else if let Some(page) = &mut self.mods {
                page.step(dir);
            } else if self.picking {
                let n = self.imports.len() + 1;
                self.import_at = (self.import_at as isize + dir).rem_euclid(n as isize) as usize;
            } else if let Some(b) = self.binds.as_mut() {
                let n = binds::ROWS.len() + 1;
                b.at = (b.at as isize + dir).rem_euclid(n as isize) as usize;
            } else {
                self.at = self.step(dir);
            }
        }
        if [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str()) {
            self.note.clear();
        }
        self.changed = true;
    }

    /// A frame was presented: the keys, mouse clicks, cursor hover, and wheel notches since the last one.
    pub(super) fn frame(&mut self, hwnd: HWND) {
        self.warmup();
        let (pressed, generation) = {
            let mut keys = MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner());
            (std::mem::take(&mut *keys), PAD_GENERATION.load(Ordering::Relaxed))
        };
        let was_open = Self::open();
        if !was_open && pressed.is_empty() {
            return;
        }
        // SAFETY: plain window-tree query. The root is the window that owns the display mode.
        let window = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::GetAncestor(
                hwnd.0, windows_sys::Win32::UI::WindowsAndMessaging::GA_ROOT,
            ) as usize
        };
        self.changed |= self.window != window;
        self.window = window;
        if was_open {
            let hud = ["VICTORY_FPS_LINE", "VICTORY_PANEL", "VICTORY_ADVISOR"].map(hud_value);
            self.changed |= self.hud != hud;
            self.hud = hud;
        }
        let toggles = pressed.iter().filter(|key| matches!(key, MenuKey::Pad(VK_F1))).count();
        let cursor = if was_open { self.cursor() } else { None };
        let mut pending_hit = if was_open { self.handle_hover(cursor) } else { None };
        for event in pressed {
            let vk = match event {
                MenuKey::Keyboard(vk) => vk,
                MenuKey::Pad(vk) if focused() && generation == PAD_GENERATION.load(Ordering::Acquire) => vk,
                MenuKey::Pad(_) => continue,
                MenuKey::Text(unit) => {
                    if let Some(page) = &mut self.environment {
                        page.character(unit);
                        self.changed = true;
                    }
                    continue;
                }
            };
            let open = Self::open();
            if open && vk != VK_F1
                && let Some(page) = &mut self.environment
                && page.editing() {
                page.key(if vk == VK_RBUTTON { VK_ESCAPE } else { vk });
                ENV_EDITOR_OPEN.store(page.editing(), Ordering::Release);
                self.changed = true;
                pending_hit = cursor.and_then(|pos| self.hit_test(pos));
                continue;
            }
            if open && vk == VK_ESCAPE && self.mods.take().is_some() {
                self.note.clear();
                self.changed = true;
                pending_hit = cursor.and_then(|pos| self.hit_test(pos));
                continue;
            }
            // Esc in the key bindings: a wait for a key ends, else back to the settings.
            if open && vk == VK_ESCAPE && let Some(b) = self.binds.as_mut() {
                if b.waiting.take().is_none() {
                    self.binds = None;
                }
                self.note.clear();
                self.changed = true;
                pending_hit = cursor.and_then(|pos| self.hit_test(pos));
                continue;
            }
            // Esc in the list of saves goes back to the settings.
            if open && self.picking && vk == VK_ESCAPE {
                self.picking = false;
                self.note.clear();
                self.changed = true;
                pending_hit = cursor.and_then(|pos| self.hit_test(pos));
                continue;
            }
            if vk == VK_F1 || (open && vk == VK_ESCAPE) {
                if !open && vk == VK_F1 {
                    crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
                    crate::SETTINGS_MENU_WHEEL.store(0, Ordering::Relaxed);
                    self.note.clear();
                    self.picking = false;
                    self.binds = None;
                    self.read_imports();
                    if let Some(i) = ITEMS.iter().position(|item| item.var == "VICTORY_VEHICLE_AUTO_CENTER") {
                        self.values[i] = if get(ITEMS[i].var) == "1" { "1" } else { "" }.to_owned();
                    }
                    if let Some(value) = match self.window_mode() { 1 => Some(""), 2 => Some("1"), 3 => Some("stretch"), _ => None }
                        && let Some(i) = ITEMS.iter().position(|item| item.var == WINDOW_MODE)
                        && self.values[i] == self.started[i] {
                        // Alt+Enter can change the window without changing the saved preference.
                        value.clone_into(&mut self.values[i]);
                        value.clone_into(&mut self.started[i]);
                    }
                    self.last_cursor = self.cursor();
                    self.changed = true;
                } else {
                    self.close_menu();
                }
                pending_hit = None;
                continue;
            }
            if !open {
                continue;
            }
            if matches!(vk, PREVIOUS_CATEGORY | NEXT_CATEGORY)
                && !self.binds.as_ref().is_some_and(|b| b.waiting.is_some()) {
                let step = if vk == PREVIOUS_CATEGORY { -1 } else { 1 };
                self.select_category(self.category().step(step));
                pending_hit = cursor.and_then(|pos| self.hit_test(pos));
                continue;
            }
            if vk == VK_LBUTTON {
                self.handle_left_click(pending_hit);
                pending_hit = cursor.and_then(|pos| self.hit_test(pos));
                continue;
            }
            if vk == VK_RBUTTON {
                self.handle_right_click();
                pending_hit = cursor.and_then(|pos| self.hit_test(pos));
                continue;
            }
            if let Some(page) = &mut self.environment {
                page.key(vk);
                ENV_EDITOR_OPEN.store(page.editing(), Ordering::Release);
                self.changed = true;
                pending_hit = cursor.and_then(|pos| self.hit_test(pos));
                continue;
            }
            // Only an Enter right after the first one starts a preload, a clearing or an import
            // (any other key clears the note, so the line picked is the one the note is about).
            let confirmed = [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str());
            if confirmed {
                self.note.clear();
            }
            if let Some(page) = &mut self.mods {
                let back = match vk {
                    VK_UP => { page.step(-1); false }
                    VK_DOWN => { page.step(1); false }
                    VK_RETURN => page.activate(None),
                    VK_LEFT | VK_RIGHT if page.at < page.catalog.packages.len() => page.activate(Some(vk == VK_RIGHT)),
                    _ => false,
                };
                if back { self.mods = None; }
                self.changed = true;
                pending_hit = cursor.and_then(|pos| self.hit_test(pos));
                continue;
            }
            if self.picking {
                let n = self.imports.len() + 1;
                match vk {
                    VK_UP => self.import_at = (self.import_at + n - 1) % n,
                    VK_DOWN => self.import_at = (self.import_at + 1) % n,
                    VK_RETURN => self.activate_pick(confirmed),
                    _ => {}
                }
                self.changed = true;
                pending_hit = cursor.and_then(|pos| self.hit_test(pos));
                continue;
            }
            if let Some(b) = self.binds.as_mut() {
                let n = binds::ROWS.len() + 1;
                let sensitivity = binds::ROWS.get(b.at).is_some_and(|(name, _)| *name == binds::SENSITIVITY);
                if b.waiting.is_none() {
                    match vk {
                        VK_UP => b.at = (b.at + n - 1) % n,
                        VK_DOWN => b.at = (b.at + 1) % n,
                        VK_RETURN if b.at == binds::ROWS.len() => self.binds = None,
                        VK_LEFT | VK_RIGHT if sensitivity => {
                            self.note = match b.sensitivity(if vk == VK_LEFT { -1 } else { 1 }) {
                                Some(v) => format!("MOUSE SENSITIVITY: {v}"),
                                None => "COULD NOT SAVE BINDINGS.INI".to_owned(),
                            };
                        }
                        VK_RETURN if !sensitivity => {
                            let label = binds::ROWS[b.at].1;
                            b.listen();
                            self.note = format!("PRESS A KEY OR MOUSE BUTTON: {label}");
                        }
                        _ => {}
                    }
                }
                self.changed = true;
                pending_hit = cursor.and_then(|pos| self.hit_test(pos));
                continue;
            }
            match vk {
                VK_UP => self.at = self.step(-1),
                VK_DOWN => self.at = self.step(1),
                VK_LEFT | VK_RIGHT if ITEMS.get(self.at).is_some_and(|i| i.var != BINDS) =>
                    self.change_and_save(self.at, if vk == VK_LEFT { -1 } else { 1 }),
                VK_RETURN if ITEMS.get(self.at).is_some_and(|i| i.var == BINDS) => self.open_bindings(),
                VK_RETURN if self.at < ITEMS.len() => self.change_and_save(self.at, 1),
                VK_RETURN => self.activate_action(self.at - ITEMS.len(), confirmed),
                _ => {}
            }
            self.changed = true;
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
        }
        if Self::open() {
            let notches = crate::take_settings_menu_wheel_notches();
            if notches != 0 {
                self.scroll(notches);
            }
        }
        if toggles != 0 {
            PAD_TOGGLES.fetch_sub(toggles, Ordering::Release);
        }
        self.hear_binding();
    }

/// Records the copy of the current menu or FPS counter onto the back buffer.
    pub(super) fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, size: (u32, u32), format: DXGI_FORMAT) {
        self.backbuffer = size;
        // Our own copies are not part of a recorded frame.
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let target = Target { host, list, back, format };
        if Self::open() {
            let Some(geometry) = Geometry::new(size) else { return };
            let mut overlay = std::mem::take(&mut self.overlay);
            if overlay.draw(&target, geometry, self.changed,
                            || Canvas::menu(geometry.size, &self.view())) {
                self.changed = false;
            }
            self.overlay = overlay;
        } else if let Some(text) = fps_line() {
            let height = (size.1 / 39).clamp(16, 64);
            let width = (height * 8).min(size.0);
            if width < 24 || height > size.1 { return; }
            let geometry = Geometry { origin: (0, 0), size: (width, height) };
            let dirty = self.fps_text != text;
            if self.fps_overlay.draw(&target, geometry, dirty,
                                     || Canvas::counter(geometry.size, &text)) {
                self.fps_text = text;
            }
        }
    }
}

/// The mouse and keyboard bindings (`bindings.ini`, F1's MOUSE AND KEYBOARD) as KEY BINDINGS
/// edits them: a line's keys replaced by the one pressed, written at once.
mod binds {
    use std::path::PathBuf;
    use std::sync::atomic::Ordering::Relaxed;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    pub(super) const SENSITIVITY: &str = "Sensitivity";
    /// The name in the file, and on the line.
    pub(super) const ROWS: [(&str, &str); 21] = [
        ("MoveUp", "MOVE FORWARD"),
        ("MoveDown", "MOVE BACK"),
        ("MoveLeft", "MOVE LEFT"),
        ("MoveRight", "MOVE RIGHT"),
        ("RT", "RT (SHOOT, ACCELERATE)"),
        ("LT", "LT (AIM, BRAKE)"),
        ("A", "A (CONFIRM)"),
        ("B", "B (CROUCH, BACK)"),
        ("X", "X (RELOAD)"),
        ("Y", "Y (CAR IN OR OUT)"),
        ("LB", "LB (EQUIPMENT)"),
        ("RB", "RB (COVER)"),
        ("LS", "LEFT STICK CLICK"),
        ("RS", "RIGHT STICK CLICK"),
        ("Menu", "MENU"),
        ("View", "VIEW (MAP)"),
        ("DpadUp", "D-PAD UP"),
        ("DpadDown", "D-PAD DOWN"),
        ("DpadLeft", "D-PAD LEFT"),
        ("DpadRight", "D-PAD RIGHT"),
        (SENSITIVITY, "MOUSE SENSITIVITY"),
    ];

    pub(super) struct Binds {
        file: PathBuf,
        text: String,
        pub(super) at: usize,
        /// Waiting for a key: what was held when the wait began (it must be let go first).
        pub(super) waiting: Option<[bool; 256]>,
    }

    impl Binds {
        /// The file the game was started with (VICTORY_MNK_BINDINGS), if any.
        pub(super) fn open() -> Option<Binds> {
            Self::read(PathBuf::from(std::env::var_os("VICTORY_MNK_BINDINGS")?))
        }

        /// The bindings in `file`, if it reads.
        pub(super) fn read(file: PathBuf) -> Option<Binds> {
            let text = std::fs::read_to_string(&file).ok()?;
            let text = match victory_core::pad::current_keyboard_bindings(&text) {
                std::borrow::Cow::Borrowed(_) => text,
                std::borrow::Cow::Owned(updated) => updated,
            };
            Some(Binds { file, text, at: 0, waiting: None })
        }

        #[cfg(test)]
        pub(super) fn of(text: &str) -> Binds {
            Binds { file: PathBuf::new(), text: text.to_owned(), at: 0, waiting: None }
        }

        /// What the file sets `name` to, upper case ("" if nothing).
        pub(super) fn value(&self, name: &str) -> String {
            self.text.lines().find_map(|l| setting(l, name)).map(|v| v.trim().to_ascii_uppercase()).unwrap_or_default()
        }

        /// `name` set to `value` (its first line replaced, others of it dropped), written.
        /// What the list shows changes only once the file took it: the text was changed first,
        /// so after a write that failed (a read-only file, a folder gone, a full disk) the list
        /// showed a key the game did not use, under COULD NOT SAVE, and the next line that did
        /// save wrote that key with it.
        pub(super) fn set(&mut self, name: &str, value: &str) -> bool {
            let text = with(&self.text, name, value);
            let written = std::fs::write(&self.file, &text).is_ok();
            if written {
                self.text = text;
                crate::MNK_BINDINGS_CHANGED.fetch_add(1, Relaxed);
            }
            written
        }

        /// The sensitivity a step up or down (0.015 each), written; the new value.
        pub(super) fn sensitivity(&mut self, step: isize) -> Option<String> {
            let now = self.value(SENSITIVITY).parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.135);
            let next = format!("{:.3}", (now + 0.015 * step as f32).clamp(0.015, 1.5));
            self.set(SENSITIVITY, &next).then_some(next)
        }

        pub(super) fn listen(&mut self) {
            self.waiting = Some(held());
        }

        /// While waiting: a key or mouse button pressed since (not Esc, which cancels, nor F1).
        pub(super) fn heard(&mut self) -> Heard {
            self.heard_from(super::focused(), held)
        }

        /// [`Binds::heard`]'s rule, with `ours` (a window of ours is in front) and the keys held
        /// now given. `GetAsyncKeyState` answers for the whole desktop, not for our window: the
        /// menu's own keys are only counted while we are in front (`watch_keys`), but a wait for
        /// a key went on after Alt+Tab or a click on another window, and the next key typed or
        /// button clicked there was written to `bindings.ini`. So a wait ends, with the line as
        /// it was, as soon as we are not in front, before any key is asked for.
        pub(super) fn heard_from(&mut self, ours: bool, held: impl FnOnce() -> [bool; 256]) -> Heard {
            let Some(was) = self.waiting.as_mut() else { return Heard::Nothing };
            if !ours {
                self.waiting = None;
                return Heard::Lost;
            }
            let now = held();
            let key = (1..255).find(|&vk| now[vk] && !was[vk] && !matches!(vk, 0x1B | 0x70)).map(|vk| vk as u8);
            *was = now;
            match key {
                Some(vk) => {
                    self.waiting = None;
                    Heard::Key(vk)
                }
                None => Heard::Nothing,
            }
        }
    }

    /// What a frame of [`Binds::heard`] came to.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum Heard {
        /// Not waiting, or nothing pressed yet.
        Nothing,
        /// This key or mouse button: the wait is over.
        Key(u8),
        /// Another program is in front: the wait is over and nothing is bound.
        Lost,
    }

    fn held() -> [bool; 256] {
        let mut down = [false; 256];
        for (vk, d) in down.iter_mut().enumerate().skip(1).take(254) {
            // SAFETY: a plain query.
            *d = unsafe { GetAsyncKeyState(vk as i32) } < 0;
        }
        down
    }

    /// The value of a `name = value` line (case aside), comments cut.
    fn setting<'a>(line: &'a str, name: &str) -> Option<&'a str> {
        let (k, v) = line.split('#').next()?.split_once('=')?;
        k.trim().eq_ignore_ascii_case(name).then_some(v)
    }

    fn with(text: &str, name: &str, value: &str) -> String {
        let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let mut out: Vec<String> = Vec::new();
        let mut done = false;
        for line in text.lines() {
            if setting(line, name).is_some() {
                if !done {
                    out.push(format!("{name} = {value}"));
                    done = true;
                }
                continue;
            }
            out.push(line.to_owned());
        }
        if !done {
            out.push(format!("{name} = {value}"));
        }
        out.join(end) + end
    }

    /// A key as the bindings file names it (what the input module reads).
    pub(super) fn name(vk: u8) -> String {
        match vk {
            b'A'..=b'Z' | b'0'..=b'9' => (vk as char).to_string(),
            1 => "Mouse1".into(),
            2 => "Mouse2".into(),
            4 => "Mouse3".into(),
            5 => "Mouse4".into(),
            6 => "Mouse5".into(),
            8 => "Backspace".into(),
            9 => "Tab".into(),
            13 => "Enter".into(),
            16 => "Shift".into(),
            17 => "Ctrl".into(),
            18 => "Alt".into(),
            32 => "Space".into(),
            37 => "Left".into(),
            38 => "Up".into(),
            39 => "Right".into(),
            40 => "Down".into(),
            _ => format!("0x{vk:02X}"),
        }
    }

    #[cfg(test)]
    pub(super) fn edited(text: &str, name: &str, value: &str) -> String {
        with(text, name, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Held by the tests that set where [`settings_file`] points: they run in one process.
    static SETTINGS_FILE_ENV: Mutex<()> = Mutex::new(());

    fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
        SETTINGS_FILE_ENV.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn every_row_has_a_category_and_explains_what_it_does() {
        let mut menu = blank_menu();
        for row in 0..ITEMS.len() + ACTIONS.len() {
            menu.at = row;
            assert!(Category::ALL.contains(&menu.category()));
            assert!(!menu.about(true)[0].is_empty(), "{row}");
        }
        for category in Category::ALL {
            assert!(!menu.category_rows(category).is_empty(), "{category:?}");
            assert_eq!(category.step(1).step(-1), category);
        }
    }

    fn settings_test_menu() -> Menu {
        let mut menu = empty_menu();
        menu.values[0] = "1".into();
        menu
    }

    #[test]
    fn failed_settings_replace_keeps_the_previous_file() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("victory-settings.txt");
        let original = b"VICTORY_EXTRA_SWITCH=keep\r\n";
        std::fs::write(&file, original).unwrap();
        // Allow ordinary writes. Deny deletion or replacement while this handle is open.
        let shared = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&file)
            .unwrap();

        let mut menu = settings_test_menu();
        assert!(!menu.save_to(&file));
        assert_eq!(menu.note, "COULD NOT SAVE THE SETTINGS FILE");
        assert_ne!(menu.started[0], menu.values[0]);
        assert_eq!(std::fs::read(&file).unwrap(), original);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        drop(shared);
        assert!(menu.save_to(&file));
        assert_eq!(menu.started, menu.values);
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(saved.contains("VICTORY_EXTRA_SWITCH=keep\r\n"));
        assert!(saved.contains(&format!("{}=1\r\n", ITEMS[0].var)));
    }

    #[test]
    fn failed_settings_read_keeps_the_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("victory-settings.txt");
        let original = [0xff];
        std::fs::write(&file, original).unwrap();

        let mut menu = settings_test_menu();
        assert!(!menu.save_to(&file));
        assert_eq!(std::fs::read(&file).unwrap(), original);
    }

    #[test]
    fn reset_settings_reports_errors_and_accepts_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("victory-settings.txt");
        let mut menu = settings_test_menu();

        menu.reset_at(&file);
        assert_eq!(menu.note, "RESET. PLAY DEFAULTS AT THE NEXT START");

        std::fs::write(&file, b"VICTORY_TEST=1\r\n").unwrap();
        menu.reset_at(&file);
        assert_eq!(menu.note, "RESET. PLAY DEFAULTS AT THE NEXT START");
        assert!(!file.exists());

        std::fs::create_dir(&file).unwrap();
        menu.reset_at(&file);
        assert_eq!(menu.note, "COULD NOT RESET THE SETTINGS FILE");
        assert!(file.is_dir());
    }

    #[test]
    fn gray_shadow_lift_is_live_and_saved_as_a_percentage() {
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    // SAFETY: restore the two variables changed by this Windows-only test.
                    unsafe {
                        match value {
                            Some(value) => std::env::set_var(key, value),
                            None => std::env::remove_var(key),
                        }
                    }
                }
            }
        }
        // Declared before `_restore`: the variables are put back while it is still held.
        let _env = SETTINGS_FILE_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = Restore(["VICTORY_MENU_FILE", "VICTORY_SHADOW_LIFT"].map(|key| (key, std::env::var_os(key))).into());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("victory-settings.txt");
        // SAFETY: the focused test runs serially; Windows serializes environment access.
        unsafe {
            std::env::set_var("VICTORY_MENU_FILE", &file);
            std::env::remove_var("VICTORY_SHADOW_LIFT");
        }
        let row = ITEMS.iter().position(|i| i.var == "VICTORY_SHADOW_LIFT").unwrap();
        let values: Vec<String> = ITEMS.iter().map(|i| get(i.var)).collect();
        let mut menu = Menu { started: values.clone(), launched: values.clone(), values, at: row, ..blank_menu() };
        assert_eq!(shown_value(&ITEMS[row], ""), "0% (OFF)");
        assert!(live(&ITEMS[row]));
        for percent in 1..=10 {
            menu.change_and_save(row, 1);
            // The same value reader feeds every newly recorded composition.
            assert!((crate::compose::shadow_lift() - percent as f32 * 0.03).abs() < 0.000001);
            assert_eq!(menu.note, "SAVED. ON NOW");
            let saved = std::fs::read_to_string(&file).unwrap();
            assert!(saved.lines().any(|line| line == format!("VICTORY_SHADOW_LIFT={}", menu.values[row])));
        }
        let selected = menu.setting_row(row);
        assert_eq!((selected.value.as_str(), selected.state), ("100% (MAX)", "Live"));
        menu.change_and_save(row, 1);
        assert_eq!(crate::compose::shadow_lift(), 0.0);
        assert!(std::fs::read_to_string(&file).unwrap().contains("VICTORY_SHADOW_LIFT=0\r\n"));
        menu.change_and_save(row, -1);
        assert_eq!(crate::compose::shadow_lift(), 0.3);
    }

    /// A mark that lands ends the warm-up; one that cannot (here, beside a
    /// file of the same name) does not: the launcher arms a new warm-up
    /// whenever no mark exists, and a restart without one would come back
    /// here for ever.
    #[test]
    fn a_mark_that_cannot_be_written_does_not_end_the_warm_up() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("a file");
        std::fs::write(&blocked, b"not a folder").unwrap();
        assert!(mark_written(&dir.path().join("warmed").join("mark")));
        assert!(!mark_written(&blocked.join("mark")));
    }

    #[test]
    fn preload_restart_preserves_paths_and_working_directory() {
        // A successful menu restart exits its process. Only the child takes that path.
        const RESULT: &str = "VICTORY_TEST_PRELOAD_RESTART_RESULT";
        if std::env::var_os(RESULT).is_some() {
            let mut menu = Menu::new();
            menu.restart(Then::Preload);
            panic!("restart returned: {}", menu.note);
        }

        let tmp = tempfile::tempdir().unwrap();
        let original = tmp.path().join("Launcher 雪");
        let game_dir = tmp.path().join("Game directory");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&game_dir).unwrap();
        let play = original.join("Player’s launcher.ps1");
        let title = game_dir.join("Player’s game.exe");
        let result = tmp.path().join("result.txt");
        std::fs::write(original.join("launcher.txt"), "").unwrap();
        std::fs::write(
            &play,
            r#"param([string]$Exe)
[IO.File]::WriteAllLines($env:VICTORY_TEST_PRELOAD_RESTART_RESULT, [string[]]@(
    $Exe, $env:VICTORY_PRELOAD, (Test-Path -LiteralPath '.\launcher.txt')
))
"#,
        )
        .unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(std::thread::current().name().unwrap())
            .current_dir(game_dir)
            .env(RESULT, &result)
            .env("VICTORY_MENU_PLAY", play)
            .env("VICTORY_MENU_EXE", &title)
            .env("VICTORY_MENU_ARGS", "-Exe $env:VICTORY_MENU_EXE")
            .env("VICTORY_MENU_CWD", original)
            .env_remove("VICTORY_PRELOAD")
            .status()
            .unwrap();
        assert!(status.success(), "menu process exited with {status}");
        let began = std::time::Instant::now();
        loop {
            if let Ok(text) = std::fs::read_to_string(&result)
                && text.ends_with('\n')
            {
                assert_eq!(
                    text.lines().collect::<Vec<_>>(),
                    [title.to_str().unwrap(), "1", "True"]
                );
                break;
            }
            assert!(
                began.elapsed() < std::time::Duration::from_secs(30),
                "the restarted launcher did not report"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }


    #[test]
    fn a_change_is_saved_at_once_however_the_game_was_started() {
        let _guard = test_env_lock();
        let home = std::env::temp_dir().join(format!("victory-menu-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        // SAFETY: the other tests that set these take the same lock (`test_env_lock`).
        unsafe {
            std::env::remove_var("VICTORY_MENU_FILE");
            std::env::set_var("VICTORY_HOME", &home);
        }
        let mut menu = empty_menu();
        let dlss = ITEMS.iter().position(|i| i.var == "VICTORY_MENU_DLSS").expect("in the menu");
        menu.change_and_save(dlss, 1);
        let text = std::fs::read_to_string(home.join("victory-settings.txt")).expect("saved without a save line");
        assert!(text.contains("VICTORY_MENU_DLSS=quality"), "{text}");
        assert_eq!(menu.note, "SAVED. APPLIES WHEN VICTORY.EXE STARTS THE GAME");
        // A later start may have no NVIDIA files. An unrelated F1 edit must merge with
        // the settings on disk, even if that launcher showed DLSS as off.
        menu.values[dlss] = "off".to_owned();
        let fps = ITEMS.iter().position(|i| i.var == "VICTORY_MENU_FPS").expect("in the menu");
        menu.values[fps] = "120".to_owned();
        menu.started = menu.values.clone();
        menu.change_and_save(fps, 1);
        let text = std::fs::read_to_string(home.join("victory-settings.txt")).unwrap();
        assert!(text.lines().any(|line| line == "VICTORY_MENU_DLSS=quality"));
        assert!(text.lines().any(|line| line == "VICTORY_MENU_FPS=60"));

        // A value set by hand, picked again after a save, is written again as it was.
        let ambient = ITEMS.iter().position(|i| i.var == "VICTORY_AMBIENT").expect("in the menu");
        menu.values[ambient] = "constant:0.25".to_owned();
        menu.launched = menu.values.clone();
        menu.started = menu.values.clone();
        menu.change_and_save(ambient, 1);
        menu.change_and_save(ambient, -1);
        let text = std::fs::read_to_string(home.join("victory-settings.txt")).unwrap();
        assert!(text.lines().any(|line| line == "VICTORY_AMBIENT=constant:0.25"), "{text}");
        // A launcher's choice back to NOT SET leaves no line of its own.
        let console = ITEMS.iter().position(|i| i.var == CONSOLE).expect("in the menu");
        menu.values[console].clear();
        menu.launched = menu.values.clone();
        menu.started = menu.values.clone();
        menu.change_and_save(console, 1);
        menu.change_and_save(console, -1);
        let text = std::fs::read_to_string(home.join("victory-settings.txt")).unwrap();
        assert!(!text.contains(CONSOLE), "{text}");

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn launch_options_show_when_a_saved_edit_needs_restart() {
        let mut menu = blank_menu();
        let dlss = item(DLSS);
        menu.at = dlss;
        assert_eq!(menu.about(false), ABOUT_NO_DLSS);
        assert_eq!(menu.about(true), about_item(DLSS));
        assert_eq!(menu.setting_row(dlss).state, "On restart");
        menu.change(dlss, 1);
        assert_eq!(menu.setting_row(dlss).state, "Restart required");
        menu.started = menu.values.clone();
        assert_eq!(menu.setting_row(dlss).state, "Restart required");
        menu.change(dlss, -1);
        assert_eq!(menu.setting_row(dlss).state, "On restart");

        let fg = item(FRAMEGEN);
        menu.at = fg;
        menu.change(fg, 1);
        assert_eq!(menu.values[fg], "2");
        assert_eq!(menu.about(true), ABOUT_FRAMEGEN_RESTART);
        menu.change(fg, -1);
        assert_eq!(menu.about(true), about_item(FRAMEGEN));
    }

    #[test]
    fn the_picture_line_is_the_consoles() {
        let mut menu = blank_menu();
        let (console, x, s, dlss) = (item(CONSOLE), item(X_RES), item(S_RES), item(DLSS));
        let shown = |menu: &Menu, row: usize| menu.view().rows.iter().any(|r| r.label == ITEMS[row].label);
        menu.at = console;
        "series-x".clone_into(&mut menu.values[console]);
        assert!(shown(&menu, x) && !shown(&menu, s));
        // down from the console: the Series X line, never the hidden one
        assert_eq!(menu.step(1), x);
        assert!(!menu.rows().contains(&s));
        "series-s".clone_into(&mut menu.values[console]);
        assert!(shown(&menu, s) && !shown(&menu, x));
        assert_eq!(menu.step(1), s);
        assert_eq!(menu.step(-1), console - 1);
        // the size and DLSS's mode follow each other on Series S
        "quality".clone_into(&mut menu.values[dlss]);
        "720".clone_into(&mut menu.values[s]);
        menu.change(s, 1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("626", "balanced"));
        menu.change(s, 1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("540", "performance"));
        menu.change(s, 1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("360", "ultraperformance"));
        menu.change(dlss, -3);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "quality"));
        // DLSS off is 720, and 720 leaves it off; another size turns DLSS on at its mode
        menu.change(dlss, -1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "off"));
        menu.change(s, -1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("360", "ultraperformance"));
        // no DLAA on Series S: no 1080, and the DLSS line goes past DLAA both ways
        assert!(ITEMS[s].values.iter().all(|(v, _)| *v != "1080"));
        menu.change(dlss, 1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "off"));
        menu.change(dlss, -1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("360", "ultraperformance"));
        // Series X keeps DLAA; picked there, it is 720 at quality once the console is Series S
        "series-x".clone_into(&mut menu.values[console]);
        menu.change(dlss, 1);
        assert_eq!(menu.values[dlss], "dlaa");
        menu.change(console, 1);
        assert_eq!(menu.values[console], "series-s");
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "quality"));
        "off".clone_into(&mut menu.values[dlss]);
        "626".clone_into(&mut menu.values[s]);
        menu.change(s, -1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "off"));
        menu.change(s, 2);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("540", "performance"));
        menu.at = s;
        assert_eq!(menu.about(true), ABOUT_S_RES);
    }

    #[test]
    fn key_bindings_are_shown_and_written() {
        let text = "# keys\r\nSensitivity = 0.135\r\nRT = Mouse1\r\nY = F # car\r\nY = G\r\n";
        let edited = binds::edited(text, "Y", "E");
        assert_eq!(edited, "# keys\r\nSensitivity = 0.135\r\nRT = Mouse1\r\nY = E\r\n");
        assert!(binds::edited("A = Shift\n", "LB", "Tab").ends_with("LB = Tab\n"));
        let b = binds::Binds::of(&edited);
        assert_eq!((b.value("rt").as_str(), b.value("Y").as_str(), b.value("LB").as_str()), ("MOUSE1", "E", ""));
        assert_eq!((binds::name(b'W'), binds::name(1), binds::name(0xA2)), ("W".to_owned(), "Mouse1".to_owned(), "0xA2".to_owned()));
        let mut menu = Menu { binds: Some(b), at: item(BINDS), ..blank_menu() };
        for at in 0..=binds::ROWS.len() {
            menu.binds.as_mut().expect("shown").at = at;
            let view = menu.view();
            let selected = view.rows.iter().find(|r| r.selected).unwrap();
            assert_eq!(view.category, Category::Controls);
            assert_eq!(selected.label, binds::ROWS.get(at).map_or(BINDS_BACK, |&(_, label)| label));
        }
    }

    /// A wait for a key ends when another program comes in front, before any key is asked
    /// for: what is typed there is not bound, and the wait does not go on once we are back.
    #[test]
    fn a_wait_for_a_key_ends_when_the_window_is_not_in_front() {
        let pressed = |vk: usize| {
            let mut down = [false; 256];
            down[vk] = true;
            down
        };
        let mut b = binds::Binds::of("Y = F\n");
        // not waiting: nothing, in front or not, and no key is asked for
        assert_eq!(b.heard_from(false, || panic!("keys asked for with no wait")), binds::Heard::Nothing);
        // waiting and in front: Esc and F1 are not bound, the first other key is
        b.waiting = Some([false; 256]);
        assert_eq!(b.heard_from(true, || [false; 256]), binds::Heard::Nothing);
        assert_eq!(b.heard_from(true, || pressed(0x1B)), binds::Heard::Nothing);
        assert!(b.waiting.is_some());
        assert_eq!(b.heard_from(true, || pressed(usize::from(b'E'))), binds::Heard::Key(b'E'));
        assert!(b.waiting.is_none());
        // waiting, and another program in front: over, with no key asked for
        b.waiting = Some([false; 256]);
        assert_eq!(b.heard_from(false, || panic!("keys asked for while not in front")), binds::Heard::Lost);
        assert!(b.waiting.is_none(), "the wait went on");
        // back in front: a key pressed now is not bound
        assert_eq!(b.heard_from(true, || panic!("keys asked for after the wait ended")), binds::Heard::Nothing);
        assert_eq!(b.value("Y"), "F");
    }

    #[test]
    fn values_cycle_both_ways() {
        let mut menu = blank_menu();
        menu.started = menu.values.clone();
        let n = ITEMS[0].values.len();
        for _ in 0..n {
            menu.change(0, 1);
        }
        assert_eq!(menu.values[0], ITEMS[0].values[0].0);
        menu.change(0, -1);
        assert_eq!(menu.values[0], ITEMS[0].values[n - 1].0);
    }

    #[test]
    fn a_value_set_by_hand_stays_in_the_cycle_both_ways() {
        let mut menu = empty_menu();
        let ambient = ITEMS.iter().position(|i| i.var == "VICTORY_AMBIENT").expect("in the menu");
        let listed = ITEMS[ambient].values;
        for own in ["1.5", "constant:0.25"] {
            own.clone_into(&mut menu.values[ambient]);
            menu.launched = menu.values.clone();
            for step in [1, -1] {
                let mut seen = Vec::new();
                for _ in 0..=listed.len() {
                    menu.change(ambient, step);
                    seen.push(menu.values[ambient].clone());
                }
                let mut round: Vec<&str> = listed.iter().map(|(v, _)| *v).collect();
                if step < 0 {
                    round.reverse();
                }
                round.push(own);
                assert_eq!(seen, round, "step {step}");
            }
        }
    }

    #[test]
    fn vehicle_auto_center_zero_is_normalized_to_off() {
        let item = ITEMS.iter().find(|i| i.var == "VICTORY_VEHICLE_AUTO_CENTER").expect("in the menu");
        assert_eq!(shown_value(item, ""), "OFF");
        assert_eq!(shown_value(item, "1"), "ON");
        // SAFETY: isolated env var check inside menu unit tests.
        let prev = std::env::var_os("VICTORY_VEHICLE_AUTO_CENTER");
        unsafe { std::env::set_var("VICTORY_VEHICLE_AUTO_CENTER", "0") };
        let menu = Menu::new();
        let idx = ITEMS.iter().position(|i| i.var == "VICTORY_VEHICLE_AUTO_CENTER").unwrap();
        assert_eq!(menu.values[idx], "");
        assert_eq!(menu.started[idx], "");
        assert_eq!(shown_value(item, &menu.values[idx]), "OFF");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("VICTORY_VEHICLE_AUTO_CENTER", v),
                None => std::env::remove_var("VICTORY_VEHICLE_AUTO_CENTER"),
            }
        }
    }

    #[test]
    fn save_picker_preserves_names_and_scrolls_to_the_selected_save() {
        let name = "Jason's boat ~ 100% [é].zip";
        let mut menu = Menu { imports: vec![name.into()], picking: true, at: ITEMS.len() + IMPORT, ..blank_menu() };
        assert_eq!(menu.view().rows[0].label, name);
        menu.imports = (0..50).map(|i| format!("save {i}.zip")).collect();
        for at in [0, 25, 49, 50] {
            menu.import_at = at;
            let view = menu.view();
            assert_eq!(view.rows.len(), ROWS);
            let picked = if at == 50 { PICK_BACK.to_owned() } else { format!("save {at}.zip") };
            assert_eq!(view.rows.iter().find(|r| r.selected).unwrap().label, picked);
        }
        menu.imports.clear();
        menu.import_at = 0;
        assert_eq!(menu.view().empty, PICK_NONE);
        assert_eq!(menu.view().rows[0].label, PICK_BACK);
    }

    #[test]
    fn a_restart_asks_its_start_for_what_it_was_picked_for() {
        assert_eq!(Then::Play.switch(), "");
        assert_eq!(Then::Preload.switch(), "$env:VICTORY_PRELOAD='1'; ");
        assert_eq!(Then::ClearShaders.switch(), "$env:VICTORY_CLEAR_SHADERS='1'; ");
    }

    fn item(var: &str) -> usize {
        ITEMS.iter().position(|i| i.var == var).unwrap()
    }

    pub(super) fn blank_menu() -> Menu {
        let mut menu = empty_menu();
        menu.values = ITEMS.iter().map(|i| i.values[0].0.to_owned()).collect();
        menu.started = menu.values.clone();
        menu.launched = menu.values.clone();
        menu
    }

    fn empty_menu() -> Menu {
        let values = vec![String::new(); ITEMS.len()];
        Menu {
            started: values.clone(), launched: values.clone(), values, at: item(WINDOW_MODE),
            note: String::new(), changed: false, overlay: Overlay::default(), fps_overlay: Overlay::default(),
            fps_text: String::new(), imports: Vec::new(), import_at: 0, picking: false, binds: None, mods: None, environment: None,
            window: 0, backbuffer: (1920, 1080), last_cursor: None, hud: [None; 3],
        }
    }

    fn hit_row(menu: &Menu, row: usize, step: isize) -> Option<Hit> {
        let slot = menu.visible_rows().1.iter().position(|&i| i == row).unwrap();
        let geometry = Geometry::new(menu.backbuffer).unwrap();
        menu.hit_test(geometry.row_at(slot, step))
    }

    fn with_temp_settings_file<F: FnOnce(&std::path::Path)>(f: F) {
        let _guard = test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("victory-settings.txt");
        let prev_file = std::env::var_os("VICTORY_MENU_FILE");
        let prev_home = std::env::var_os("VICTORY_HOME");
        // SAFETY: serialized via `test_env_lock()`.
        unsafe {
            std::env::set_var("VICTORY_MENU_FILE", &file);
            std::env::remove_var("VICTORY_HOME");
        }
        f(&file);
        // SAFETY: serialized via `test_env_lock()`.
        unsafe {
            match prev_file {
                Some(v) => std::env::set_var("VICTORY_MENU_FILE", v),
                None => std::env::remove_var("VICTORY_MENU_FILE"),
            }
            match prev_home {
                Some(v) => std::env::set_var("VICTORY_HOME", v),
                None => std::env::remove_var("VICTORY_HOME"),
            }
        }
    }

    #[test]
    fn client_to_backbuffer_maps_and_rejects_out_of_bounds() {
        assert_eq!(client_to_backbuffer(0, 0, 1280, 720, 1920, 1080), Some((0, 0)));
        assert_eq!(client_to_backbuffer(640, 360, 1280, 720, 1920, 1080), Some((960, 540)));
        assert_eq!(client_to_backbuffer(1279, 719, 1280, 720, 1920, 1080), Some((1918, 1078)));
        assert_eq!(client_to_backbuffer(-1, 10, 1280, 720, 1920, 1080), None);
        assert_eq!(client_to_backbuffer(1280, 10, 1280, 720, 1920, 1080), None);
        assert_eq!(client_to_backbuffer(10, 720, 1280, 720, 1920, 1080), None);
        assert_eq!(client_to_backbuffer(0, 0, 0, 720, 1920, 1080), None);
        assert_eq!(client_to_backbuffer(0, 0, 1280, 720, 0, 1080), None);
    }

    #[test]
    fn categories_and_scroll_use_the_same_geometry_for_drawing_and_hit_testing() {
        let mut menu = blank_menu();
        for size in [(1920, 1080), (3440, 1440), (960, 540), (360, 640)] {
            menu.backbuffer = size;
            let geometry = Geometry::new(size).unwrap();
            assert_eq!(menu.hit_test((0, 0)), None);
            assert_eq!(menu.hit_test(geometry.category_at(Category::Picture)), Some(Hit::Category(Category::Picture)));
            menu.handle_left_click(menu.hit_test(geometry.category_at(Category::Display)));
            assert_eq!(menu.category(), Category::Display);
            let (console, x, s) = (item(CONSOLE), item(X_RES), item(S_RES));
            menu.values[console] = "series-x".into();
            assert_eq!(hit_row(&menu, x, -1), Some(Hit::Row(x, -1)));
            assert!(!menu.rows().contains(&s));
            menu.values[console] = "series-s".into();
            assert_eq!(hit_row(&menu, s, 1), Some(Hit::Row(s, 1)));
            assert!(!menu.rows().contains(&x));

            menu.select_category(Category::Performance);
            menu.at = *menu.rows().last().unwrap();
            assert!(menu.visible_rows().0 > 0);
            assert_eq!(hit_row(&menu, menu.at, 0), Some(Hit::Row(menu.at, 0)));
        }
    }

    #[test]
    fn hover_updates_selection_only_when_cursor_moves() {
        let mut menu = blank_menu();
        let geometry = Geometry::new(menu.backbuffer).unwrap();
        let rows = menu.rows();
        let pos = geometry.row_at(1, 0);
        menu.handle_hover(Some(pos));
        assert_eq!(menu.at, rows[1]);
        assert!(menu.changed);

        menu.changed = false;
        menu.at = menu.step(1);
        menu.handle_hover(Some(pos));
        assert_eq!(menu.at, rows[2]);
        assert!(!menu.changed);
    }

    #[test]
    fn click_on_label_selects_and_only_the_arrows_change_the_value() {
        with_temp_settings_file(|file| {
            let mut menu = blank_menu();
            menu.select_category(Category::Picture);
            let dlss = item(DLSS);
            menu.handle_left_click(hit_row(&menu, dlss, 0));
            assert_eq!(menu.at, dlss);
            assert_eq!(menu.values[dlss], "quality");
            assert!(!file.exists());
            menu.handle_left_click(hit_row(&menu, dlss, -1));
            assert_eq!(menu.values[dlss], "off");
            menu.handle_left_click(hit_row(&menu, dlss, 1));
            assert_eq!(menu.values[dlss], "quality");

            menu.select_category(Category::Performance);
            let last = item("VICTORY_ASYNC_SUBMIT");
            menu.at = last;
            menu.handle_left_click(hit_row(&menu, last, -1));
            assert_eq!(menu.values[last], "1");
            menu.handle_left_click(hit_row(&menu, last, 1));
            assert_eq!(menu.values[last], "");
            assert!(file.exists());
        });
    }

    #[test]
    fn clicks_keep_the_existing_save_and_restart_actions() {
        with_temp_settings_file(|file| {
            let mut menu = blank_menu();
            menu.select_category(Category::Maintenance);
            menu.values[item(DLSS)] = "off".to_owned();
            menu.handle_left_click(hit_row(&menu, ITEMS.len() + SAVE_NEXT, 0));
            assert!(std::fs::read_to_string(file).unwrap().contains("VICTORY_MENU_DLSS=off"));

            menu.handle_left_click(hit_row(&menu, ITEMS.len() + RESET, 0));
            assert!(!file.exists());
            assert_eq!(menu.note, "RESET. PLAY DEFAULTS AT THE NEXT START");

            let preload = hit_row(&menu, ITEMS.len() + PRELOAD, 0);
            menu.handle_left_click(preload);
            assert_eq!(menu.note, CONFIRM_PRELOAD);
            // Confirmation for one row does not transfer to a different action.
            menu.handle_left_click(hit_row(&menu, ITEMS.len() + CLEAR, 0));
            assert_eq!(menu.note, CONFIRM_CLEAR);
            assert!(!file.exists());
            menu.handle_left_click(preload);
            menu.handle_left_click(preload);
            assert_eq!(menu.note, "SAVED. START THE LAUNCHER AGAIN YOURSELF");

            menu.select_category(Category::Saves);
            menu.handle_left_click(hit_row(&menu, ITEMS.len() + EXPORT, 0));
            assert_eq!(menu.note, "SAVE FOLDERS NOT KNOWN IN THIS START");
            menu.handle_left_click(hit_row(&menu, ITEMS.len() + IMPORT, 0));
            assert!(menu.picking);
        });
    }

    #[test]
    fn picking_mode_confirms_the_same_save_or_goes_back() {
        let mut menu = blank_menu();
        menu.picking = true;
        menu.imports = vec!["save-a.zip".into(), "save-b.zip".into()];
        let first = hit_row(&menu, 0, 0);
        let second = hit_row(&menu, 1, 0);
        menu.handle_left_click(first);
        assert_eq!(menu.note, CONFIRM_IMPORT);
        menu.handle_left_click(second);
        assert_eq!(menu.import_at, 1);
        assert_eq!(menu.note, CONFIRM_IMPORT);
        menu.handle_left_click(second);
        assert_ne!(menu.note, CONFIRM_IMPORT);
        menu.handle_left_click(hit_row(&menu, 2, 0));
        assert!(!menu.picking);

        menu.picking = true;
        menu.imports.clear();
        menu.import_at = 0;
        menu.handle_left_click(hit_row(&menu, 0, 0));
        assert!(!menu.picking);
    }

    #[test]
    fn right_click_exits_picking_or_closes_menu() {
        let _guard = test_env_lock();
        let mut menu = blank_menu();
        crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
        menu.picking = true;
        menu.note = CONFIRM_IMPORT.to_owned();
        menu.changed = false;

        menu.handle_right_click();
        assert!(!menu.picking);
        assert!(menu.note.is_empty());
        assert!(menu.changed);
        assert!(Menu::open());

        menu.note = "SAVED".to_owned();
        menu.changed = false;
        menu.handle_right_click();
        assert!(!Menu::open());
        assert!(menu.note.is_empty());
        assert!(menu.changed);
    }

    #[test]
    fn wheel_scroll_steps_selection_and_drains_notches() {
        let _guard = test_env_lock();
        crate::SETTINGS_MENU_WHEEL.store(0, Ordering::Relaxed);
        crate::SETTINGS_MENU_OPEN.store(false, Ordering::Relaxed);
        crate::push_settings_menu_wheel(120);
        assert_eq!(crate::take_settings_menu_wheel_notches(), 0);

        crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
        crate::push_settings_menu_wheel(60);
        assert_eq!(crate::take_settings_menu_wheel_notches(), 0);
        crate::push_settings_menu_wheel(120);
        assert_eq!(crate::take_settings_menu_wheel_notches(), 1);
        crate::push_settings_menu_wheel(60);
        assert_eq!(crate::take_settings_menu_wheel_notches(), 1);
        crate::push_settings_menu_wheel(-240);
        assert_eq!(crate::take_settings_menu_wheel_notches(), -2);
        crate::SETTINGS_MENU_OPEN.store(false, Ordering::Relaxed);

        let mut menu = blank_menu();
        menu.select_category(Category::Maintenance);
        let rows = menu.rows();
        menu.note = CONFIRM_PRELOAD.to_owned();
        menu.scroll(-2);
        assert_eq!(menu.at, rows[2]);
        assert!(menu.note.is_empty());
        assert!(menu.changed);
        menu.scroll(1);
        assert_eq!(menu.at, rows[1]);

        menu.picking = true;
        menu.imports = vec!["a.zip".to_owned(), "b.zip".to_owned()];
        menu.import_at = 0;
        menu.scroll(1);
        assert_eq!(menu.import_at, 2);
        menu.scroll(-1);
        assert_eq!(menu.import_at, 0);
    }

    /// A key that could not be written to `bindings.ini` is not shown as the line's key, and
    /// is not written later with another line's; one that was written is shown.
    #[test]
    fn a_binding_is_shown_only_once_its_file_took_it() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = std::env::temp_dir().join(format!("victory-menu-binds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bindings.ini");
        std::fs::write(&file, "Y = F\nSensitivity = 0.135\n").unwrap();
        let mut b = binds::Binds::read(file.clone()).expect("reads");
        let count = crate::MNK_BINDINGS_CHANGED.load(Relaxed);
        // the folder is gone: nothing can be written
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!b.set("Y", "E"));
        assert_eq!(b.value("Y"), "F", "a key that was not saved is shown");
        assert_eq!(b.sensitivity(1), None);
        assert_eq!(b.value(binds::SENSITIVITY), "0.135");
        assert_eq!(crate::MNK_BINDINGS_CHANGED.load(Relaxed), count, "the game was told to read the file again");
        // the folder is back: this line is written, without the ones that failed
        std::fs::create_dir_all(&dir).unwrap();
        assert!(b.set("LB", "Tab"));
        assert_eq!((b.value("LB").as_str(), b.value("Y").as_str()), ("TAB", "F"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "Y = F\nSensitivity = 0.135\nLB = Tab\n");
        assert_eq!(crate::MNK_BINDINGS_CHANGED.load(Relaxed), count + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
