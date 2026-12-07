//! `gameinput.dll`: input devices from the host. Gamepads come from XInput
//! (host slots 0-3) and, while XInput lists none (or, with
//! `VICTORY_DUALSENSE=1`, in the slots it leaves empty), from HID
//! ([`playstation`]: DualShock 4, DualSense, DualSense Edge; [`generic`]:
//! any other HID joystick or gamepad; `stadia`: Google's Stadia controller);
//! while none is
//! connected, the keyboard drives one
//! stand-in gamepad (`FALLBACK_BUTTONS`). The keyboard is a device of its own
//! too. A poll thread turns host state into readings (a new one per change)
//! and runs device callbacks on connect and disconnect.
#![allow(non_snake_case)]
// Title code calls these through the objects, passing pointers the real API
// would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use victory_core::pad::{PadControl, VK_BACK, VK_DOWN, VK_UP, fallback_key};

use super::xasync::{E_INVALIDARG, E_NOTIMPL};
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleExport, HleModule};

// PS5 pads (DualSense, DualSense Edge) read straight from HID, USB or Bluetooth (from AnyXboxX's VIctory copy);
// PS4 pads (DualShock 4) and rumble from FrancescoGelosoEterea/VIscosity (d8db7a0).
#[cfg(any(windows, test))]
mod playstation;

/// Installs the optional title effect hook for the matching executable.
///
/// # Safety
/// The mapped image has been identified by hash, the offsets belong to it,
/// and no title thread is running yet.
#[cfg(windows)]
pub unsafe fn install_dualsense_triggers(image: &victory_loader::LoadedImage, slot: u32, apply: u32) {
    // SAFETY: the caller checked the executable and owns its startup.
    unsafe { playstation::install_triggers(image, slot, apply) };
}

// Any other HID pad (no-name USB pads and the like), after VIscosity (d8db7a0).
#[cfg(any(windows, test))]
mod generic;

/// `victory pads`: the pads XInput lists, then what each generic HID pad
/// sends for `seconds` (its button numbers, for `VICTORY_PAD_BUTTONS`).
#[cfg(windows)]
pub fn monitor_pads(seconds: u64) {
    use windows_sys::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};
    let xinput: Vec<String> = (0..PADS as u32)
        .filter(|&slot| {
            let mut state = XINPUT_STATE::default();
            // SAFETY: room for the state.
            unsafe { XInputGetState(slot, &mut state) == 0 }
        })
        .map(|slot| slot.to_string())
        .collect();
    if xinput.is_empty() {
        println!("XInput pads: none.");
    } else {
        println!("XInput pads (read first) in slots {}.", xinput.join(", "));
    }
    if !generic::enabled() {
        println!("Generic HID pads: off (VICTORY_GENERIC_PADS=0).");
        return;
    }
    generic::monitor(seconds);
}
// Stadia controllers read straight from HID (Bluetooth or USB).
#[cfg(windows)]
mod stadia;

#[cfg(any(windows, test))]
mod menu_pad;

/// Stops the motors of the PlayStation pads read over HID, before the
/// process ends (XInput pads stop by themselves when it does).
pub(crate) fn stop_rumble() {
    #[cfg(windows)]
    if playstation::stop_rumble() {
        // Their readers send it with their next report.
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The documented errors.
pub const DEVICE_DISCONNECTED: HRESULT = 0x838A_0001_u32 as i32;
pub const DEVICE_NOT_FOUND: HRESULT = 0x838A_0002_u32 as i32;
pub const READING_NOT_FOUND: HRESULT = 0x838A_0003_u32 as i32;
pub const REFERENCE_TOO_OLD: HRESULT = 0x838A_0004_u32 as i32;
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;

/// Input kinds (bits) our devices have.
const KEYBOARD_KIND: u32 = 0x10;
const MOUSE_KIND: u32 = 0x20;
const GAMEPAD_KIND: u32 = 0x4_0000;
/// Device status of a connected device: connected, input enabled.
const STATUS_CONNECTED: u32 = 0x3;
const ASYNC_ENUMERATION: u32 = 1;

/// Gamepad buttons; the title maps each bit to one of its pad buttons.
const MENU: u32 = 0x1;
const VIEW: u32 = 0x2;
const A: u32 = 0x4;
const B: u32 = 0x8;
const X: u32 = 0x10;
const Y: u32 = 0x20;
const UP: u32 = 0x40;
const DOWN: u32 = 0x80;
const LEFT: u32 = 0x100;
const RIGHT: u32 = 0x200;
const LEFT_SHOULDER: u32 = 0x400;
const RIGHT_SHOULDER: u32 = 0x800;
const LEFT_STICK: u32 = 0x1000;
const RIGHT_STICK: u32 = 0x2000;

#[cfg(windows)]
#[path = "mnk.rs"]
pub(super) mod mnk;

/// Devices: host pad slots, the keyboard's stand-in pad, the keyboard, and the mouse.
const PADS: usize = 4;
const FALLBACK: usize = PADS;
const KEYBOARD: usize = PADS + 1;
const MOUSE: usize = PADS + 2;
const DEVICES: usize = PADS + 3;

/// Readings kept per device for next/previous lookups.
const HISTORY: usize = 256;
const POLL: Duration = Duration::from_millis(8);

/// The keyboard's stand-in gamepad (key, button); README lists it.
/// Sticks: W/A/S/D left, I/J/K/L right; triggers Z and G. The letters are
/// where a US keyboard has them ([`pad_key`]): the same keys under the
/// fingers on every layout (Z/Q/S/D on AZERTY).
/// Extra keys append Space (A), Backspace (B), X (X), Shift (L3), Ctrl (R3).
const FALLBACK_BUTTONS: [(u8, u32); 21] = [
    (fallback_key(PadControl::Menu), MENU),
    (fallback_key(PadControl::View), VIEW),
    (fallback_key(PadControl::A), A),
    (fallback_key(PadControl::B), B),
    (fallback_key(PadControl::X), X),
    (fallback_key(PadControl::Y), Y),
    (fallback_key(PadControl::Up), UP),
    (fallback_key(PadControl::Down), DOWN),
    (fallback_key(PadControl::Left), LEFT),
    (fallback_key(PadControl::Right), RIGHT),
    (fallback_key(PadControl::LeftShoulder), LEFT_SHOULDER),
    (fallback_key(PadControl::RightShoulder), RIGHT_SHOULDER),
    (fallback_key(PadControl::LeftStick), LEFT_STICK),
    (fallback_key(PadControl::RightStick), RIGHT_STICK),
    (0x20, A),           // Space
    (VK_BACK, B),
    (b'X', X),
    (0xA0, LEFT_STICK),  // LShift
    (0xA1, LEFT_STICK),  // RShift
    (0xA2, RIGHT_STICK), // LCtrl
    (0xA3, RIGHT_STICK), // RCtrl
];

/// Where the stand-in pad's letters are on the keyboard: scan code (set 1)
/// and the letter a US layout prints there.
const LETTER_POSITIONS: [(u32, u8); 19] = [
    (0x10, b'Q'),
    (0x11, b'W'),
    (0x12, b'E'),
    (0x13, b'R'),
    (0x15, b'Y'),
    (0x17, b'I'),
    (0x1E, b'A'),
    (0x1F, b'S'),
    (0x20, b'D'),
    (0x21, b'F'),
    (0x22, b'G'),
    (0x23, b'H'),
    (0x24, b'J'),
    (0x25, b'K'),
    (0x26, b'L'),
    (0x2C, b'Z'),
    (0x2D, b'X'),
    (0x2E, b'C'),
    (0x32, b'M'),
];

/// The scan code of the stand-in pad's letter `vk` on a US layout.
fn letter_position(vk: u8) -> Option<u32> {
    LETTER_POSITIONS.iter().find(|(_, letter)| *letter == vk).map(|&(scan, _)| scan)
}

/// Which of the stand-in pad's keys `key` is. A letter key counts by where
/// it is, not by what the layout prints on it: with the virtual key, an
/// AZERTY keyboard had forward on the key marked W, in the bottom row. Other
/// keys (Esc, Enter, the arrows) are the same key on every layout. 0: a
/// letter key in none of the pad's places.
fn pad_key(key: &KeyState) -> u8 {
    match LETTER_POSITIONS.iter().find(|(scan, _)| *scan == key.scan_code) {
        Some(&(_, letter)) => letter,
        None if key.virtual_key.is_ascii_uppercase() => 0,
        None => key.virtual_key,
    }
}

/// A gamepad reading: triggers 0 to 1, sticks -1 to 1 (up positive).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadState {
    buttons: u32,
    left_trigger: f32,
    right_trigger: f32,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
}

/// The pads' readings written to a file, and played back from one, for test
/// runs nobody sits at: `VICTORY_INPUT_RECORD=<file>` writes every change of
/// a pad's reading with the milliseconds since the first poll;
/// `VICTORY_INPUT_REPLAY=<file>` gives the title those readings at those
/// times instead of the pads'. A line is `ms slot -` (no pad) or
/// `ms slot buttons lt rt lx ly rx ry`, all in hex (the floats' bits). In a
/// replayed file a line `wait` holds the readings until the file
/// `<file>.go` exists; the times after it count from that moment.
mod padtape {
    use super::{PADS, PadState};
    use std::io::Write;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    type Pads = [Option<PadState>; PADS];

    struct Record {
        file: std::fs::File,
        last: Option<Pads>,
    }

    struct Replay {
        /// `None`: a `wait` line.
        steps: Vec<Option<(u64, usize, Option<PadState>)>>,
        at: usize,
        now: Pads,
        /// The milliseconds the times of the steps count from.
        from: u64,
        go: std::path::PathBuf,
        asked: u64,
    }

    fn start() -> Instant {
        static START: OnceLock<Instant> = OnceLock::new();
        *START.get_or_init(Instant::now)
    }

    fn line(text: &str) -> Option<(u64, usize, Option<PadState>)> {
        let mut words = text.split_whitespace();
        let ms = u64::from_str_radix(words.next()?, 16).ok()?;
        let slot = usize::from_str_radix(words.next()?, 16).ok().filter(|&s| s < PADS)?;
        let rest: Vec<u32> = words.map_while(|w| u32::from_str_radix(w, 16).ok()).collect();
        let pad = (rest.len() == 7).then(|| PadState {
            buttons: rest[0],
            left_trigger: f32::from_bits(rest[1]),
            right_trigger: f32::from_bits(rest[2]),
            left_x: f32::from_bits(rest[3]),
            left_y: f32::from_bits(rest[4]),
            right_x: f32::from_bits(rest[5]),
            right_y: f32::from_bits(rest[6]),
        });
        Some((ms, slot, pad))
    }

    pub(super) fn apply(pads: &mut Pads) {
        static REPLAY: OnceLock<Option<Mutex<Replay>>> = OnceLock::new();
        static RECORD: OnceLock<Option<Mutex<Record>>> = OnceLock::new();
        let ms = start().elapsed().as_millis() as u64;
        let replay = REPLAY.get_or_init(|| {
            let path = std::env::var_os("VICTORY_INPUT_REPLAY").filter(|v| !v.is_empty())?;
            let text = std::fs::read_to_string(&path).ok()?;
            let steps: Vec<_> = text
                .lines()
                .filter_map(|l| if l.trim() == "wait" { Some(None) } else { line(l).map(Some) })
                .collect();
            println!("input          replayed from a file: {} steps", steps.len());
            let mut go = path.clone();
            go.push(".go");
            Some(Mutex::new(Replay { steps, at: 0, now: [None; PADS], from: 0, go: go.into(), asked: 0 }))
        });
        if let Some(replay) = replay {
            let mut r = replay.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(&step) = r.steps.get(r.at) {
                match step {
                    None => {
                        // Asked four times a second at most.
                        if ms < r.asked + 250 {
                            break;
                        }
                        r.asked = ms;
                        if !r.go.exists() {
                            break;
                        }
                        r.from = ms;
                    }
                    Some((at, slot, pad)) => {
                        if at > ms - r.from {
                            break;
                        }
                        r.now[slot] = pad;
                    }
                }
                r.at += 1;
            }
            *pads = r.now;
            return;
        }
        let record = RECORD.get_or_init(|| {
            let path = std::env::var_os("VICTORY_INPUT_RECORD").filter(|v| !v.is_empty())?;
            let file = std::fs::File::create(path).ok()?;
            println!("input          recorded to a file");
            Some(Mutex::new(Record { file, last: None }))
        });
        if let Some(record) = record {
            let mut r = record.lock().unwrap_or_else(|e| e.into_inner());
            for slot in 0..PADS {
                if r.last.is_some_and(|last| last[slot] == pads[slot]) {
                    continue;
                }
                let _ = match pads[slot] {
                    None => writeln!(r.file, "{ms:x} {slot:x} -"),
                    Some(p) => writeln!(
                        r.file,
                        "{ms:x} {slot:x} {:x} {:x} {:x} {:x} {:x} {:x} {:x}",
                        p.buttons,
                        p.left_trigger.to_bits(),
                        p.right_trigger.to_bits(),
                        p.left_x.to_bits(),
                        p.left_y.to_bits(),
                        p.right_x.to_bits(),
                        p.right_y.to_bits(),
                    ),
                };
            }
            r.last = Some(*pads);
        }
    }
}

/// One key held down: scan code (0xE0xx when extended), character, key.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct KeyState {
    scan_code: u32,
    code_point: u32,
    virtual_key: u8,
    dead_key: bool,
}

const _: () = assert!(size_of::<KeyState>() == 12 && size_of::<PadState>() == 28);

/// GameInput v0: cumulative motion; scroll axes are not sampled.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct MouseState {
    buttons: u32,
    position_x: i64,
    position_y: i64,
    wheel_x: i64,
    wheel_y: i64,
}
const _: () = assert!(size_of::<MouseState>() == 40);

/// Applies one captured mouse sample. While the F1 settings menu is open,
/// motion deltas are discarded and button bits are cleared while keeping the
/// virtual mouse connected at its last position (so closing the menu causes
/// no camera jump and no disconnect/reconnect churn).
fn apply_mouse_sample(
    mouse: &mut MouseState,
    (dx, dy): (i64, i64),
    buttons: u32,
    menu_open: bool,
) -> MouseState {
    if menu_open {
        mouse.buttons = 0;
    } else {
        mouse.position_x += dx;
        mouse.position_y += dy;
        mouse.buttons = buttons;
    }
    *mouse
}

#[cfg(windows)]
use crate::mousehook::VehicleSeat;
#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum VehicleSeat {
    #[default]
    None,
    Driver,
    AircraftPilot,
    Passenger,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadOverlay {
    pad: PadState,
    lt_override: Option<f32>,
    rt_override: Option<f32>,
    seat: VehicleSeat,
    vehicle_wheel: bool,
}

/// Host input, or a fake in tests.
trait Source: Send {
    fn mouse(&mut self) -> Option<MouseState> { None }
    /// The pad in host slot `slot`, `None` when the slot is empty.
    fn pad(&mut self, slot: usize) -> Option<PadState>;
    /// Extra pad overlay (mouse triggers & radial wheel while captured).
    fn pad_overlay(&mut self) -> PadState {
        PadState::default()
    }
    /// Extended overlay carrying radial-wheel trigger overrides and current vehicle seat.
    fn overlay(&mut self, _pads: &[Option<PadState>; PADS], _keys: &[KeyState]) -> PadOverlay {
        PadOverlay {
            pad: self.pad_overlay(),
            ..Default::default()
        }
    }
    /// Keys held down; none while the title's window lacks focus.
    fn keys(&mut self) -> Vec<KeyState>;
    /// Motor speeds, in GameInput order: low, high, left trigger, right trigger.
    fn rumble(&mut self, slot: usize, speeds: [u16; 4]);
    #[cfg(windows)]
    fn has_trigger_motors(&self, _slot: Option<usize>) -> bool { false }
}

fn vehicle_wheel_key(vk: u8) -> bool {
    matches!(vk, b'Q' | b'E' | VK_UP | VK_DOWN)
}

fn fallback_for_seat(keys: &[KeyState], seat: VehicleSeat, vehicle_wheel: bool) -> PadState {
    // The legacy sampler recenters the cursor; raw-input aiming owns it in native mode.
    #[cfg(windows)]
    if !native_mouse_enabled() && let Some(state) = mnk::sample() {
        return state;
    }
    #[cfg(windows)]
    let bound = mnk::bound_buttons().unwrap_or_default();
    #[cfg(not(windows))]
    let bound = [];
    keyboard_pad(keys, seat, vehicle_wheel, &bound)
}

fn keyboard_pad(
    keys: &[KeyState], seat: VehicleSeat, vehicle_wheel: bool, bound: &[(u8, u32)],
) -> PadState {
    let on_key = |vk: u8| -> f32 {
        if keys.iter().any(|k| pad_key(k) == vk) {
            1.0
        } else {
            0.0
        }
    };
    let on = |control| on_key(fallback_key(control));
    let driving = seat == VehicleSeat::Driver;
    // With mouse and keyboard on, `bindings.ini`'s buttons count, and a key it binds
    // drives only what it binds there, not also the table's button (F was the left
    // stick's click in the table and the Y button, get in a vehicle, in the file).
    let rebound = |vk: u8| bound.iter().any(|&(key, _)| key == vk);
    let normal_key = |vk| !vehicle_wheel || !vehicle_wheel_key(vk);
    let mut buttons = FALLBACK_BUTTONS
        .iter()
        .filter(|&&(vk, _)| {
            !(driving && matches!(vk, 0xA0..=0xA3))
                && normal_key(vk) && !rebound(vk) && on_key(vk) != 0.0
        })
        .fold(0, |all, (_, bit)| all | bit);
    buttons = bound.iter().fold(buttons, |all, &(vk, bit)| {
        // A bound letter counts by its place, as the table's do ([`pad_key`]); other keys
        // by their virtual key.
        if keys.iter().any(|k| {
            let physical = pad_key(k);
            normal_key(physical) && (physical == vk || k.virtual_key == vk)
        }) {
            all | bit
        } else {
            all
        }
    });
    // The vehicle quick-select expects the two shoulders for horizontal steps
    // and the right stick for its vertical sections. In this context the four
    // keys must not also send the normal gameplay or D-pad buttons.
    let mut right_up = on(PadControl::RightStickUp);
    let mut right_down = on(PadControl::RightStickDown);
    if vehicle_wheel {
        for (vk, button) in [(b'Q', LEFT_SHOULDER), (b'E', RIGHT_SHOULDER)] {
            if on_key(vk) != 0.0 {
                buttons |= button;
            }
        }
        right_up = right_up.max(on_key(VK_UP));
        right_down = right_down.max(on_key(VK_DOWN));
    }
    let (left_trigger, right_trigger, left_y) = if driving {
        (
            on(PadControl::LeftTrigger).max(on(PadControl::LeftStickDown)),
            on(PadControl::RightTrigger).max(on(PadControl::LeftStickUp)),
            on_key(0xA0) - on_key(0xA2),
        )
    } else {
        (
            on(PadControl::LeftTrigger),
            on(PadControl::RightTrigger),
            on(PadControl::LeftStickUp) - on(PadControl::LeftStickDown),
        )
    };
    PadState {
        buttons,
        left_trigger,
        right_trigger,
        left_x: on(PadControl::LeftStickRight) - on(PadControl::LeftStickLeft),
        left_y,
        right_x: on(PadControl::RightStickRight) - on(PadControl::RightStickLeft),
        right_y: right_up - right_down,
    }
}

/// Mouse look for a title that reads only the gamepad: the captured mouse's
/// motion becomes the stand-in pad's right stick, its left and right buttons
/// the right and left triggers. Needs `VICTORY_MOUSE_CAPTURE=1`.
/// `VICTORY_MOUSE_STICK=0` turns it off; `VICTORY_MOUSE_SENS` is the stick
/// per pixel moved in one poll (default 0.06), `VICTORY_MOUSE_FLOOR` the
/// least push once the mouse moves, above the title's dead zone (default
/// 0.25); `VICTORY_MOUSE_INVERT_Y=1` inverts up and down.
struct LookConfig {
    on: bool,
    sens: f32,
    floor: f32,
    invert_y: bool,
}

static LOOK: LazyLock<LookConfig> = LazyLock::new(|| {
    let num = |name: &str, default: f32| {
        std::env::var(name).ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite()).unwrap_or(default)
    };
    LookConfig {
        on: std::env::var_os("VICTORY_MOUSE_STICK").is_none_or(|v| v != "0"),
        sens: num("VICTORY_MOUSE_SENS", 0.06).max(0.0),
        floor: num("VICTORY_MOUSE_FLOOR", 0.25).clamp(0.0, 0.95),
        invert_y: std::env::var_os("VICTORY_MOUSE_INVERT_Y").is_some_and(|v| v == "1"),
    }
});

#[derive(Default)]
struct MouseLook {
    last: Option<(i64, i64)>,
    x: f32,
    y: f32,
}

impl MouseLook {
    fn pad(&mut self, mouse: Option<MouseState>, config: &LookConfig) -> PadState {
        let Some(m) = mouse.filter(|_| config.on) else {
            *self = Self::default();
            return PadState::default();
        };
        let (dx, dy) = self.last.map_or((0, 0), |(x, y)| (m.position_x - x, m.position_y - y));
        self.last = Some((m.position_x, m.position_y));
        // Polls come every 8 ms and the host's samples do not line up with
        // them: eased, a poll without motion between two with it does not
        // drop the stick to the middle.
        let ease = |held: f32, wanted: f32| held * 0.6 + wanted * 0.4;
        let up = if config.invert_y { 1.0 } else { -1.0 };
        self.x = ease(self.x, dx as f32 * config.sens);
        self.y = ease(self.y, dy as f32 * config.sens * up);
        let shape = |v: f32| {
            if v.abs() < 0.01 { 0.0 } else { v.signum() * (config.floor + (1.0 - config.floor) * v.abs().min(1.0)) }
        };
        let held = |bit: u32| if m.buttons & bit != 0 { 1.0 } else { 0.0 };
        PadState {
            right_x: shape(self.x),
            right_y: shape(self.y),
            right_trigger: held(0b01),
            left_trigger: held(0b10),
            ..Default::default()
        }
    }
}

#[cfg(test)]
fn fallback(keys: &[KeyState]) -> PadState {
    fallback_for_seat(keys, VehicleSeat::None, false)
}

fn apply_trigger_overrides(mut pad: PadState, lt: Option<f32>, rt: Option<f32>) -> PadState {
    if let Some(v) = lt {
        pad.left_trigger = v;
    }
    if let Some(v) = rt {
        pad.right_trigger = v;
    }
    pad
}

fn effective_base_triggers(
    one_pad: bool,
    pads: &[Option<PadState>; PADS],
    keys: &[KeyState],
    seat: VehicleSeat,
    overlay_lt: f32,
    overlay_rt: f32,
) -> (f32, f32) {
    let base = if one_pad {
        pads.iter()
            .flatten()
            .fold(fallback_for_seat(keys, seat, false), |a, b| merged(a, *b))
    } else if let Some(first_pad) = pads.iter().flatten().next().copied() {
        first_pad
    } else {
        fallback_for_seat(keys, seat, false)
    };
    (
        base.left_trigger.max(overlay_lt),
        base.right_trigger.max(overlay_rt),
    )
}

/// Two pads as one: buttons of both, and of each axis and trigger the one
/// pushed further.
fn merged(a: PadState, b: PadState) -> PadState {
    let further = |x: f32, y: f32| if y.abs() > x.abs() { y } else { x };
    PadState {
        buttons: a.buttons | b.buttons,
        left_trigger: further(a.left_trigger, b.left_trigger),
        right_trigger: further(a.right_trigger, b.right_trigger),
        left_x: further(a.left_x, b.left_x),
        left_y: further(a.left_y, b.left_y),
        right_x: further(a.right_x, b.right_x),
        right_y: further(a.right_y, b.right_y),
    }
}

/// Whether the title sees one pad that is always there, fed by the keyboard
/// and by every host pad (on by default; `VICTORY_ONE_PAD=0` shows each host
/// pad as a device of its own, and the stand-in only while there is none).
/// The title keeps to the pad it started with: with the stand-in taken away
/// when a pad was switched on, it showed its controller-disconnected screen
/// until the pad was off again. It also keeps a pad the host lists twice (its
/// own slot and a remapper's) from being two players.
fn one_pad() -> bool {
    std::env::var_os("VICTORY_ONE_PAD").is_none_or(|v| v != "0")
}

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

/// The input object; one per hub.
#[repr(C)]
pub struct Object {
    vtable: &'static Table<30>,
    hub: *const Hub,
}

#[repr(C)]
pub struct Device {
    vtable: &'static Table<29>,
    hub: *const Hub,
    index: usize,
    info: DeviceInfo,
    #[cfg(windows)]
    trigger_info: DeviceInfo,
}

/// What a device says about itself. The title reads `id` (+0x20); the rest
/// follows the public layout and is zero where we have nothing to say.
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // read by title code
struct DeviceInfo {
    size: u32,
    vendor: u16,
    product: u16,
    revision: u16,
    interface: u8,
    collection: u8,
    usage: [u16; 2],
    versions: [u16; 8],
    id: [u8; 32],
    root_id: [u8; 32],
    family: i32,
    capabilities: u32,
    supported_input: u32,
    rumble_motors: u32,
    /// Counts and optional detail pointers.
    rest: [u64; 26],
}

const _: () = assert!(std::mem::offset_of!(DeviceInfo, id) == 0x20);

fn kind(index: usize) -> u32 {
    if index == MOUSE { return MOUSE_KIND; }
    if index == KEYBOARD {
        KEYBOARD_KIND
    } else {
        GAMEPAD_KIND
    }
}

/// Whether `id` is one of our devices' (`APP_LOCAL_DEVICE_ID`), for
/// `XUserFindForDevice`.
pub(crate) fn is_device_id(id: &[u8; 32]) -> bool {
    (0..DEVICES).any(|i| Device::new(i).info.id == *id)
}

/// A device id of ours, for other modules' tests.
#[cfg(test)]
pub(crate) fn a_device_id() -> [u8; 32] {
    Device::new(0).info.id
}

impl Device {
    fn new(index: usize) -> Device {
        let mut id = [0; 32];
        id[..7].copy_from_slice(b"victory");
        id[31] = index as u8 + 1;
        let info = DeviceInfo {
            size: size_of::<DeviceInfo>() as u32,
            id,
            root_id: id,
            supported_input: kind(index),
            // Low and high frequency.
            rumble_motors: if index <= FALLBACK { 0x3 } else { 0 },
            ..Default::default()
        };
        Device {
            vtable: &DEVICE,
            hub: std::ptr::null(),
            index,
            info,
            #[cfg(windows)]
            trigger_info: DeviceInfo { rumble_motors: 0xf, ..info },
        }
    }

    fn hub(&self) -> &'static Hub {
        // SAFETY: set by `Hub::new`; hubs are never freed.
        unsafe { &*self.hub }
    }
}

#[derive(PartialEq)]
enum Value {
    Mouse(MouseState),
    Pad(PadState),
    Keys(Vec<KeyState>),
}

#[repr(C)]
pub struct Reading {
    vtable: &'static Table<33>,
    refs: AtomicU32,
    device: *const Device,
    sequence: u64,
    timestamp: u64,
    value: Value,
}

impl Reading {
    fn kind(&self) -> u32 {
        match self.value {
            Value::Mouse(_) => MOUSE_KIND,
            Value::Pad(_) => GAMEPAD_KIND,
            Value::Keys(_) => KEYBOARD_KIND,
        }
    }
}

/// A counted reference to a reading.
struct Ref(NonNull<Reading>);

impl Ref {
    fn new(reading: Reading) -> Ref {
        Ref(NonNull::from(Box::leak(Box::new(reading))))
    }

    /// Another reference, for the title.
    fn share(&self) -> *const Reading {
        reading_add_ref(self.0.as_ptr());
        self.0.as_ptr()
    }
}

impl Deref for Ref {
    type Target = Reading;
    fn deref(&self) -> &Reading {
        // SAFETY: we hold a reference, so it is alive.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Ref {
    fn drop(&mut self) {
        reading_release(self.0.as_ptr());
    }
}

type DeviceCallback = extern "system" fn(u64, *mut c_void, *const Device, u64, u32, u32);

#[derive(Clone, Copy)]
struct Registration {
    token: u64,
    /// One device's address, or 0 for any.
    device: usize,
    kind: u32,
    status: u32,
    context: usize,
    callback: DeviceCallback,
}

impl Registration {
    fn matches(&self, devices: &[Device; DEVICES], index: usize) -> bool {
        kind(index) & self.kind != 0
            && (self.device == 0 || self.device == &devices[index] as *const Device as usize)
    }

    fn event(&self, device: usize, timestamp: u64, current: u32, previous: u32) -> Event {
        Event {
            registration: *self,
            device,
            timestamp,
            current,
            previous,
        }
    }
}

struct Event {
    registration: Registration,
    device: usize,
    timestamp: u64,
    current: u32,
    previous: u32,
}

#[derive(Default)]
struct Slot {
    connected: bool,
    sequence: u64,
    history: VecDeque<Ref>,
}

struct State {
    slots: [Slot; DEVICES],
    callbacks: Vec<Registration>,
    /// Asynchronous enumerations, delivered by the next poll.
    pending: Vec<Event>,
    /// Device callbacks running now: token and thread.
    running: Vec<(u64, ThreadId)>,
    look: MouseLook,
    /// Host pads that have shown input. Some wireless receivers answer for a
    /// pad that is switched off with a success and an all-zero state: that is
    /// not a device the title can use, and counting it as one would take the
    /// keyboard's stand-in pad away.
    shown_input: [bool; PADS],
}

pub struct Hub {
    object: Object,
    devices: [Device; DEVICES],
    /// Apart from the state: XInput can be slow, and the title reads
    /// readings every frame.
    source: Mutex<Box<dyn Source>>,
    /// The title sees one pad ([`one_pad`]).
    one_pad: bool,
    state: Mutex<State>,
    /// A device callback returned.
    returned: Condvar,
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// SAFETY: the back pointers are set before the hub is shared and never
// change; what changes sits behind the mutex or is atomic.
unsafe impl Send for Hub {}
// SAFETY: as above.
unsafe impl Sync for Hub {}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Microseconds, the clock of every timestamp we hand out.
fn now() -> u64 {
    START.elapsed().as_micros() as u64
}

/// Monotonic microsecond clock shared with native input hooks.
pub fn monotonic_us() -> u64 {
    now()
}

impl Hub {
    fn new(source: Box<dyn Source>, one_pad: bool) -> &'static Hub {
        let hub = Box::into_raw(Box::new(Hub {
            object: Object {
                vtable: &INPUT,
                hub: std::ptr::null(),
            },
            devices: std::array::from_fn(Device::new),
            source: Mutex::new(source),
            one_pad,
            state: Mutex::new(State {
                slots: Default::default(),
                callbacks: Vec::new(),
                pending: Vec::new(),
                running: Vec::new(),
                look: MouseLook::default(),
                shown_input: [false; PADS],
            }),
            returned: Condvar::new(),
        }));
        // SAFETY: just allocated and never freed; nothing else sees it yet.
        unsafe {
            (*hub).object.hub = hub;
            for device in &mut (*hub).devices {
                device.hub = hub;
            }
            &*hub
        }
    }

    /// A hub over the host's input, polled from now on.
    fn start(source: Box<dyn Source>) -> &'static Hub {
        let hub = Hub::new(source, one_pad());
        hub.poll();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(POLL);
                hub.poll();
            }
        });
        hub
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Reads the host once; device callbacks run on the calling thread.
    fn poll(&self) {
        let (pads, keys, mouse, overlay) = {
            let mut source = lock(&self.source);
            let mut pads: [_; PADS] = std::array::from_fn(|slot| source.pad(slot));
            padtape::apply(&mut pads);
            let keys = source.keys();
            let mouse = source.mouse();
            let overlay = source.overlay(&pads, &keys);
            (pads, keys, mouse, overlay)
        };
        let routing = InputRouting {
            one_pad: self.one_pad,
            pads_only: pads_only(),
            menu_open: victory_gpu::SETTINGS_MENU_OPEN.load(Ordering::Relaxed),
            #[cfg(windows)]
            captured_buttons: host::captured_game_buttons(),
            #[cfg(not(windows))]
            captured_buttons: 0,
        };
        let events = self
            .state()
            .poll(&self.devices, routing, pads, keys, mouse, overlay);
        self.deliver(events);
    }

    /// Runs callbacks, never under our lock: they call back into us. One
    /// unregistered since the event was taken does not run, and
    /// `UnregisterCallback` waits for one that runs.
    fn deliver(&self, events: Vec<Event>) {
        let me = std::thread::current().id();
        for e in events {
            let r = e.registration;
            {
                let mut state = self.state();
                if !state.callbacks.iter().any(|c| c.token == r.token) {
                    continue;
                }
                state.running.push((r.token, me));
            }
            (r.callback)(
                r.token,
                r.context as *mut c_void,
                &self.devices[e.device],
                e.timestamp,
                e.current,
                e.previous,
            );
            let mut state = self.state();
            if let Some(i) = state.running.iter().position(|&x| x == (r.token, me)) {
                state.running.swap_remove(i);
            }
            self.returned.notify_all();
        }
    }

    fn index(&self, device: *const Device) -> Option<usize> {
        self.devices.iter().position(|d| std::ptr::eq(d, device))
    }
}

struct InputRouting {
    one_pad: bool,
    pads_only: bool,
    menu_open: bool,
    captured_buttons: u32,
}

impl InputRouting {
    // Apply capture after merging real, emulated and mouse input. F1 already saw the raw pad.
    fn gamepad(&self, mut pad: PadState) -> Value {
        pad.buttons &= !self.captured_buttons;
        Value::Pad(pad)
    }
}

impl State {
    fn poll(
        &mut self,
        devices: &[Device; DEVICES],
        routing: InputRouting,
        pads: [Option<PadState>; PADS],
        keys: Vec<KeyState>,
        mouse: Option<MouseState>,
        overlay: PadOverlay,
    ) -> Vec<Event> {
        let now = now();
        let mut events = std::mem::take(&mut self.pending);
        // Captured mouse motion can drive the stand-in gamepad while GameInput exposes only
        // controller devices. A missing capture or an open menu resets the look.
        let look = self.look.pad(mouse.filter(|_| !routing.menu_open), &LOOK);
        let visible_mouse = mouse.filter(|_| !routing.pads_only);
        self.update(devices, MOUSE, visible_mouse.map(Value::Mouse), now, &mut events);
        // One source only: the keys' stand-in pad and that source merged.
        let base_fallback = fallback_for_seat(&keys, overlay.seat, overlay.vehicle_wheel);
        if routing.one_pad {
            let pad = pads
                .into_iter()
                .flatten()
                .fold(merged(merged(base_fallback, look), overlay.pad), merged);
            let pad = apply_trigger_overrides(pad, overlay.lt_override, overlay.rt_override);
            self.update(devices, FALLBACK, Some(routing.gamepad(pad)), now, &mut events);
            self.update(devices, KEYBOARD, (!routing.pads_only).then_some(Value::Keys(keys)), now, &mut events);
            return events;
        }
        // Counted over the pads actually shown below: an all-zero pad is no
        // device, and must not keep the keyboard's stand-in pad away.
        let mut any_pad = false;
        let mut first_merged = false;
        for (slot, pad) in pads.into_iter().enumerate() {
            // A pad that has never shown input is not a device: it neither
            // takes the keyboard's stand-in pad away nor shows up as a
            // connected device the title could wait on.
            let pad = match pad {
                Some(pad) => {
                    if pad != PadState::default() {
                        self.shown_input[slot] = true;
                    }
                    self.shown_input[slot].then_some(pad)
                }
                None => {
                    self.shown_input[slot] = false;
                    None
                }
            };
            any_pad |= pad.is_some();
            let pad = pad.map(|p| {
                if !first_merged {
                    first_merged = true;
                    apply_trigger_overrides(
                        merged(p, overlay.pad),
                        overlay.lt_override,
                        overlay.rt_override,
                    )
                } else {
                    p
                }
            });
            self.update(devices, slot, pad.map(|pad| routing.gamepad(pad)), now, &mut events);
        }
        let fallback = (!any_pad).then(|| {
            routing.gamepad(apply_trigger_overrides(
                merged(merged(base_fallback, look), overlay.pad),
                overlay.lt_override,
                overlay.rt_override,
            ))
        });
        self.update(devices, FALLBACK, fallback, now, &mut events);
        self.update(devices, KEYBOARD, (!routing.pads_only).then_some(Value::Keys(keys)), now, &mut events);
        events
    }

    /// Records a device's state: a reading when it changed, callbacks when
    /// the device came or went.
    fn update(
        &mut self,
        devices: &[Device; DEVICES],
        index: usize,
        value: Option<Value>,
        now: u64,
        events: &mut Vec<Event>,
    ) {
        let slot = &mut self.slots[index];
        let was = slot.connected;
        slot.connected = value.is_some();
        if let Some(value) = value
            && (!was || slot.history.back().is_none_or(|r| r.value != value))
        {
            slot.sequence += 1;
            if slot.history.len() == HISTORY {
                slot.history.pop_front();
            }
            slot.history.push_back(Ref::new(Reading {
                vtable: &READING,
                refs: AtomicU32::new(1),
                device: &devices[index],
                sequence: slot.sequence,
                timestamp: now,
                value,
            }));
        }
        if was != slot.connected {
            tracing::info!(device = index, connected = !was, "input device");
            let (current, previous) = if was {
                (0, STATUS_CONNECTED)
            } else {
                (STATUS_CONNECTED, 0)
            };
            events.extend(
                self.callbacks
                    .iter()
                    .filter(|r| r.matches(devices, index) && r.status & STATUS_CONNECTED != 0)
                    .map(|r| r.event(index, now, current, previous)),
            );
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Controls {
    Auto,
    Keyboard,
    Gamepad,
    DualSense,
}

#[cfg(windows)]
pub(super) fn controls() -> Controls {
    static MODE: LazyLock<Controls> = LazyLock::new(|| match std::env::var("VICTORY_CONTROLS").as_deref() {
        Ok("keyboard") => Controls::Keyboard,
        Ok("gamepad") => Controls::Gamepad,
        Ok("dualsense") => Controls::DualSense,
        _ => Controls::Auto,
    });
    *MODE
}

/// Whether the title sees pads only, with no keyboard nor mouse device, so it shows its
/// controller prompts from the start. True unless MOUSE AND KEYBOARD is on in F1
/// (`VICTORY_MNK=1`) or CONTROLS is KEYBOARD; GAMEPAD and DUALSENSE are pads only always.
#[cfg(windows)]
pub(crate) fn pads_only() -> bool {
    // The device tests feed keys and a mouse whatever the switches say.
    !cfg!(test) && pads_only_for(controls(), mnk_on())
}

/// [`pads_only`] for a CONTROLS mode and MOUSE AND KEYBOARD.
#[cfg(windows)]
fn pads_only_for(controls: Controls, mnk: bool) -> bool {
    match controls {
        Controls::Gamepad | Controls::DualSense => true,
        Controls::Keyboard => false,
        Controls::Auto => !mnk,
    }
}

/// Whether the active input path uses the keys pictured by the stock prompt renderer.
#[cfg(windows)]
pub fn uses_stock_key_prompts() -> bool {
    stock_key_prompts_for(
        controls(), mnk_on(), native_mouse_enabled(),
        std::env::var_os("VICTORY_MNK_BINDINGS").is_some(),
    )
}

#[cfg(windows)]
fn stock_key_prompts_for(mode: Controls, mnk: bool, native_mouse: bool, bindings_set: bool) -> bool {
    // The launcher also supplies bindings.ini in native mouse mode. Only the legacy
    // sampler consumes that profile in fallback_for_seat; the native path uses fallback_key.
    !pads_only_for(mode, mnk) && (native_mouse || !bindings_set)
}

/// MOUSE AND KEYBOARD in F1 (`VICTORY_MNK=1`).
#[cfg(windows)]
fn mnk_on() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_MNK").is_some_and(|v| v == "1"));
    *ON
}
#[cfg(not(windows))]
pub(crate) fn pads_only() -> bool {
    false
}

/// Whether the title's prompts are to show keys: MOUSE AND KEYBOARD on in F1 or CONTROLS
/// KEYBOARD, the opposite of [`pads_only`]. GAMEPAD and DUALSENSE never.
#[cfg(windows)]
pub fn key_prompts() -> bool {
    !pads_only_for(controls(), mnk_on())
}

/// Pick PlayStation artwork from the physical pad at startup. A remapper's
/// virtual Xbox pad can still own gameplay without choosing the artwork.
#[cfg(windows)]
pub fn prefers_playstation_prompts() -> bool {
    match controls() {
        Controls::DualSense => true,
        Controls::Keyboard => false,
        Controls::Auto | Controls::Gamepad => {
            playstation::mode() != playstation::Mode::Off
                && playstation::ready_at_start()
        }
    }
}
#[cfg(not(windows))]
pub fn key_prompts() -> bool {
    false
}

/// The keys MOUSE AND KEYBOARD binds to each gamepad control (`bindings.ini`), for the
/// keyboard prompts; `None` while it is off or its file does not read.
#[cfg(windows)]
pub fn prompt_keys() -> Option<Vec<(victory_core::pad::PadControl, Vec<u8>)>> {
    mnk::prompt_keys()
}
#[cfg(not(windows))]
pub fn prompt_keys() -> Option<Vec<(victory_core::pad::PadControl, Vec<u8>)>> {
    None
}

#[cfg(windows)]
fn host() -> Box<dyn Source> {
    Box::new(host::Host::default())
}

#[cfg(not(windows))]
fn host() -> Box<dyn Source> {
    struct Nothing;
    impl Source for Nothing {
        fn pad(&mut self, _: usize) -> Option<PadState> {
            None
        }
        fn keys(&mut self) -> Vec<KeyState> {
            Vec::new()
        }
        fn rumble(&mut self, _: usize, _: [u16; 4]) {}
    }
    Box::new(Nothing)
}

static HUB: LazyLock<&'static Hub> = LazyLock::new(|| Hub::start(host()));

type This = *const Object;
type Out = *mut *const c_void;

/// The DLL's only export (ordinal 1): the input object, static and shared.
pub extern "system" fn GameInputCreate(out: *mut This) -> HRESULT {
    tracing::info!("GameInputCreate");
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes room for a pointer.
    unsafe { out.write(&HUB.object) };
    S_OK
}

fn hub(this: This) -> &'static Hub {
    // SAFETY: `this` is a hub's object; hubs are never freed.
    unsafe { &*(*this).hub }
}

/// Clears a COM out pointer and returns `hr`.
fn fail(out: Out, hr: HRESULT) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null()) };
    }
    hr
}

/// Gives the title a reference to `reading`, or fails as with none.
fn hand(out: Out, reading: Option<&Ref>) -> HRESULT {
    match reading {
        _ if out.is_null() => E_INVALIDARG,
        Some(reading) => {
            // SAFETY: checked non-null; the title passes room for a pointer.
            unsafe { out.write(reading.share().cast()) };
            S_OK
        }
        None => fail(out, READING_NOT_FOUND),
    }
}

extern "system" fn no_interface(_: *const c_void, _iid: *const c_void, out: Out) -> HRESULT {
    tracing::warn!("input QueryInterface not implemented");
    fail(out, E_NOINTERFACE)
}
/// The input object and devices live as long as the process.
extern "system" fn add_ref(_: *const c_void) -> u32 {
    1
}

extern "system" fn timestamp(_: This) -> u64 {
    now()
}

extern "system" fn current_reading(
    this: This,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let state = hub.state();
    let newest = |i: usize| {
        state.slots[i]
            .history
            .back()
            .filter(|r| r.kind() & kind != 0)
    };
    let found = if device.is_null() {
        (0..DEVICES)
            .filter(|&i| state.slots[i].connected)
            .filter_map(newest)
            .max_by_key(|r| r.timestamp)
    } else {
        match hub.index(device) {
            None => return fail(out, E_INVALIDARG),
            Some(i) if !state.slots[i].connected => return fail(out, DEVICE_DISCONNECTED),
            Some(i) => newest(i),
        }
    };
    tracing::trace!(
        kind = format_args!("{kind:#x}"),
        device = ?hub.index(device),
        sequence = found.map(|r| r.sequence),
        "current reading"
    );
    hand(out, found)
}

/// The reading after (`forward`) or before `reference` on its device.
fn relative(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
    forward: bool,
) -> HRESULT {
    if reference.is_null() {
        return fail(out, E_INVALIDARG);
    }
    let hub = hub(this);
    // SAFETY: a reading we handed out and the title still holds.
    let reference = unsafe { &*reference };
    // shortcut: with no device given only the reference's device is walked,
    // not every device's readings in time order; the title walks
    // only keyboard readings (one device) and the current pad's previous one.
    let Some(index) = hub.index(reference.device) else {
        return fail(out, E_INVALIDARG);
    };
    if !device.is_null() && !std::ptr::eq(device, reference.device) {
        return fail(out, E_INVALIDARG);
    }
    let state = hub.state();
    let history = &state.slots[index].history;
    if history
        .front()
        .is_none_or(|oldest| reference.sequence < oldest.sequence)
    {
        return fail(out, REFERENCE_TOO_OLD);
    }
    let wanted = |r: &&Ref| r.kind() & kind != 0;
    let found = if forward {
        history
            .iter()
            .filter(|r| r.sequence > reference.sequence)
            .find(wanted)
    } else {
        history
            .iter()
            .rev()
            .filter(|r| r.sequence < reference.sequence)
            .find(wanted)
    };
    hand(out, found)
}
extern "system" fn next_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, true)
}
extern "system" fn previous_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, false)
}
/// The device's reading at `time`, among those still kept.
extern "system" fn temporal_reading(
    this: This,
    time: u64,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let Some(index) = hub.index(device) else {
        return fail(out, E_INVALIDARG);
    };
    let state = hub.state();
    let history = &state.slots[index].history;
    hand(out, history.iter().rev().find(|r| r.timestamp <= time))
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn token(out: *mut u64) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)) };
    }
    S_OK
}

/// Reading callbacks are not implemented here, and the title polls instead of
/// registering one. The platform refuses the registration too (measured on
/// the host's GameInput.dll: E_NOTIMPL with the token cleared), so a title
/// that checks the HRESULT falls back to polling instead of waiting for
/// callbacks this runtime would never call.
extern "system" fn register_reading(
    _: This,
    _device: *const c_void,
    _kind: u32,
    _threshold: f32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(0) };
    }
    E_NOTIMPL
}

/// Device callbacks run on our poll thread when a device comes or goes.
/// Enumeration reports the devices already there: blocking on the caller's
/// thread before we return (the title registers holding a lock its callback
/// takes again), asynchronous on the next poll.
extern "system" fn register_device(
    this: This,
    device: *const Device,
    kind: u32,
    status: u32,
    enumeration: u32,
    context: *mut c_void,
    callback: Option<DeviceCallback>,
    out: *mut u64,
) -> HRESULT {
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let hub = hub(this);
    let registration = Registration {
        token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        device: device as usize,
        kind,
        status,
        context: context as usize,
        callback,
    };
    let mut found = Vec::new();
    {
        let mut state = hub.state();
        if enumeration != 0 && status & STATUS_CONNECTED != 0 {
            let now = now();
            found = (0..DEVICES)
                .filter(|&i| state.slots[i].connected && registration.matches(&hub.devices, i))
                .map(|i| registration.event(i, now, STATUS_CONNECTED, 0))
                .collect();
        }
        tracing::info!(
            kind = format_args!("{kind:#x}"),
            enumeration,
            devices = found.len(),
            "input device callback"
        );
        state.callbacks.push(registration);
        if enumeration == ASYNC_ENUMERATION {
            state.pending.append(&mut found);
        }
    }
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(registration.token) };
    }
    hub.deliver(found);
    S_OK
}
/// The system button callback (guide, share and the like): a registration and
/// its token; no callback ever runs. Its button filter comes between the
/// device and the context (six arguments), so it cannot share the
/// keyboard-layout handler below.
extern "system" fn register_button(
    _: This,
    _device: *const c_void,
    _button: u32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

/// Keyboard layout callbacks: a registration and its token; the layout never
/// changes here.
extern "system" fn register_layout(
    _: This,
    _device: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

fn forget(this: This, token: u64) {
    let mut state = hub(this).state();
    state.callbacks.retain(|r| r.token != token);
    state.pending.retain(|e| e.registration.token != token);
}
extern "system" fn stop_callback(this: This, token: u64) {
    forget(this, token);
}
/// Stops the callback, then waits up to `timeout` µs for a call of it that
/// is running; false on time-out, or from inside that callback (it cannot
/// wait for itself), as documented. Either way it is never called again.
extern "system" fn unregister_callback(this: This, token: u64, timeout: u64) -> bool {
    forget(this, token);
    let hub = hub(this);
    let me = std::thread::current().id();
    let deadline = Instant::now().checked_add(Duration::from_micros(timeout));
    let mut state = hub.state();
    loop {
        let running = state.running.iter().filter(|r| r.0 == token);
        if running.clone().any(|r| r.1 == me) {
            return false;
        }
        if running.count() == 0 {
            return true;
        }
        state = match deadline {
            None => hub.returned.wait(state).unwrap_or_else(PoisonError::into_inner),
            Some(deadline) => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let waited = hub.returned.wait_timeout(state, left);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
        };
    }
}

/// Dispatcher and aggregate device: no title of ours asks for them.
extern "system" fn create_dispatcher(_: This, out: Out) -> HRESULT {
    tracing::warn!("input dispatcher not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn create_aggregate(_: This, _kind: u32, out: Out) -> HRESULT {
    tracing::warn!("aggregate input device not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn find_by_id(this: This, id: *const [u8; 32], out: Out) -> HRESULT {
    if id.is_null() || out.is_null() {
        return fail(out, E_INVALIDARG);
    }
    // SAFETY: checked non-null; the title passes a device id.
    let id = unsafe { &*id };
    match hub(this).devices.iter().find(|d| d.info.id == *id
        && (d.index != MOUSE || hub(this).state().slots[MOUSE].connected)) {
        Some(device) => {
            // SAFETY: checked non-null.
            unsafe { out.write((device as *const Device).cast()) };
            S_OK
        }
        None => fail(out, DEVICE_NOT_FOUND),
    }
}
/// Lookup by object, platform handle or platform string: our devices have
/// none of these.
extern "system" fn find_device(_: This, _value: *const c_void, out: Out) -> HRESULT {
    fail(out, DEVICE_NOT_FOUND)
}
extern "system" fn enable_oem_device(
    _: This,
    _vendor: u16,
    _product: u16,
    _interface: u8,
    _collection: u8,
) -> HRESULT {
    S_OK
}
extern "system" fn set_focus_policy(_: This, _policy: u32) {}

static INPUT: Table<30> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    timestamp as *const (),           // 0x18
    current_reading as *const (),     // 0x20
    next_reading as *const (),        // 0x28
    previous_reading as *const (),    // 0x30
    temporal_reading as *const (),    // 0x38
    register_reading as *const (),    // 0x40
    register_device as *const (),     // 0x48
    register_button as *const (),     // 0x50 guide button
    register_layout as *const (),     // 0x58 keyboard layout
    stop_callback as *const (),       // 0x60
    unregister_callback as *const (), // 0x68
    create_dispatcher as *const (),   // 0x70
    create_aggregate as *const (),    // 0x78
    find_by_id as *const (),          // 0x80
    find_device as *const (),         // 0x88 by object
    find_device as *const (),         // 0x90 by platform handle
    find_device as *const (),         // 0x98 by platform string
    enable_oem_device as *const (),   // 0xa0
    set_focus_policy as *const (),    // 0xa8
    beyond_input::<0xb0> as *const (),
    beyond_input::<0xb8> as *const (),
    beyond_input::<0xc0> as *const (),
    beyond_input::<0xc8> as *const (),
    beyond_input::<0xd0> as *const (),
    beyond_input::<0xd8> as *const (),
    beyond_input::<0xe0> as *const (),
    beyond_input::<0xe8> as *const (),
]);

extern "system" fn device_info(this: *const Device) -> *const DeviceInfo {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    #[cfg(windows)]
    if device.index <= FALLBACK && playstation::triggers_enabled() {
        let hub = device.hub();
        if (device.index < PADS || hub.one_pad)
            && lock(&hub.source).has_trigger_motors((!hub.one_pad).then_some(device.index))
        {
            return &device.trigger_info;
        }
    }
    &device.info
}
extern "system" fn device_status(this: *const Device) -> u32 {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    if device.hub().state().slots[device.index].connected {
        STATUS_CONNECTED
    } else {
        0
    }
}
// shortcut: trigger motors are dropped (XInput has none). The host API that
// drives them without a redistributable is Windows.Gaming.Input (WinRT
// `Gamepad.Vibration`), which needs WinRT bindings this crate lacks outside
// diagnostics builds; the title sends trigger levels in slot 0x50.
/// `GameInputBatteryState`: four rates and capacities, then the status.
#[repr(C)]
struct BatteryState {
    charge_rate: f32,
    max_charge_rate: f32,
    remaining_capacity: f32,
    full_charge_capacity: f32,
    status: i32,
}

/// `GetBatteryState`: XInput does not say, so the status is
/// `GameInputBatteryUnknown` with no figures.
extern "system" fn battery_state(_: *const Device, out: *mut BatteryState) {
    const UNKNOWN: i32 = -1;
    if !out.is_null() {
        // SAFETY: the title passes room for the structure.
        unsafe {
            out.write(BatteryState {
                charge_rate: 0.0,
                max_charge_rate: 0.0,
                remaining_capacity: 0.0,
                full_charge_capacity: 0.0,
                status: UNKNOWN,
            });
        }
    }
}

/// `IsForceFeedbackMotorPoweredOn`: no force-feedback motors are reported.
extern "system" fn motor_powered_on(_: *const Device, _motor: u32) -> bool {
    false
}

/// `AcquireExclusiveRawDeviceAccess`: raw device access is not offered.
extern "system" fn exclusive_raw_access(_: *const Device, _timeout_us: u64) -> bool {
    false
}

extern "system" fn set_rumble(this: *const Device, params: *const [f32; 4]) {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    let one_pad = device.hub().one_pad;
    if device.index >= PADS && !(one_pad && device.index == FALLBACK) {
        return;
    }
    let levels = if params.is_null() {
        [0.0; 4]
    } else {
        // SAFETY: checked non-null; four motor levels.
        unsafe { *params }
    };
    let speeds = levels.map(|level| (level.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16);
    let mut source = lock(&device.hub().source);
    if one_pad {
        // The one pad is every host pad.
        for slot in 0..PADS {
            if source.pad(slot).is_some() {
                source.rumble(slot, speeds);
            }
        }
    } else {
        source.rumble(device.index, speeds);
    }
}
extern "system" fn unsupported<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device method not implemented"
    );
    E_NOTIMPL
}

/// Past the methods we know, so that a method a newer title adds logs
/// instead of jumping into whatever follows the table. The input object's.
extern "system" fn beyond_input<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input object method not implemented"
    );
    E_NOTIMPL
}

/// The same for a device's.
extern "system" fn beyond_device<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device method not implemented"
    );
    E_NOTIMPL
}

/// The same for a reading's. Its methods return a bool, a count, a value or
/// nothing, never a result code, so this answers 0 like the unwritten ones.
extern "system" fn beyond_reading<const SLOT: usize>(_: *const c_void) -> usize {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input reading method not implemented"
    );
    0
}

static DEVICE: Table<29> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    device_info as *const (),         // 0x18
    device_status as *const (),       // 0x20
    battery_state as *const (),       // 0x28 battery
    unsupported::<0x30> as *const (), // force feedback
    motor_powered_on as *const (),    // 0x38 force feedback motor powered on
    unsupported::<0x40> as *const (), //
    unsupported::<0x48> as *const (), // haptics
    set_rumble as *const (),          // 0x50
    unsupported::<0x58> as *const (), // input synchronization
    unsupported::<0x60> as *const (), //
    unsupported::<0x68> as *const (), // power off
    unsupported::<0x70> as *const (), // raw device access
    unsupported::<0x78> as *const (), //
    unsupported::<0x80> as *const (), //
    unsupported::<0x88> as *const (), //
    unsupported::<0x90> as *const (), //
    unsupported::<0x98> as *const (), //
    exclusive_raw_access as *const (), // 0xa0 exclusive raw device access
    beyond_device::<0xa8> as *const (),
    beyond_device::<0xb0> as *const (),
    beyond_device::<0xb8> as *const (),
    beyond_device::<0xc0> as *const (),
    beyond_device::<0xc8> as *const (),
    beyond_device::<0xd0> as *const (),
    beyond_device::<0xd8> as *const (),
    beyond_device::<0xe0> as *const (),
]);

fn reading<'a>(this: *const Reading) -> &'a Reading {
    // SAFETY: a reading we handed out and the title still holds.
    unsafe { &*this }
}
extern "system" fn reading_add_ref(this: *const Reading) -> u32 {
    reading(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
extern "system" fn reading_release(this: *const Reading) -> u32 {
    let left = reading(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference is gone; `Ref::new` boxed it.
        drop(unsafe { Box::from_raw(this.cast_mut()) });
    }
    left
}
extern "system" fn input_kind(this: *const Reading) -> u32 {
    reading(this).kind()
}
extern "system" fn sequence_number(this: *const Reading, kind: u32) -> u64 {
    let reading = reading(this);
    if reading.kind() & kind != 0 {
        reading.sequence
    } else {
        0
    }
}
extern "system" fn reading_timestamp(this: *const Reading) -> u64 {
    reading(this).timestamp
}
extern "system" fn reading_device(this: *const Reading, out: *mut *const Device) {
    if !out.is_null() {
        // SAFETY: checked non-null; devices need no reference.
        unsafe { out.write(reading(this).device) };
    }
}
extern "system" fn key_count(this: *const Reading) -> u32 {
    match &reading(this).value {
        Value::Keys(keys) => keys.len() as u32,
        _ => 0,
    }
}
extern "system" fn key_state(this: *const Reading, count: u32, out: *mut KeyState) -> u32 {
    let Value::Keys(keys) = &reading(this).value else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    let n = keys.len().min(count as usize);
    // SAFETY: the title passes room for `count` keys.
    unsafe { std::ptr::copy_nonoverlapping(keys.as_ptr(), out, n) };
    n as u32
}
extern "system" fn gamepad_state(this: *const Reading, out: *mut PadState) -> bool {
    let r = reading(this);
    match &r.value {
        Value::Pad(state) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(*state) };
            PAD_DELIVERED_TS.fetch_max(r.timestamp, Ordering::Relaxed);
            true
        }
        _ => false,
    }
}
extern "system" fn mouse_state(this: *const Reading, out: *mut MouseState) -> bool {
    if let Value::Mouse(state) = &reading(this).value && !out.is_null() {
        // SAFETY: the caller supplies room for one v0 mouse state.
        unsafe { out.write(*state) };
        return true;
    }
    false
}
/// `GetRawReport`: no raw reports; the out pointer is cleared so a title
/// never reads a stale one.
extern "system" fn raw_report(_: *const c_void, out: *mut *mut c_void) -> bool {
    if !out.is_null() {
        // SAFETY: the title passes room for a pointer or null.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    false
}

/// Kinds our devices do not have: no count, no state.
extern "system" fn nothing(_: *const c_void) -> usize {
    0
}

static READING: Table<33> = Table([
    no_interface as *const (),      // 0x00
    reading_add_ref as *const (),   // 0x08
    reading_release as *const (),   // 0x10
    input_kind as *const (),        // 0x18
    sequence_number as *const (),   // 0x20
    reading_timestamp as *const (), // 0x28
    reading_device as *const (),    // 0x30
    raw_report as *const (),        // 0x38 raw report
    nothing as *const (),           // 0x40 controller axes, buttons, switches
    nothing as *const (),           // 0x48
    nothing as *const (),           // 0x50
    nothing as *const (),           // 0x58
    nothing as *const (),           // 0x60
    nothing as *const (),           // 0x68
    key_count as *const (),         // 0x70
    key_state as *const (),         // 0x78
    mouse_state as *const (),       // 0x80 mouse
    nothing as *const (),           // 0x88 touch
    nothing as *const (),           // 0x90
    nothing as *const (),           // 0x98 motion
    nothing as *const (),           // 0xa0 arcade stick
    nothing as *const (),           // 0xa8 flight stick
    gamepad_state as *const (),     // 0xb0
    nothing as *const (),           // 0xb8 racing wheel
    nothing as *const (),           // 0xc0 UI navigation
    beyond_reading::<0xc8> as *const (),
    beyond_reading::<0xd0> as *const (),
    beyond_reading::<0xd8> as *const (),
    beyond_reading::<0xe0> as *const (),
    beyond_reading::<0xe8> as *const (),
    beyond_reading::<0xf0> as *const (),
    beyond_reading::<0xf8> as *const (),
    beyond_reading::<0x100> as *const (),
]);

pub(crate) fn module() -> HleModule {
    #[cfg(windows)]
    victory_mods::input::register_reader(host::read_mod_input);
    HleModule {
        name: "gameinput",
        dlls: &["gameinput.dll"],
        // Titles import it by ordinal only.
        exports: vec![HleExport {
            name: "#1",
            address: GameInputCreate as *const () as usize,
        }],
    }
}

/// Native mouse capture & radian-hook shared state (`#[cfg(windows)]` + tests).
const DEFAULT_MOUSE_SENS: f32 = 0.0015;
const MIN_MOUSE_SENS: f32 = 0.00005;
const MAX_MOUSE_SENS: f32 = 0.05;
const DEFAULT_WHEEL_SENS: f32 = 0.008;
const MIN_WHEEL_SENS: f32 = 0.0005;
const MAX_WHEEL_SENS: f32 = 0.1;
const DEFAULT_MAP_DRAG_SENS: f32 = 2.5;
const MIN_MAP_DRAG_SENS: f32 = 0.05;
const MAX_MAP_DRAG_SENS: f32 = 50.0;
const MAP_DRAG_THRESHOLD_SQ: i32 = 16; // 4 px drag deadzone
const WHEEL_DEADZONE: f32 = 0.28;
const WHEEL_MIN_DEFLECTION: f32 = 0.90;
const WHEEL_MIN_PHASE_US: u64 = 45_000;
const WHEEL_STALL_CAP_US: u64 = 500_000;
const UI_PHASE_MIN_US: u64 = 12_000;
const UI_PHASE_FALLBACK_US: u64 = 80_000;
const HALF_F32_BITS: u32 = 0x3f00_0000;

static MENU_MOUSE_ON: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_MENU_MOUSE").is_none_or(|v| v != "0"));
static MOUSE_INVERT_Y: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_MOUSE_INVERT_Y").is_some_and(|v| v == "1"));
static WHEEL_SCROLL_INVERT: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_WHEEL_SCROLL_INVERT").is_some_and(|v| v == "1"));
static MAP_DRAG_INVERT: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_MAP_DRAG_INVERT").is_some_and(|v| v == "1"));
static MOUSE_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_MOUSE_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_MOUSE_SENS)
        .clamp(MIN_MOUSE_SENS, MAX_MOUSE_SENS);
    AtomicU32::new(sens.to_bits())
});
static WHEEL_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_WHEEL_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_WHEEL_SENS)
        .clamp(MIN_WHEEL_SENS, MAX_WHEEL_SENS);
    AtomicU32::new(sens.to_bits())
});
static MAP_DRAG_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_MAP_DRAG_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_MAP_DRAG_SENS)
        .clamp(MIN_MAP_DRAG_SENS, MAX_MAP_DRAG_SENS);
    AtomicU32::new(sens.to_bits())
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WheelPhase {
    #[default]
    Idle,
    PreRelease {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
    Pulse {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
    Gap {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
}

#[derive(Clone, Copy, Debug, Default)]
struct WheelState {
    active: bool,
    cursor_initialized: bool,
    cx: f32,
    cy: f32,
    wheel_rem: i32,
    scroll_steps: i32,
    phase: WheelPhase,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct RadialWheelOut {
    right_x: f32,
    right_y: f32,
    lt_override: Option<f32>,
    rt_override: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default)]
struct WheelStepCtx {
    now_us: u64,
    engine_time_ms: Option<u32>,
    pad_delivered_ts: u64,
    base_lt: f32,
    base_rt: f32,
}

static WHEEL_STATE: Mutex<WheelState> = Mutex::new(WheelState {
    active: false,
    cursor_initialized: false,
    cx: 0.0,
    cy: 0.0,
    wheel_rem: 0,
    scroll_steps: 0,
    phase: WheelPhase::Idle,
});

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MapDragStep {
    pub prev_norm: [f32; 2],
    pub cur_norm: [f32; 2],
    pub dx_px: i32,
    pub dy_px: i32,
}

static PAD_DELIVERED_TS: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static WAS_MENU_OPEN: AtomicBool = AtomicBool::new(false);
static USER_WANT_CAPTURE: AtomicBool = AtomicBool::new(true);
// Zero while released, otherwise the HWND that receives WM_INPUT and owns the cursor clip.
static CAPTURE_WINDOW: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static CAPTURE_TRANSITION: Mutex<()> = Mutex::new(());
static SWALLOW_LMB: AtomicBool = AtomicBool::new(false);
static SWALLOW_RMB: AtomicBool = AtomicBool::new(false);
static SWALLOW_MMB: AtomicBool = AtomicBool::new(false);
static RAW_DX: AtomicI32 = AtomicI32::new(0);
static RAW_DY: AtomicI32 = AtomicI32::new(0);
static MAP_DRAG_DX: AtomicI32 = AtomicI32::new(0);
static MAP_DRAG_DY: AtomicI32 = AtomicI32::new(0);
static MAP_DRAG_STEP: Mutex<Option<MapDragStep>> = Mutex::new(None);
static MAP_ZOOM_WHEEL_DELTA: AtomicI32 = AtomicI32::new(0);
static MAP_MOUSE_CURSOR_ACTIVE: AtomicBool = AtomicBool::new(false);
static UI_CURSOR_NX_BITS: AtomicU32 = AtomicU32::new(HALF_F32_BITS);
static UI_CURSOR_NY_BITS: AtomicU32 = AtomicU32::new(HALF_F32_BITS);
static LAST_CLIENT_XY: Mutex<Option<(i32, i32)>> = Mutex::new(None);
static MENU_HOVER_SEQ: AtomicU64 = AtomicU64::new(0);
static MENU_HOVER_CONSUMED_SEQ: AtomicU64 = AtomicU64::new(0);
static MAP_CURSOR_SEQ: AtomicU64 = AtomicU64::new(0);
static MAP_CURSOR_CONSUMED_SEQ: AtomicU64 = AtomicU64::new(0);
static BLEND_LATCH: Mutex<(usize, u64, i32, i32)> = Mutex::new((0, 0, 0, 0));

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UiMode {
    #[default]
    None,
    Menu,
    Map,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputMode {
    F1Menu,
    Map,
    Menu,
    RadialWheel,
    Gameplay,
    Idle,
}

fn resolve_input_mode(
    f1_open: bool,
    map_active: bool,
    menu_or_paused: bool,
    radial_wheel_active: bool,
    captured: bool,
) -> InputMode {
    if f1_open {
        InputMode::F1Menu
    } else if map_active {
        InputMode::Map
    } else if menu_or_paused {
        InputMode::Menu
    } else if radial_wheel_active && captured {
        InputMode::RadialWheel
    } else if captured {
        InputMode::Gameplay
    } else {
        InputMode::Idle
    }
}

fn resolve_ui_mode(
    f1_open: bool,
    menu_mouse: bool,
    map_active: bool,
    menu_or_paused: bool,
) -> UiMode {
    if f1_open || !menu_mouse {
        UiMode::None
    } else if map_active {
        UiMode::Map
    } else if menu_or_paused {
        UiMode::Menu
    } else {
        UiMode::None
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UiWheelPhase {
    #[default]
    Idle,
    Pulse {
        positive: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
    Gap {
        positive: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BtnPulse {
    button: u32,
    start_us: u64,
    start_engine_ms: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default)]
struct PhysMouseButtons {
    lmb: bool,
    rmb: bool,
    mmb: bool,
    xb1: bool,
    xb2: bool,
}

#[derive(Clone, Debug, Default)]
struct UiState {
    mode: UiMode,
    swallow_entry_lmb: bool,
    swallow_entry_rmb: bool,
    swallow_entry_mmb: bool,
    lmb_down: bool,
    lmb_origin: (i32, i32),
    lmb_last: (i32, i32),
    lmb_origin_norm: [f32; 2],
    lmb_last_norm: [f32; 2],
    lmb_dragged: bool,
    mmb_down: bool,
    mmb_origin: (i32, i32),
    mmb_last: (i32, i32),
    mmb_origin_norm: [f32; 2],
    mmb_last_norm: [f32; 2],
    mmb_dragged: bool,
    rmb_down: bool,
    xb1_down: bool,
    xb2_down: bool,
    pulses: Vec<BtnPulse>,
    wheel_rem: i32,
    wheel_steps: i32,
    wheel_phase: UiWheelPhase,
}

impl UiState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn is_map_dragging(&self) -> bool {
        self.mode == UiMode::Map && (self.lmb_dragged || self.mmb_dragged)
    }

    fn is_map_button_held(&self) -> bool {
        self.mode == UiMode::Map && (self.lmb_down || self.mmb_down)
    }

    fn sync_mode(
        &mut self,
        next: UiMode,
        physical_lmb: bool,
        physical_rmb: bool,
        physical_mmb: bool,
    ) -> bool {
        if self.mode == next {
            return false;
        }
        let was_dragging = self.is_map_dragging();
        self.reset();
        self.mode = next;
        if next != UiMode::None {
            self.swallow_entry_lmb = physical_lmb;
            self.swallow_entry_rmb = physical_rmb;
            self.swallow_entry_mmb = physical_mmb;
        }
        was_dragging
    }

    fn push_pulse(&mut self, button: u32, ctx: WheelStepCtx) {
        self.pulses.retain(|p| p.button != button);
        self.pulses.push(BtnPulse {
            button,
            start_us: ctx.now_us,
            start_engine_ms: ctx.engine_time_ms,
        });
    }

    fn on_lmb_down_norm(
        &mut self,
        mode: UiMode,
        x: i32,
        y: i32,
        norm: [f32; 2],
        ctx: WheelStepCtx,
    ) {
        if mode == UiMode::None {
            self.reset();
            return;
        }
        self.mode = mode;
        if self.swallow_entry_lmb {
            return;
        }
        self.lmb_down = true;
        self.lmb_origin = (x, y);
        self.lmb_last = (x, y);
        self.lmb_origin_norm = norm;
        self.lmb_last_norm = norm;
        self.lmb_dragged = false;
        if mode == UiMode::Menu {
            self.push_pulse(A, ctx);
        }
    }

    #[cfg(test)]
    fn on_lmb_down(&mut self, mode: UiMode, x: i32, y: i32, ctx: WheelStepCtx) {
        self.on_lmb_down_norm(mode, x, y, [0.5, 0.5], ctx);
    }

    fn on_mouse_move_with_norm(
        &mut self,
        mode: UiMode,
        x: i32,
        y: i32,
        cur_norm: [f32; 2],
    ) -> (i32, i32, bool, [f32; 2]) {
        if mode != UiMode::Map {
            return (0, 0, false, cur_norm);
        }
        self.mode = mode;
        let was_dragging = self.lmb_dragged || self.mmb_dragged;
        let mut dx = 0;
        let mut dy = 0;
        let mut moved_from_lmb = false;
        let mut step_prev_norm = cur_norm;

        if self.lmb_down {
            if !self.lmb_dragged {
                let ddx = x - self.lmb_origin.0;
                let ddy = y - self.lmb_origin.1;
                if ddx * ddx + ddy * ddy >= MAP_DRAG_THRESHOLD_SQ {
                    self.lmb_dragged = true;
                    self.lmb_last = (x, y);
                    dx += ddx;
                    dy += ddy;
                    moved_from_lmb = true;
                    step_prev_norm = self.lmb_origin_norm;
                    self.lmb_last_norm = cur_norm;
                }
            } else {
                dx += x - self.lmb_last.0;
                dy += y - self.lmb_last.1;
                self.lmb_last = (x, y);
                moved_from_lmb = true;
                step_prev_norm = self.lmb_last_norm;
                self.lmb_last_norm = cur_norm;
            }
        }

        if self.mmb_down {
            if !self.mmb_dragged {
                let ddx = x - self.mmb_origin.0;
                let ddy = y - self.mmb_origin.1;
                if ddx * ddx + ddy * ddy >= MAP_DRAG_THRESHOLD_SQ {
                    self.mmb_dragged = true;
                    self.mmb_last = (x, y);
                    if !moved_from_lmb {
                        dx += ddx;
                        dy += ddy;
                        step_prev_norm = self.mmb_origin_norm;
                    }
                    self.mmb_last_norm = cur_norm;
                }
            } else {
                if !moved_from_lmb {
                    dx += x - self.mmb_last.0;
                    dy += y - self.mmb_last.1;
                    step_prev_norm = self.mmb_last_norm;
                }
                self.mmb_last = (x, y);
                self.mmb_last_norm = cur_norm;
            }
        }

        let now_dragging = self.lmb_dragged || self.mmb_dragged;
        (dx, dy, !was_dragging && now_dragging, step_prev_norm)
    }

    #[cfg(test)]
    fn on_mouse_move(&mut self, mode: UiMode, x: i32, y: i32) -> (i32, i32, bool) {
        let (dx, dy, started, _) =
            self.on_mouse_move_with_norm(mode, x, y, [0.5, 0.5]);
        (dx, dy, started)
    }

    fn on_lmb_up(&mut self, mode: UiMode, ctx: WheelStepCtx) -> bool {
        self.swallow_entry_lmb = false;
        let was_down = std::mem::replace(&mut self.lmb_down, false);
        let was_dragged = std::mem::replace(&mut self.lmb_dragged, false);
        if mode == UiMode::Map && was_down && !was_dragged {
            self.push_pulse(A, ctx);
        }
        was_dragged && !self.mmb_dragged
    }

    fn on_mmb_down_norm(&mut self, mode: UiMode, x: i32, y: i32, norm: [f32; 2]) {
        if mode != UiMode::Map {
            return;
        }
        self.mode = mode;
        if self.swallow_entry_mmb {
            return;
        }
        self.mmb_down = true;
        self.mmb_origin = (x, y);
        self.mmb_last = (x, y);
        self.mmb_origin_norm = norm;
        self.mmb_last_norm = norm;
        self.mmb_dragged = false;
    }

    #[cfg(test)]
    fn on_mmb_down(&mut self, mode: UiMode, x: i32, y: i32) {
        self.on_mmb_down_norm(mode, x, y, [0.5, 0.5]);
    }

    fn on_mmb_up(&mut self, mode: UiMode, ctx: WheelStepCtx) -> bool {
        self.swallow_entry_mmb = false;
        let was_down = std::mem::replace(&mut self.mmb_down, false);
        let was_dragged = std::mem::replace(&mut self.mmb_dragged, false);
        if mode == UiMode::Map && was_down && !was_dragged {
            self.push_pulse(X, ctx);
        }
        was_dragged && !self.lmb_dragged
    }

    fn on_rmb_down(&mut self, mode: UiMode, ctx: WheelStepCtx) {
        if mode == UiMode::None {
            return;
        }
        self.mode = mode;
        if self.swallow_entry_rmb {
            return;
        }
        self.rmb_down = true;
        self.push_pulse(B, ctx);
    }

    fn on_rmb_up(&mut self) {
        self.swallow_entry_rmb = false;
        self.rmb_down = false;
    }

    fn on_xbutton_down(&mut self, mode: UiMode, button: u16, ctx: WheelStepCtx) {
        if mode == UiMode::None {
            return;
        }
        self.mode = mode;
        match button {
            1 => {
                self.xb1_down = true;
                self.push_pulse(LEFT_SHOULDER, ctx);
            }
            2 => {
                self.xb2_down = true;
                self.push_pulse(RIGHT_SHOULDER, ctx);
            }
            _ => {}
        }
    }

    fn on_xbutton_up(&mut self, button: u16) {
        match button {
            1 => self.xb1_down = false,
            2 => self.xb2_down = false,
            _ => {}
        }
    }

    fn queue_wheel(&mut self, mode: UiMode, delta: i16, invert: bool) {
        if mode == UiMode::None || delta == 0 {
            return;
        }
        self.mode = mode;
        let signed = if invert {
            -i32::from(delta)
        } else {
            i32::from(delta)
        };
        self.wheel_rem += signed;
        let notches = self.wheel_rem / 120;
        if notches != 0 {
            self.wheel_rem %= 120;
            self.wheel_steps = (self.wheel_steps + notches).clamp(-16, 16);
        }
    }

    fn step(
        &mut self,
        mode: UiMode,
        ctx: WheelStepCtx,
        phys: PhysMouseButtons,
    ) -> (PadState, bool) {
        if mode == UiMode::None {
            let was_dragging = self.is_map_dragging();
            self.reset();
            return (PadState::default(), was_dragging);
        }
        let prev_dragging = self.is_map_dragging();
        if !phys.lmb {
            self.swallow_entry_lmb = false;
            self.lmb_down = false;
            self.lmb_dragged = false;
        }
        if !phys.rmb {
            self.swallow_entry_rmb = false;
            self.rmb_down = false;
        }
        if !phys.mmb {
            self.swallow_entry_mmb = false;
            self.mmb_down = false;
            self.mmb_dragged = false;
        }
        if !phys.xb1 {
            self.xb1_down = false;
        }
        if !phys.xb2 {
            self.xb2_down = false;
        }

        self.pulses.retain(|p| !ui_phase_ready(p.start_us, ctx));

        let mut buttons = self.pulses.iter().fold(0u32, |acc, p| acc | p.button);
        if mode == UiMode::Menu && self.lmb_down {
            buttons |= A;
        }
        if self.rmb_down {
            buttons |= B;
        }
        if self.xb1_down {
            buttons |= LEFT_SHOULDER;
        }
        if self.xb2_down {
            buttons |= RIGHT_SHOULDER;
        }

        let wheel_dir = match self.wheel_phase {
            UiWheelPhase::Idle => {
                if self.wheel_steps != 0 {
                    let positive = self.wheel_steps > 0;
                    self.wheel_steps += if positive { -1 } else { 1 };
                    self.wheel_phase = UiWheelPhase::Pulse {
                        positive,
                        start_us: ctx.now_us,
                        start_engine_ms: ctx.engine_time_ms,
                    };
                    Some(positive)
                } else {
                    None
                }
            }
            UiWheelPhase::Pulse {
                positive,
                start_us,
                ..
            } => {
                if ui_phase_ready(start_us, ctx) {
                    self.wheel_phase = UiWheelPhase::Gap {
                        positive,
                        start_us: ctx.now_us,
                        start_engine_ms: ctx.engine_time_ms,
                    };
                    None
                } else {
                    Some(positive)
                }
            }
            UiWheelPhase::Gap {
                start_us,
                ..
            } => {
                if ui_phase_ready(start_us, ctx) {
                    if self.wheel_steps != 0 {
                        let positive = self.wheel_steps > 0;
                        self.wheel_steps += if positive { -1 } else { 1 };
                        self.wheel_phase = UiWheelPhase::Pulse {
                            positive,
                            start_us: ctx.now_us,
                            start_engine_ms: ctx.engine_time_ms,
                        };
                        Some(positive)
                    } else {
                        self.wheel_phase = UiWheelPhase::Idle;
                        None
                    }
                } else {
                    None
                }
            }
        };

        let (mut left_trigger, mut right_trigger) = (0.0, 0.0);
        if let Some(positive) = wheel_dir {
            match mode {
                UiMode::Menu => {
                    buttons |= if positive { UP } else { DOWN };
                }
                UiMode::Map => {
                    if positive {
                        right_trigger = 1.0;
                    } else {
                        left_trigger = 1.0;
                    }
                }
                UiMode::None => {}
            }
        }

        let drag_ended = prev_dragging && !self.is_map_dragging();
        (
            PadState {
                buttons,
                left_trigger,
                right_trigger,
                ..Default::default()
            },
            drag_ended,
        )
    }
}

static UI_STATE: Mutex<UiState> = Mutex::new(UiState {
    mode: UiMode::None,
    swallow_entry_lmb: false,
    swallow_entry_rmb: false,
    swallow_entry_mmb: false,
    lmb_down: false,
    lmb_origin: (0, 0),
    lmb_last: (0, 0),
    lmb_origin_norm: [0.5, 0.5],
    lmb_last_norm: [0.5, 0.5],
    lmb_dragged: false,
    mmb_down: false,
    mmb_origin: (0, 0),
    mmb_last: (0, 0),
    mmb_origin_norm: [0.5, 0.5],
    mmb_last_norm: [0.5, 0.5],
    mmb_dragged: false,
    rmb_down: false,
    xb1_down: false,
    xb2_down: false,
    pulses: Vec::new(),
    wheel_rem: 0,
    wheel_steps: 0,
    wheel_phase: UiWheelPhase::Idle,
});

fn should_capture_mouse(enabled: bool, user_wants: bool, focused: bool, in_menu: bool) -> bool {
    enabled && user_wants && focused && !in_menu
}

fn swallow_on_capture(
    swallow_lmb_arg: bool,
    lmb_down: bool,
    rmb_down: bool,
    mmb_down: bool,
) -> (bool, bool, bool) {
    (swallow_lmb_arg || lmb_down, rmb_down, mmb_down)
}

fn map_drag_stick_fallback(dx: i32, dy: i32, sens: f32, invert: bool) -> (f32, f32) {
    if dx == 0 && dy == 0 {
        return (0.0, 0.0);
    }
    let sign = if invert { -1.0 } else { 1.0 };
    let scale = (sens * 0.025).clamp(0.01, 0.25);
    (
        (-(dx as f32) * sign * scale).clamp(-1.0, 1.0),
        ((dy as f32) * sign * scale).clamp(-1.0, 1.0),
    )
}

#[cfg(windows)]
fn native_mouse_for(mode: Controls, mnk: bool, native_requested: bool) -> bool {
    native_requested && !pads_only_for(mode, mnk)
}

#[cfg(windows)]
pub fn native_mouse_enabled() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| native_mouse_for(
        controls(), mnk_on(), std::env::var_os("VICTORY_NATIVE_MOUSE").is_none_or(|v| v != "0"),
    ));
    *ON
}

#[cfg(not(windows))]
pub fn native_mouse_enabled() -> bool {
    false
}

pub fn menu_mouse_enabled() -> bool {
    native_mouse_enabled() && *MENU_MOUSE_ON
}

pub fn mouse_captured() -> bool {
    CAPTURE_WINDOW.load(Ordering::Acquire) != 0
}

#[cfg(windows)]
pub fn mouse_captured_by(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    !hwnd.is_null() && CAPTURE_WINDOW.load(Ordering::Acquire) == hwnd as usize
}

pub fn mouse_sensitivity() -> f32 {
    f32::from_bits(MOUSE_SENS_BITS.load(Ordering::Relaxed))
}

pub fn wheel_sensitivity() -> f32 {
    f32::from_bits(WHEEL_SENS_BITS.load(Ordering::Relaxed))
}

pub fn map_drag_sensitivity() -> f32 {
    f32::from_bits(MAP_DRAG_SENS_BITS.load(Ordering::Relaxed))
}

pub fn mouse_invert_y() -> bool {
    *MOUSE_INVERT_Y
}

pub fn wheel_scroll_invert() -> bool {
    *WHEEL_SCROLL_INVERT
}

pub fn map_drag_invert() -> bool {
    *MAP_DRAG_INVERT
}

pub fn is_map_dragging() -> bool {
    lock(&UI_STATE).is_map_dragging()
}

pub fn is_ui_map_button_held() -> bool {
    lock(&UI_STATE).is_map_button_held()
}

pub fn ui_cursor_norm() -> [f32; 2] {
    [
        f32::from_bits(UI_CURSOR_NX_BITS.load(Ordering::Relaxed)),
        f32::from_bits(UI_CURSOR_NY_BITS.load(Ordering::Relaxed)),
    ]
}

pub fn map_mouse_cursor_active() -> bool {
    MAP_MOUSE_CURSOR_ACTIVE.load(Ordering::Relaxed)
}

pub fn set_map_mouse_cursor_active(active: bool) {
    MAP_MOUSE_CURSOR_ACTIVE.store(active, Ordering::Relaxed);
}

fn raw_ui_norm(x: i32, y: i32, client_size: Option<(i32, i32)>) -> [f32; 2] {
    if let Some((w, h)) = client_size
        && w > 0
        && h > 0
    {
        [x as f32 / w as f32, y as f32 / h as f32]
    } else {
        ui_cursor_norm()
    }
}

fn update_ui_cursor(
    x: i32,
    y: i32,
    client_size: Option<(i32, i32)>,
    mark_moved: bool,
) -> [f32; 2] {
    let cur = if let Some((w, h)) = client_size
        && w > 0
        && h > 0
    {
        let nx = (x as f32 / w as f32).clamp(0.0, 1.0);
        let ny = (y as f32 / h as f32).clamp(0.0, 1.0);
        UI_CURSOR_NX_BITS.store(nx.to_bits(), Ordering::Relaxed);
        UI_CURSOR_NY_BITS.store(ny.to_bits(), Ordering::Relaxed);
        [nx, ny]
    } else {
        ui_cursor_norm()
    };
    if mark_moved {
        let mut last = lock(&LAST_CLIENT_XY);
        if *last != Some((x, y)) {
            *last = Some((x, y));
            MENU_HOVER_SEQ.fetch_add(1, Ordering::Release);
            MAP_CURSOR_SEQ.fetch_add(1, Ordering::Release);
        }
    }
    cur
}

pub fn refresh_ui_cursor(x: i32, y: i32, client_size: Option<(i32, i32)>) {
    let _ = update_ui_cursor(x, y, client_size, true);
}

fn take_menu_hover_cursor_seq_if_moved() -> Option<[f32; 2]> {
    let seq = MENU_HOVER_SEQ.load(Ordering::Acquire);
    let consumed = MENU_HOVER_CONSUMED_SEQ.load(Ordering::Relaxed);
    if seq == consumed {
        return None;
    }
    MENU_HOVER_CONSUMED_SEQ.store(seq, Ordering::Release);
    Some(ui_cursor_norm())
}

pub fn take_menu_hover_cursor_if_moved() -> Option<[f32; 2]> {
    if !menu_mouse_enabled() {
        return None;
    }
    take_menu_hover_cursor_seq_if_moved()
}

pub fn take_map_cursor_if_moved() -> Option<[f32; 2]> {
    if !menu_mouse_enabled() {
        return None;
    }
    let seq = MAP_CURSOR_SEQ.load(Ordering::Acquire);
    let consumed = MAP_CURSOR_CONSUMED_SEQ.load(Ordering::Relaxed);
    if seq == consumed {
        return None;
    }
    MAP_CURSOR_CONSUMED_SEQ.store(seq, Ordering::Release);
    Some(ui_cursor_norm())
}

pub fn take_map_zoom_wheel_delta() -> i32 {
    MAP_ZOOM_WHEEL_DELTA.swap(0, Ordering::AcqRel)
}

pub fn take_map_drag_step() -> Option<MapDragStep> {
    MAP_DRAG_DX.store(0, Ordering::Relaxed);
    MAP_DRAG_DY.store(0, Ordering::Relaxed);
    lock(&MAP_DRAG_STEP).take()
}

pub fn take_map_drag_delta() -> (i32, i32) {
    *lock(&MAP_DRAG_STEP) = None;
    (
        MAP_DRAG_DX.swap(0, Ordering::AcqRel),
        MAP_DRAG_DY.swap(0, Ordering::AcqRel),
    )
}

fn clear_map_inputs() {
    MAP_DRAG_DX.store(0, Ordering::Relaxed);
    MAP_DRAG_DY.store(0, Ordering::Relaxed);
    MAP_ZOOM_WHEEL_DELTA.store(0, Ordering::Relaxed);
    *lock(&MAP_DRAG_STEP) = None;
}

pub fn adjust_mouse_sensitivity(factor: f32) -> f32 {
    let current = mouse_sensitivity();
    let next = (current * factor).clamp(MIN_MOUSE_SENS, MAX_MOUSE_SENS);
    MOUSE_SENS_BITS.store(next.to_bits(), Ordering::Relaxed);
    tracing::info!(sensitivity = format_args!("{next:.5}"), "native mouse sensitivity updated");
    next
}

fn overlay_mouse_mapping(
    seat: VehicleSeat,
    wheel_active: bool,
    lmb: bool,
    rmb: bool,
    mmb: bool,
) -> (u32, f32, f32) {
    let mmb_btn = if mmb { RIGHT_STICK } else { 0 };
    if seat == VehicleSeat::Driver {
        if wheel_active {
            (mmb_btn, 0.0, 0.0)
        } else {
            let mut buttons = mmb_btn;
            if rmb {
                buttons |= LEFT_SHOULDER;
            }
            if lmb {
                buttons |= RIGHT_SHOULDER;
            }
            (buttons, 0.0, 0.0)
        }
    } else {
        (
            mmb_btn,
            if rmb { 1.0 } else { 0.0 },
            if lmb { 1.0 } else { 0.0 },
        )
    }
}

fn ui_phase_ready(start_us: u64, ctx: WheelStepCtx) -> bool {
    let elapsed_us = ctx.now_us.saturating_sub(start_us);
    if elapsed_us >= UI_PHASE_FALLBACK_US {
        return true;
    }
    elapsed_us >= UI_PHASE_MIN_US && ctx.pad_delivered_ts >= start_us
}

fn phase_ready(
    start_us: u64,
    start_engine_ms: Option<u32>,
    ctx: WheelStepCtx,
    min_with_engine_us: u64,
    fallback_us: u64,
) -> bool {
    let elapsed_us = ctx.now_us.saturating_sub(start_us);
    if elapsed_us >= WHEEL_STALL_CAP_US {
        return true;
    }
    match (start_engine_ms, ctx.engine_time_ms) {
        (Some(start_ms), Some(cur_ms)) => {
            elapsed_us >= min_with_engine_us
                && cur_ms != start_ms
                && ctx.pad_delivered_ts >= start_us
        }
        _ => elapsed_us >= fallback_us,
    }
}

fn trigger_override(rt: bool, value: f32) -> (Option<f32>, Option<f32>) {
    if rt {
        (None, Some(value))
    } else {
        (Some(value), None)
    }
}

fn step_radial_wheel(
    ws: &mut WheelState,
    wheel_active: bool,
    dx: i32,
    dy: i32,
    sens: f32,
    ctx: WheelStepCtx,
) -> RadialWheelOut {
    if !wheel_active {
        *ws = WheelState::default();
        return RadialWheelOut::default();
    }
    let (rx, ry) = if !ws.cursor_initialized {
        ws.active = true;
        ws.cursor_initialized = true;
        ws.cx = 0.0;
        ws.cy = 0.0;
        (0.0, 0.0)
    } else {
        ws.cx += (dx as f32) * sens;
        ws.cy += -(dy as f32) * sens;
        let r = ws.cx.hypot(ws.cy);
        if r > 1.0 {
            ws.cx /= r;
            ws.cy /= r;
        }
        let r = ws.cx.hypot(ws.cy);
        if r < WHEEL_DEADZONE {
            (0.0, 0.0)
        } else {
            let out = r.clamp(WHEEL_MIN_DEFLECTION, 1.0);
            (ws.cx / r * out, ws.cy / r * out)
        }
    };

    let begin_notch = |rt: bool, already_zero: bool| -> (WheelPhase, (Option<f32>, Option<f32>)) {
        let trigger_down = if already_zero {
            false
        } else if rt {
            ctx.base_rt >= 0.5
        } else {
            ctx.base_lt >= 0.5
        };
        if trigger_down {
            (
                WheelPhase::PreRelease {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                },
                trigger_override(rt, 0.0),
            )
        } else {
            (
                WheelPhase::Pulse {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                },
                trigger_override(rt, 1.0),
            )
        }
    };

    let (lt_override, rt_override) = match ws.phase {
        WheelPhase::Idle => {
            if ws.scroll_steps != 0 {
                let rt = ws.scroll_steps < 0;
                if rt {
                    ws.scroll_steps += 1;
                } else {
                    ws.scroll_steps -= 1;
                }
                let (next_phase, ov) = begin_notch(rt, false);
                ws.phase = next_phase;
                ov
            } else {
                (None, None)
            }
        }
        WheelPhase::PreRelease {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(start_us, start_engine_ms, ctx, 0, WHEEL_MIN_PHASE_US) {
                ws.phase = WheelPhase::Pulse {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                };
                trigger_override(rt, 1.0)
            } else {
                trigger_override(rt, 0.0)
            }
        }
        WheelPhase::Pulse {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(
                start_us,
                start_engine_ms,
                ctx,
                WHEEL_MIN_PHASE_US,
                WHEEL_MIN_PHASE_US,
            ) {
                ws.phase = WheelPhase::Gap {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                };
                trigger_override(rt, 0.0)
            } else {
                trigger_override(rt, 1.0)
            }
        }
        WheelPhase::Gap {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(
                start_us,
                start_engine_ms,
                ctx,
                WHEEL_MIN_PHASE_US,
                WHEEL_MIN_PHASE_US,
            ) {
                if ws.scroll_steps != 0 {
                    let next_rt = ws.scroll_steps < 0;
                    if next_rt {
                        ws.scroll_steps += 1;
                    } else {
                        ws.scroll_steps -= 1;
                    }
                    let (next_phase, ov) = begin_notch(next_rt, next_rt == rt);
                    ws.phase = next_phase;
                    ov
                } else {
                    ws.phase = WheelPhase::Idle;
                    (None, None)
                }
            } else {
                trigger_override(rt, 0.0)
            }
        }
    };

    RadialWheelOut {
        right_x: rx,
        right_y: ry,
        lt_override,
        rt_override,
    }
}

fn queue_wheel_scroll(ws: &mut WheelState, delta: i16, invert: bool) {
    if !ws.active || delta == 0 {
        return;
    }
    let signed = if invert {
        -i32::from(delta)
    } else {
        i32::from(delta)
    };
    ws.wheel_rem += signed;
    let notches = ws.wheel_rem / 120;
    if notches != 0 {
        ws.wheel_rem %= 120;
        ws.scroll_steps = (ws.scroll_steps + notches).clamp(-6, 6);
    }
}

pub fn on_mouse_wheel(delta: i16) {
    #[cfg(windows)]
    let radial = crate::mousehook::is_radial_wheel_active();
    #[cfg(not(windows))]
    let radial = false;
    if !mouse_captured() || !radial {
        return;
    }
    let mut ws = lock(&WHEEL_STATE);
    if !ws.active {
        ws.active = true;
    }
    queue_wheel_scroll(&mut ws, delta, wheel_scroll_invert());
}

/// Drains `(dx, dy)` mouse counts once per frame tick while still sharing the
/// exact same frame delta if a second blending camera reads a different
/// `LookInputBlock` within 1.5 ms.
pub fn take_mouse_delta_for_block(block_addr: usize) -> (i32, i32) {
    take_mouse_delta_at(block_addr, now())
}

fn take_mouse_delta_at(block_addr: usize, now_us: u64) -> (i32, i32) {
    if !mouse_captured() {
        RAW_DX.store(0, Ordering::Relaxed);
        RAW_DY.store(0, Ordering::Relaxed);
        return (0, 0);
    }
    #[cfg(windows)]
    if crate::mousehook::is_radial_wheel_active() {
        return (0, 0);
    }
    {
        let mut ws = lock(&WHEEL_STATE);
        if ws.active {
            *ws = WheelState::default();
            RAW_DX.store(0, Ordering::Relaxed);
            RAW_DY.store(0, Ordering::Relaxed);
            *lock(&BLEND_LATCH) = (0, 0, 0, 0);
            return (0, 0);
        }
    }
    let mut latch = lock(&BLEND_LATCH);
    let (last_block, last_us, last_dx, last_dy) = *latch;
    if block_addr != 0
        && last_block != 0
        && block_addr != last_block
        && now_us.saturating_sub(last_us) < 1_500
    {
        return (last_dx, last_dy);
    }
    let dx = RAW_DX.swap(0, Ordering::AcqRel);
    let dy = RAW_DY.swap(0, Ordering::AcqRel);
    *latch = (block_addr, now_us, dx, dy);
    (dx, dy)
}

#[cfg(windows)]
fn register_raw_mouse(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RegisterRawInputDevices};
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: 0,
        hwndTarget: hwnd,
    };
    // SAFETY: valid single RAWINPUTDEVICE entry pointing to `hwnd`.
    let ok = unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) };
    if ok == 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "RegisterRawInputDevices(mouse) failed"
        );
    }
    ok != 0
}

#[cfg(windows)]
fn notify_window_cursor(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HTCLIENT, PostMessageW, WM_MOUSEMOVE, WM_SETCURSOR,
    };
    if hwnd.is_null() {
        return;
    }
    // SAFETY: triggers the title window thread to re-run `WM_SETCURSOR` immediately.
    unsafe {
        let _ = PostMessageW(
            hwnd,
            WM_SETCURSOR,
            hwnd as usize,
            (HTCLIENT as isize) | ((WM_MOUSEMOVE as isize) << 16),
        );
    }
}

#[cfg(windows)]
pub fn refresh_cursor_clip(hwnd: windows_sys::Win32::Foundation::HWND) {
    let _transition = lock(&CAPTURE_TRANSITION);
    if mouse_captured_by(hwnd) && super::lifecycle::foreground_title_window(hwnd) {
        clip_to_client(hwnd);
    }
}

#[cfg(windows)]
fn clip_to_client(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::{ClipCursor, GetClientRect};
    let mut rect = RECT::default();
    // SAFETY: `hwnd` is a live title window handle.
    if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
        return false;
    }
    let mut tl = POINT {
        x: rect.left,
        y: rect.top,
    };
    let mut br = POINT {
        x: rect.right,
        y: rect.bottom,
    };
    // SAFETY: valid window and POINT outputs.
    unsafe {
        if ClientToScreen(hwnd, &mut tl) == 0 || ClientToScreen(hwnd, &mut br) == 0 {
            return false;
        }
    }
    if br.x <= tl.x || br.y <= tl.y {
        return false;
    }
    if br.x - tl.x > 4 && br.y - tl.y > 4 {
        tl.x += 1;
        tl.y += 1;
        br.x -= 1;
        br.y -= 1;
    }
    let clip = RECT {
        left: tl.x,
        top: tl.y,
        right: br.x,
        bottom: br.y,
    };
    // SAFETY: valid screen rectangle.
    unsafe { ClipCursor(&clip) != 0 }
}

#[cfg(windows)]
fn current_ui_mode() -> UiMode {
    let f1_open = victory_gpu::SETTINGS_MENU_OPEN.load(Ordering::Relaxed);
    resolve_ui_mode(
        f1_open,
        menu_mouse_enabled(),
        crate::mousehook::is_map_active(),
        crate::mousehook::is_menu_or_paused(),
    )
}

#[cfg(windows)]
fn ui_step_ctx() -> WheelStepCtx {
    WheelStepCtx {
        now_us: now(),
        engine_time_ms: crate::mousehook::engine_time_ms(),
        pad_delivered_ts: PAD_DELIVERED_TS.load(Ordering::Relaxed),
        base_lt: 0.0,
        base_rt: 0.0,
    }
}

#[cfg(windows)]
pub fn on_ui_mouse_wheel(delta: i16) {
    let mode = current_ui_mode();
    if mode == UiMode::None || delta == 0 {
        return;
    }
    if mode == UiMode::Map && crate::mousehook::map_zoom_hook_active() {
        MAP_MOUSE_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
        let signed = if wheel_scroll_invert() {
            -i32::from(delta)
        } else {
            i32::from(delta)
        };
        MAP_ZOOM_WHEEL_DELTA.fetch_add(signed, Ordering::Relaxed);
        return;
    }
    lock(&UI_STATE).queue_wheel(mode, delta, wheel_scroll_invert());
}

#[cfg(windows)]
pub fn on_ui_mouse_move(
    hwnd: windows_sys::Win32::Foundation::HWND,
    x: i32,
    y: i32,
    client_size: Option<(i32, i32)>,
) {
    let mode = current_ui_mode();
    if mode == UiMode::None {
        return;
    }
    let raw_norm = raw_ui_norm(x, y, client_size);
    let _ = update_ui_cursor(x, y, client_size, true);
    if mode != UiMode::Map {
        return;
    }
    MAP_MOUSE_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
    let (dx, dy, drag_started, step_prev_norm) =
        lock(&UI_STATE).on_mouse_move_with_norm(mode, x, y, raw_norm);
    if dx != 0 {
        MAP_DRAG_DX.fetch_add(dx, Ordering::Relaxed);
    }
    if dy != 0 {
        MAP_DRAG_DY.fetch_add(dy, Ordering::Relaxed);
    }
    if dx != 0 || dy != 0 {
        let mut step = lock(&MAP_DRAG_STEP);
        match *step {
            Some(ref mut s) => {
                s.cur_norm = raw_norm;
                s.dx_px = s.dx_px.saturating_add(dx);
                s.dy_px = s.dy_px.saturating_add(dy);
            }
            None => {
                *step = Some(MapDragStep {
                    prev_norm: step_prev_norm,
                    cur_norm: raw_norm,
                    dx_px: dx,
                    dy_px: dy,
                });
            }
        }
    }
    if drag_started {
        notify_window_cursor(hwnd);
    }
}

#[cfg(windows)]
pub fn on_ui_rbutton_down(
    _hwnd: windows_sys::Win32::Foundation::HWND,
    x: i32,
    y: i32,
    client_size: Option<(i32, i32)>,
) {
    let mode = current_ui_mode();
    if mode == UiMode::None {
        return;
    }
    if mode == UiMode::Map {
        MAP_MOUSE_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
    }
    let _ = update_ui_cursor(x, y, client_size, true);
    let ctx = ui_step_ctx();
    lock(&UI_STATE).on_rmb_down(mode, ctx);
}

#[cfg(windows)]
pub fn on_ui_mbutton_down(
    _hwnd: windows_sys::Win32::Foundation::HWND,
    x: i32,
    y: i32,
    client_size: Option<(i32, i32)>,
) {
    let mode = current_ui_mode();
    if mode != UiMode::Map {
        return;
    }
    MAP_MOUSE_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
    let raw_norm = raw_ui_norm(x, y, client_size);
    let _ = update_ui_cursor(x, y, client_size, true);
    lock(&UI_STATE).on_mmb_down_norm(mode, x, y, raw_norm);
}

#[cfg(windows)]
pub fn on_ui_xbutton_down(button: u16) {
    let mode = current_ui_mode();
    if mode == UiMode::None {
        return;
    }
    let ctx = ui_step_ctx();
    lock(&UI_STATE).on_xbutton_down(mode, button, ctx);
}

#[cfg(windows)]
pub fn on_ui_xbutton_up(button: u16) {
    lock(&UI_STATE).on_xbutton_up(button);
}

#[cfg(windows)]
pub fn apply_effective_capture(
    hwnd: windows_sys::Win32::Foundation::HWND,
    capture: bool,
    swallow_lmb: bool,
) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
    use windows_sys::Win32::UI::WindowsAndMessaging::ClipCursor;
    // Both the window thread and the pad poll handle focus transitions. The clip and its
    // owner must change together, especially when Alt+Tab releases the mouse mid-poll.
    let _transition = lock(&CAPTURE_TRANSITION);
    let capture = capture && native_mouse_enabled()
        && super::lifecycle::foreground_title_window(hwnd);
    let previous = CAPTURE_WINDOW.load(Ordering::Acquire);
    let next = if capture { hwnd as usize } else { 0 };
    if previous == next {
        return;
    }
    // Win32 keeps one raw mouse target per process. Register the actual foreground title
    // on acquisition so creating a helper window cannot redirect gameplay movement.
    let acquired = capture && register_raw_mouse(hwnd) && clip_to_client(hwnd);
    if !acquired && previous == 0 { return; }
    CAPTURE_WINDOW.store(if acquired { next } else { 0 }, Ordering::Release);
    RAW_DX.store(0, Ordering::Relaxed);
    RAW_DY.store(0, Ordering::Relaxed);
    *lock(&BLEND_LATCH) = (0, 0, 0, 0);
    clear_map_inputs();
    if acquired {
        // A button already held when leaving the map or menu must be released first.
        let lmb_down = mnk::key_held(VK_LBUTTON as u8);
        let rmb_down = mnk::key_held(VK_RBUTTON as u8);
        let mmb_down = mnk::key_held(VK_MBUTTON as u8);
        let (sw_lmb, sw_rmb, sw_mmb) =
            swallow_on_capture(swallow_lmb, lmb_down, rmb_down, mmb_down);
        SWALLOW_LMB.store(sw_lmb, Ordering::Relaxed);
        SWALLOW_RMB.store(sw_rmb, Ordering::Relaxed);
        SWALLOW_MMB.store(sw_mmb, Ordering::Relaxed);
        lock(&UI_STATE).reset();
        notify_window_cursor(hwnd);
        tracing::info!("native mouse capture ACTIVE");
    } else {
        SWALLOW_LMB.store(false, Ordering::Relaxed);
        SWALLOW_RMB.store(false, Ordering::Relaxed);
        SWALLOW_MMB.store(false, Ordering::Relaxed);
        *lock(&WHEEL_STATE) = WheelState::default();
        lock(&UI_STATE).reset();
        // SAFETY: releases desktop cursor clip immediately.
        unsafe { ClipCursor(std::ptr::null()) };
        notify_window_cursor(previous as windows_sys::Win32::Foundation::HWND);
        tracing::info!("native mouse capture RELEASED");
    }
}

#[cfg(windows)]
pub fn on_client_lbutton_down(
    hwnd: windows_sys::Win32::Foundation::HWND,
    x: i32,
    y: i32,
    client_size: Option<(i32, i32)>,
) -> bool {
    if !native_mouse_enabled() || !super::lifecycle::foreground_title_window(hwnd) {
        return false;
    }
    USER_WANT_CAPTURE.store(true, Ordering::SeqCst);
    if crate::mousehook::is_menu_or_paused() {
        apply_effective_capture(hwnd, false, false);
        let raw_norm = raw_ui_norm(x, y, client_size);
        let _ = update_ui_cursor(x, y, client_size, true);
        let mode = current_ui_mode();
        if mode == UiMode::Map {
            MAP_MOUSE_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
        }
        if mode != UiMode::None {
            let ctx = ui_step_ctx();
            lock(&UI_STATE).on_lmb_down_norm(mode, x, y, raw_norm, ctx);
        }
        return false;
    }
    if !mouse_captured() {
        apply_effective_capture(hwnd, true, true);
        return mouse_captured_by(hwnd);
    }
    false
}

#[cfg(windows)]
pub fn toggle_user_mouse_capture(hwnd: windows_sys::Win32::Foundation::HWND) {
    if !native_mouse_enabled() {
        return;
    }
    let next = !USER_WANT_CAPTURE.load(Ordering::SeqCst);
    USER_WANT_CAPTURE.store(next, Ordering::SeqCst);
    let in_menu = crate::mousehook::is_menu_or_paused();
    apply_effective_capture(hwnd, should_capture_mouse(true, next, true, in_menu), false);
    tracing::info!(user_enabled = next, in_menu, "native mouse F9 toggle");
}

#[cfg(windows)]
pub fn on_window_unfocused(hwnd: windows_sys::Win32::Foundation::HWND) {
    if !hwnd.is_null() && mouse_captured() && !mouse_captured_by(hwnd) {
        return;
    }
    host::suspend_mod_input();
    if playstation::triggers_enabled() {
        playstation::route_triggers(&[], false);
    }
    MAP_MOUSE_CURSOR_ACTIVE.store(false, Ordering::Relaxed);
    clear_map_inputs();
    lock(&UI_STATE).reset();
    apply_effective_capture(std::ptr::null_mut(), false, false);
}

#[cfg(windows)]
pub fn on_lbutton_up(hwnd: windows_sys::Win32::Foundation::HWND) {
    SWALLOW_LMB.store(false, Ordering::Relaxed);
    let mode = current_ui_mode();
    let ctx = ui_step_ctx();
    let drag_ended = lock(&UI_STATE).on_lmb_up(mode, ctx);
    if drag_ended && !hwnd.is_null() {
        notify_window_cursor(hwnd);
    }
}

#[cfg(windows)]
pub fn on_rbutton_up() {
    SWALLOW_RMB.store(false, Ordering::Relaxed);
    lock(&UI_STATE).on_rmb_up();
}

#[cfg(windows)]
pub fn on_mbutton_up(hwnd: windows_sys::Win32::Foundation::HWND) {
    SWALLOW_MMB.store(false, Ordering::Relaxed);
    let mode = current_ui_mode();
    let ctx = ui_step_ctx();
    let drag_ended = lock(&UI_STATE).on_mmb_up(mode, ctx);
    if drag_ended && !hwnd.is_null() {
        notify_window_cursor(hwnd);
    }
}

#[cfg(windows)]
pub fn on_raw_input(hwnd: windows_sys::Win32::Foundation::HWND, lparam: isize) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTHEADER, RID_INPUT,
        RIM_TYPEMOUSE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, SetCursorPos};
    if !mouse_captured_by(hwnd) {
        return;
    }
    let mut buf = [0u64; 8];
    let mut size = size_of_val(&buf) as u32;
    let handle = lparam as HRAWINPUT;
    // SAFETY: stack buffer large enough for standard `RAWINPUT` (48 bytes on x64).
    let read = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            buf.as_mut_ptr().cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX || (read as usize) < size_of::<RAWINPUTHEADER>() {
        return;
    }
    // SAFETY: `buf` is 8-byte aligned and contains at least `RAWINPUTHEADER`.
    let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
    if raw.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // SAFETY: `dwType == RIM_TYPEMOUSE`.
    let mouse = unsafe { &raw.data.mouse };
    if (mouse.usFlags & MOUSE_MOVE_ABSOLUTE) == 0 {
        RAW_DX.fetch_add(mouse.lLastX, Ordering::Relaxed);
        RAW_DY.fetch_add(mouse.lLastY, Ordering::Relaxed);
    } else if !hwnd.is_null() {
        let mut rect = RECT::default();
        let mut cur = POINT::default();
        // SAFETY: queries window center and cursor screen position for absolute-pointer fallback.
        unsafe {
            if GetClientRect(hwnd, &mut rect) != 0 && GetCursorPos(&mut cur) != 0 {
                let mut center = POINT {
                    x: (rect.right - rect.left) / 2,
                    y: (rect.bottom - rect.top) / 2,
                };
                if ClientToScreen(hwnd, &mut center) != 0 {
                    RAW_DX.fetch_add(cur.x - center.x, Ordering::Relaxed);
                    RAW_DY.fetch_add(cur.y - center.y, Ordering::Relaxed);
                    SetCursorPos(center.x, center.y);
                }
            }
        }
    }
}

#[cfg(any(windows, test))]
mod xinput_route;

/// Host input: XInput pads, the keyboard while our process has focus.
#[cfg(windows)]
mod host {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Power::{
        ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK,
        XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT,
        XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB,
        XINPUT_GAMEPAD_LEFT_THUMB_DEADZONE, XINPUT_GAMEPAD_RIGHT_SHOULDER,
        XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_RIGHT_THUMB_DEADZONE, XINPUT_GAMEPAD_START,
        XINPUT_GAMEPAD_TRIGGER_THRESHOLD, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE,
        XINPUT_VIBRATION, XInputGetState, XInputSetState,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::xinput_route::XInputRoute;
    use super::*;
    use victory_mods::input::VictoryInputV1;

    /// Asking XInput about an empty slot is slow; look again this often.
    const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);

    type GetState = unsafe extern "system" fn(u32, *mut XINPUT_STATE) -> u32;
    type SetState = unsafe extern "system" fn(u32, *const XINPUT_VIBRATION) -> u32;

    fn gameinput_shim() -> Option<(GetState, SetState)> {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        static API: std::sync::OnceLock<Option<(GetState, SetState)>> = std::sync::OnceLock::new();
        *API.get_or_init(|| {
            if !std::env::var_os("VICTORY_GAMEPAD_SHIM").is_some_and(|v| v == "1") {
                return None;
            }
            // Load only the installed GameInput DLL. Keep it loaded for the
            // lifetime of the cached, ABI-compatible XInput function pointers.
            unsafe {
                let module = LoadLibraryW(windows_sys::w!(r"C:\Program Files\Microsoft GameInput\x64\XInput1_3.dll"));
                if module.is_null() {
                    return None;
                }
                match (GetProcAddress(module, c"XInputGetState".as_ptr().cast()),
                       GetProcAddress(module, c"XInputSetState".as_ptr().cast())) {
                    (Some(get), Some(set)) => Some((
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, GetState>(get),
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, SetState>(set),
                    )),
                    _ => {
                        FreeLibrary(module);
                        None
                    }
                }
            }
        })
    }

    const BUTTONS: [(u16, u32); 14] = [
        (XINPUT_GAMEPAD_START, MENU),
        (XINPUT_GAMEPAD_BACK, VIEW),
        (XINPUT_GAMEPAD_A, A),
        (XINPUT_GAMEPAD_B, B),
        (XINPUT_GAMEPAD_X, X),
        (XINPUT_GAMEPAD_Y, Y),
        (XINPUT_GAMEPAD_DPAD_UP, UP),
        (XINPUT_GAMEPAD_DPAD_DOWN, DOWN),
        (XINPUT_GAMEPAD_DPAD_LEFT, LEFT),
        (XINPUT_GAMEPAD_DPAD_RIGHT, RIGHT),
        (XINPUT_GAMEPAD_LEFT_SHOULDER, LEFT_SHOULDER),
        (XINPUT_GAMEPAD_RIGHT_SHOULDER, RIGHT_SHOULDER),
        (XINPUT_GAMEPAD_LEFT_THUMB, LEFT_STICK),
        (XINPUT_GAMEPAD_RIGHT_THUMB, RIGHT_STICK),
    ];

    fn game_buttons(bits: u16) -> u32 {
        BUTTONS.iter().filter(|(host, _)| bits & host != 0)
            .fold(0, |all, (_, bit)| all | bit)
    }

    pub(super) fn captured_game_buttons() -> u32 {
        match victory_mods::input::captured_pad_buttons() {
            0 => 0,
            bits => game_buttons(bits),
        }
    }

    fn add_mod_pad(reading: &mut VictoryInputV1, pad: &PadState) {
        for &(host, bit) in &BUTTONS {
            if pad.buttons & bit != 0 {
                reading.pad_buttons |= u32::from(host);
            }
        }
        let trigger = f32::from(XINPUT_GAMEPAD_TRIGGER_THRESHOLD) / 255.0;
        if pad.left_trigger > trigger { reading.pad_buttons |= 1 << 16; }
        if pad.right_trigger > trigger { reading.pad_buttons |= 1 << 17; }
        let outside = |x: f32, y: f32, zone: u16| {
            x.abs().max(y.abs()) > f32::from(zone) / f32::from(i16::MAX)
        };
        if outside(pad.left_x, pad.left_y, XINPUT_GAMEPAD_LEFT_THUMB_DEADZONE)
            || outside(pad.right_x, pad.right_y, XINPUT_GAMEPAD_RIGHT_THUMB_DEADZONE) {
            reading.pad_sticks = 1;
        }
    }

    // Sample on the existing input thread. A companion tick only copies forty bytes.
    #[derive(Default)]
    struct ModInput {
        visible: VictoryInputV1,
        held_at_focus: VictoryInputV1,
        suspended: bool,
    }

    impl ModInput {
        fn suspend(&mut self) {
            self.visible = VictoryInputV1::default();
            self.suspended = true;
        }

        fn sample(&mut self, raw: VictoryInputV1) {
            // A key held through Alt+Tab or closing F1 is not a new mod shortcut.
            if self.suspended {
                self.held_at_focus = raw;
                self.suspended = false;
            }
            self.visible = raw;
            for (visible, held) in self.visible.keys.iter_mut().zip(&mut self.held_at_focus.keys) {
                *held &= *visible;
                *visible &= !*held;
            }
            self.held_at_focus.pad_buttons &= raw.pad_buttons;
            self.held_at_focus.pad_sticks &= raw.pad_sticks;
            self.visible.pad_buttons &= !self.held_at_focus.pad_buttons;
            self.visible.pad_sticks &= !self.held_at_focus.pad_sticks;
        }
    }

    static MOD_INPUT: LazyLock<Mutex<ModInput>> = LazyLock::new(Mutex::default);

    fn mod_input_focused() -> bool {
        let (open, pending) = victory_gpu::settings_pad_capture();
        // SAFETY: this just queries the current foreground window.
        let foreground = unsafe { GetForegroundWindow() };
        !open && !pending && super::super::lifecycle::foreground_title_window(foreground)
    }

    pub(super) fn read_mod_input() -> VictoryInputV1 {
        let focused = mod_input_focused();
        let mut input = lock(&MOD_INPUT);
        if !focused {
            input.suspend();
        }
        input.visible
    }

    pub(super) fn suspend_mod_input() {
        if victory_mods::active() {
            lock(&MOD_INPUT).suspend();
        }
    }

    /// Raw values, no dead zone: titles apply their own.
    pub(super) fn convert(pad: &XINPUT_GAMEPAD) -> PadState {
        let stick = |v: i16| (f32::from(v) / 32767.0).max(-1.0);
        PadState {
            buttons: game_buttons(pad.wButtons),
            left_trigger: f32::from(pad.bLeftTrigger) / 255.0,
            right_trigger: f32::from(pad.bRightTrigger) / 255.0,
            left_x: stick(pad.sThumbLX),
            left_y: stick(pad.sThumbLY),
            right_x: stick(pad.sThumbRX),
            right_y: stick(pad.sThumbRY),
        }
    }

    /// Button presses and analog input outside the XInput dead zones, in
    /// `PadState` units. This never changes the input the title receives.
    fn pad_active(pad: PadState) -> bool {
        let outside = |x: f32, y: f32, dead_zone: u16| {
            let radius = f32::from(dead_zone) / f32::from(i16::MAX);
            x * x + y * y > radius * radius
        };
        let trigger = f32::from(XINPUT_GAMEPAD_TRIGGER_THRESHOLD) / f32::from(u8::MAX);
        pad.buttons != 0
            || pad.left_trigger > trigger
            || pad.right_trigger > trigger
            || outside(pad.left_x, pad.left_y, XINPUT_GAMEPAD_LEFT_THUMB_DEADZONE)
            || outside(
                pad.right_x,
                pad.right_y,
                XINPUT_GAMEPAD_RIGHT_THUMB_DEADZONE,
            )
    }

    #[derive(Default)]
    struct PadActivity {
        last_reset: Option<Instant>,
    }

    impl PadActivity {
        /// Checks all physical pads once per poll, then returns slot zero
        /// with the scripted keys it would get anyway.
        fn first_pad(
            &mut self,
            pads: &[Option<PadState>; PADS],
            clock: impl FnOnce() -> Instant,
            is_foreground: impl FnOnce() -> bool,
            reset_idle: impl FnOnce(),
            scripted_keys: impl FnOnce() -> Vec<u8>,
        ) -> Option<PadState> {
            if pads.iter().flatten().copied().any(pad_active) {
                let now = clock();
                if self
                    .last_reset
                    .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
                    && is_foreground()
                {
                    reset_idle();
                    self.last_reset = Some(now);
                }
            }
            let mut pad = pads[0]?;
            // Scripted keys also press the first pad's buttons: with a real
            // pad connected, the title's start screen sees no stand-in pad.
            for vk in scripted_keys() {
                if let Some(&(_, button)) = FALLBACK_BUTTONS.iter().find(|(key, _)| *key == vk) {
                    pad.buttons |= button;
                }
            }
            Some(pad)
        }
    }

    fn reset_idle_timers() {
        // SAFETY: supported flags combined without ES_CONTINUOUS, so this
        // only restarts the current display and system idle timers.
        unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
    }

    #[derive(Default)]
    pub(super) struct Host {
        empty_until: [Option<Instant>; PADS],
        shim_slots: [bool; PADS],
        mouse: MouseState,
        menu_pad: menu_pad::MenuPad,
        /// The input snapshot for this poll and the HID connection owning each slot.
        pads: [Option<PadState>; PADS],
        /// Physical buttons and sticks for Lua, before settings, replay, or keyboard bindings.
        mod_pads: VictoryInputV1,
        hid_slots: [Option<u64>; PADS],
        pad_activity: PadActivity,
    }

    impl Host {
        fn xinput(&mut self, slot: usize) -> Option<PadState> {
            if self.empty_until[slot].is_some_and(|until| Instant::now() < until) {
                return None;
            }
            let mut state = XINPUT_STATE::default();
            // SAFETY: room for the state.
            let through_shim = gameinput_shim()
                .is_some_and(|(get, _)| unsafe { get(slot as u32, &mut state) } == 0);
            self.shim_slots[slot] = through_shim;
            // `VICTORY_GAMEPAD_LOG=1`: say which path answered each slot, once per slot, so a pad
            // that does not work can be told apart from a pad that is not there. GameInput's own
            // XInput says 1167 for every slot when the system one does not see the pad at all.
            if std::env::var_os("VICTORY_GAMEPAD_LOG").is_some_and(|v| v == "1") {
                use std::sync::atomic::{AtomicU8, Ordering};
                static SAID: AtomicU8 = AtomicU8::new(0);
                if SAID.load(Ordering::Relaxed) & (1 << slot) == 0 {
                    let system = unsafe { XInputGetState(slot as u32, &mut state) };
                    SAID.fetch_or(1 << slot, Ordering::Relaxed);
                    if through_shim || system == 0 {
                        tracing::info!(
                            slot,
                            through = if through_shim { "Microsoft GameInput's XInput" } else { "the system XInput" },
                            buttons = format_args!("{:#x}", state.Gamepad.wButtons),
                            left_x = state.Gamepad.sThumbLX,
                            right_x = state.Gamepad.sThumbRX,
                            "VICTORY_GAMEPAD_LOG: a pad answered this slot"
                        );
                    } else {
                        tracing::info!(
                            slot,
                            system = system,
                            gameinput = "no pad in this slot either",
                            "VICTORY_GAMEPAD_LOG: no pad answered this slot"
                        );
                    }
                }
            }
            if !self.shim_slots[slot] && unsafe { XInputGetState(slot as u32, &mut state) } != 0 {
                self.empty_until[slot] = Some(Instant::now() + EMPTY_SLOT_RECHECK);
                return None;
            }
            self.empty_until[slot] = None;
            Some(convert(&state.Gamepad))
        }
    }

    impl Source for Host {
        fn mouse(&mut self) -> Option<MouseState> {
            let menu_open = victory_gpu::SETTINGS_MENU_OPEN.load(std::sync::atomic::Ordering::Relaxed);
            let delta = crate::modules::lifecycle::captured_mouse_delta(menu_open)?;
            let buttons = if menu_open {
                0
            } else {
                [0x01, 0x02, 0x04, 0x05, 0x06].into_iter().enumerate()
                    .fold(0, |bits, (i, vk)| bits | u32::from(super::mnk::key_held(vk)) << i)
            };
            Some(super::apply_mouse_sample(&mut self.mouse, delta, buttons, menu_open))
        }
        fn overlay(&mut self, pads: &[Option<PadState>; PADS], keys: &[KeyState]) -> PadOverlay {
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_XBUTTON1, VK_XBUTTON2};

            let f1_open = victory_gpu::SETTINGS_MENU_OPEN.load(std::sync::atomic::Ordering::Relaxed);
            let prev_f1_open = super::WAS_MENU_OPEN.swap(f1_open, Ordering::Relaxed);
            if f1_open || prev_f1_open {
                crate::mousehook::sync_vehicle_auto_center_from_env();
            }
            let focused = focused_window();
            let map_active = crate::mousehook::is_map_active();
            let in_menu = crate::mousehook::is_menu_or_paused();
            let want = super::should_capture_mouse(
                super::native_mouse_enabled(),
                super::USER_WANT_CAPTURE.load(Ordering::Relaxed),
                focused.is_some(),
                in_menu,
            );
            super::apply_effective_capture(focused.unwrap_or(std::ptr::null_mut()), want, false);
            let seat = crate::mousehook::vehicle_seat();
            let wheel_active = crate::mousehook::is_radial_wheel_active();
            let vehicle_wheel = seat != VehicleSeat::None && wheel_active;
            let mode = super::resolve_input_mode(
                f1_open,
                map_active,
                in_menu,
                wheel_active,
                super::mouse_captured(),
            );

            let (phys_lmb, phys_rmb, phys_mmb, phys_xb1, phys_xb2) = (
                super::mnk::key_held(VK_LBUTTON as u8),
                super::mnk::key_held(VK_RBUTTON as u8),
                super::mnk::key_held(VK_MBUTTON as u8),
                super::mnk::key_held(VK_XBUTTON1 as u8),
                super::mnk::key_held(VK_XBUTTON2 as u8),
            );

            let ui_mode = if focused.is_some() {
                super::resolve_ui_mode(f1_open, super::menu_mouse_enabled(), map_active, in_menu)
            } else {
                super::UiMode::None
            };
            let ui_ctx = super::ui_step_ctx();
            let (ui_pad, drag_ended) = {
                let mut ui = super::lock(&super::UI_STATE);
                let transition_drag_ended =
                    ui.sync_mode(ui_mode, phys_lmb, phys_rmb, phys_mmb);
                if ui_mode != super::UiMode::Map {
                    super::set_map_mouse_cursor_active(false);
                }
                if transition_drag_ended || ui_mode != super::UiMode::Map {
                    super::clear_map_inputs();
                }
                let (pad, step_drag_ended) = ui.step(
                    ui_mode,
                    ui_ctx,
                    super::PhysMouseButtons {
                        lmb: phys_lmb,
                        rmb: phys_rmb,
                        mmb: phys_mmb,
                        xb1: phys_xb1,
                        xb2: phys_xb2,
                    },
                );
                (pad, transition_drag_ended || step_drag_ended)
            };
            if drag_ended && let Some(hwnd) = focused {
                super::notify_window_cursor(hwnd);
            }

            match mode {
                super::InputMode::F1Menu | super::InputMode::Idle => {
                    super::clear_map_inputs();
                    PadOverlay {
                        seat,
                        vehicle_wheel,
                        ..Default::default()
                    }
                }
                super::InputMode::Map => {
                    let mut pad = ui_pad;
                    if !crate::mousehook::map_drag_hook_active() {
                        let (dx, dy) = super::take_map_drag_delta();
                        let (lx, ly) = super::map_drag_stick_fallback(
                            dx,
                            dy,
                            super::map_drag_sensitivity(),
                            super::map_drag_invert(),
                        );
                        pad.left_x = lx;
                        pad.left_y = ly;
                    }
                    PadOverlay {
                        pad,
                        seat,
                        ..Default::default()
                    }
                }
                super::InputMode::Menu => {
                    super::clear_map_inputs();
                    PadOverlay {
                        pad: ui_pad,
                        seat,
                        ..Default::default()
                    }
                }
                super::InputMode::RadialWheel | super::InputMode::Gameplay => {
                    super::clear_map_inputs();
                    if !phys_lmb {
                        super::SWALLOW_LMB.store(false, Ordering::Relaxed);
                    }
                    if !phys_rmb {
                        super::SWALLOW_RMB.store(false, Ordering::Relaxed);
                    }
                    if !phys_mmb {
                        super::SWALLOW_MMB.store(false, Ordering::Relaxed);
                    }
                    let lmb = phys_lmb && !super::SWALLOW_LMB.load(Ordering::Relaxed);
                    let rmb = phys_rmb && !super::SWALLOW_RMB.load(Ordering::Relaxed);
                    let mmb = phys_mmb && !super::SWALLOW_MMB.load(Ordering::Relaxed);
                    let (buttons, left_trigger, right_trigger) =
                        super::overlay_mouse_mapping(seat, wheel_active, lmb, rmb, mmb);

                    let wheel = {
                        let mut ws = super::lock(&super::WHEEL_STATE);
                        if wheel_active || ws.active {
                            let mut dx = super::RAW_DX.swap(0, Ordering::AcqRel);
                            let mut dy = super::RAW_DY.swap(0, Ordering::AcqRel);
                            *super::lock(&super::BLEND_LATCH) = (0, 0, 0, 0);
                            if vehicle_wheel && keys.iter().any(|key| {
                                let vk = super::pad_key(key);
                                super::vehicle_wheel_key(vk)
                                    || vk == super::fallback_key(super::PadControl::RightStickUp)
                                    || vk == super::fallback_key(super::PadControl::RightStickDown)
                            }) {
                                // A parked mouse cursor would otherwise add a second stick direction.
                                ws.cx = 0.0;
                                ws.cy = 0.0;
                                dx = 0;
                                dy = 0;
                            }
                            let (base_lt, base_rt) = super::effective_base_triggers(
                                super::one_pad(),
                                pads,
                                keys,
                                seat,
                                left_trigger,
                                right_trigger,
                            );
                            let ctx = super::WheelStepCtx {
                                now_us: super::now(),
                                engine_time_ms: crate::mousehook::engine_time_ms(),
                                pad_delivered_ts: super::PAD_DELIVERED_TS.load(Ordering::Relaxed),
                                base_lt,
                                base_rt,
                            };
                            super::step_radial_wheel(
                                &mut ws,
                                wheel_active,
                                dx,
                                dy,
                                super::wheel_sensitivity(),
                                ctx,
                            )
                        } else {
                            super::RadialWheelOut::default()
                        }
                    };
                    PadOverlay {
                        pad: PadState {
                            buttons,
                            left_trigger,
                            right_trigger,
                            right_x: wheel.right_x,
                            right_y: wheel.right_y,
                            ..Default::default()
                        },
                        lt_override: wheel.lt_override,
                        rt_override: wheel.rt_override,
                        seat,
                        vehicle_wheel,
                    }
                }
            }
        }

        fn pad(&mut self, slot: usize) -> Option<PadState> {
            let keyboard_only = controls() == Controls::Keyboard;
            let mods = victory_mods::active();
            if keyboard_only && (!mods || slot != 0) {
                return None;
            }
            // XInput first; HID pads take the slots XInput leaves free: PlayStation pads (PS4
            // and PS5; `VICTORY_DUALSENSE`: 0 off, 1 both) and generic ones (no-name USB pads
            // and the like; `VICTORY_GENERIC_PADS=0` off), which follow `VICTORY_DUALSENSE`'s
            // 1 too. The F1 menu's DualSense source: both, no XInput.
            if slot == 0 {
                use super::playstation::Mode;
                let dualsense_only = controls() == Controls::DualSense;
                let route = XInputRoute::for_poll(
                    dualsense_only,
                    super::native_mouse_enabled(),
                    super::mnk::enabled(),
                );
                let xinput = if route == XInputRoute::Gameplay || mods {
                    std::array::from_fn(|slot| self.xinput(slot))
                } else {
                    [None; PADS]
                };
                let gameplay_xinput = if route == XInputRoute::Gameplay { xinput } else { [None; PADS] };
                let sony = if dualsense_only { Mode::Both } else { super::playstation::mode() };
                let generic = super::generic::enabled();
                let hid_mode = if sony == Mode::Off && generic { Mode::Auto } else { sony };
                let previous_hid = self.hid_slots[0];
                self.pads = super::playstation::slots(hid_mode, gameplay_xinput, &mut self.hid_slots, || {
                    let mut pads =
                        if sony == Mode::Off { Vec::new() } else { super::playstation::pads() };
                    if generic {
                        pads.extend(super::generic::pads());
                    }
                    pads
                });
                if super::playstation::triggers_enabled() {
                    let (open, pending) = victory_gpu::settings_pad_capture();
                    let allowed = !keyboard_only && !open && !pending
                        && self.hid_slots.iter().any(|id| id.is_some_and(|id| id & super::generic::ID == 0))
                        && focused() && !crate::mousehook::is_menu_or_paused();
                    super::playstation::route_triggers(&self.hid_slots, allowed);
                }
                // A Stadia controller takes the first slot XInput and the
                // PlayStation pads leave empty (`VICTORY_HID_PADS=0`: not).
                if let Some(stadia) = super::stadia::latest()
                    && let Some(free) = self.pads.iter_mut().find(|p| p.is_none())
                {
                    *free = Some(stadia);
                }
                if mods {
                    self.mod_pads = VictoryInputV1::default();
                    for pad in self.pads.iter().flatten() {
                        add_mod_pad(&mut self.mod_pads, pad);
                    }
                    // Legacy mouse bindings reserve XInput for F1; selecting DualSense
                    // also hides XInput from the title. Lua still sees physical input.
                    if route != XInputRoute::Gameplay {
                        for pad in xinput.iter().flatten() {
                            add_mod_pad(&mut self.mod_pads, pad);
                        }
                    }
                    // Auto mode prefers XInput for gameplay. A second, real Sony HID
                    // controller can drive mods without changing the title's slot ownership.
                    if sony == Mode::Auto && gameplay_xinput.iter().any(Option::is_some) {
                        for (_, pad) in super::playstation::pads() {
                            add_mod_pad(&mut self.mod_pads, &pad);
                        }
                    }
                }
                if keyboard_only {
                    return None;
                }
                let mode = victory_gpu::settings_pad_mode();
                // XInput and Sony HID can trade slot zero without an empty sample in between.
                if mode != victory_gpu::SettingsPadMode::Off && previous_hid != self.hid_slots[0] {
                    self.menu_pad.disconnected(victory_gpu::settings_pad_key);
                }
                let mut menu_only;
                // A legacy-MNK menu sample must not enter the gameplay snapshot.
                let input = if route == XInputRoute::MenuOnly
                    && mode != victory_gpu::SettingsPadMode::Off
                    && self.pads[0].is_none()
                {
                    menu_only = if mods { xinput[0] } else { self.xinput(0) };
                    &mut menu_only
                } else {
                    &mut self.pads[0]
                };
                self.menu_pad.filter(
                    input,
                    mode,
                    || {
                        let (open, pending) = victory_gpu::settings_pad_capture();
                        (focused(), open, pending)
                    },
                    Instant::now,
                    victory_gpu::settings_pad_key,
                );
                return self.pad_activity.first_pad(
                    &self.pads,
                    Instant::now,
                    focused,
                    reset_idle_timers,
                    scripted,
                );
            }
            self.pads[slot]
        }

        fn keys(&mut self) -> Vec<KeyState> {
            let physical = if victory_mods::active() {
                // Include keyboard and mouse for mods even when gameplay uses
                // controller prompts. Reuse this sampling in the title path below.
                let mut reading = self.mod_pads;
                if mod_input_focused() {
                    for vk in 1..=0xfe {
                        if super::mnk::physical_key_held(vk) {
                            reading.set_key(vk);
                        }
                    }
                    lock(&MOD_INPUT).sample(reading);
                    Some(reading)
                } else {
                    lock(&MOD_INPUT).suspend();
                    None
                }
            } else {
                None
            };
            // The F1 settings menu takes the keyboard while it is shown.
            if matches!(controls(), Controls::Gamepad | Controls::DualSense)
                || victory_gpu::SETTINGS_MENU_OPEN.load(std::sync::atomic::Ordering::Relaxed)
            {
                return Vec::new();
            }
            let mut down = scripted();
            let scripted_keys = down.len();
            if focused() {
                // Left/right modifier keys only, as devices report them; no
                // mouse buttons (below 0x08).
                let held: Vec<u8> = (0x08..=0xFE_u8)
                    .filter(|vk| !(0x10..=0x12).contains(vk) && !down.contains(vk))
                    .filter(|&vk| {
                        let held = physical.as_ref().map_or_else(
                            // SAFETY: plain query.
                            || unsafe { GetAsyncKeyState(i32::from(vk)) } < 0,
                            |reading| reading.key_down(vk),
                        );
                        held && !victory_mods::input::key_captured(vk)
                    })
                    .collect();
                down.extend(held);
            }
            down.into_iter()
                .enumerate()
                .map(|(i, vk)| KeyState {
                    // A scripted letter is the stand-in pad's key of that
                    // name, where a US layout has it (`pad_key`).
                    scan_code: (i < scripted_keys).then_some(vk).and_then(super::letter_position).unwrap_or_else(|| {
                        // SAFETY: plain query.
                        unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) }
                    }),
                    virtual_key: vk,
                    // shortcut: no characters (code point 0);
                    // the title reads scan codes and virtual keys only.
                    ..Default::default()
                })
                .collect()
        }

        fn has_trigger_motors(&self, slot: Option<usize>) -> bool {
            if controls() == Controls::Keyboard {
                return false;
            }
            let slots = slot.map_or(self.hid_slots.as_slice(), |i| &self.hid_slots[i..i + 1]);
            super::playstation::has_trigger_motors(slots)
        }

        fn rumble(&mut self, slot: usize, speeds: [u16; 4]) {
            // A physical pad can be sampled exclusively for the mod's input API.
            if controls() == Controls::Keyboard {
                return;
            }
            // A slot a HID pad has is one XInput left empty. Generic pads do not rumble.
            if let Some(id) = self.hid_slots[slot] {
                if id & super::generic::ID == 0 {
                    super::playstation::rumble(id, speeds);
                }
                return;
            }
            if controls() == Controls::DualSense {
                return;
            }
            let speeds = XINPUT_VIBRATION {
                wLeftMotorSpeed: speeds[0],
                wRightMotorSpeed: speeds[1],
            };
            // SAFETY: a valid vibration; an empty slot just fails.
            unsafe {
                if self.shim_slots[slot] && let Some((_, set)) = gameinput_shim() {
                    set(slot as u32, &speeds);
                } else {
                    XInputSetState(slot as u32, &speeds);
                }
            }
        }
    }

    /// A scripted key's virtual key: a letter, a digit, or `Enter`, `Esc`,
    /// `Tab`, `Back`, `Up`, `Down`, `Left`, `Right`.
    fn key_code(name: &str) -> Option<u8> {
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
    fn from_world() -> bool {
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
    fn script_base(start: Instant, world: Option<Instant>, from_world: bool) -> Option<Instant> {
        if from_world { world } else { Some(start) }
    }

    /// Debugging aid: `VICTORY_KEYS=<seconds>:<key>,...` holds each key for
    /// 0.2 s that long after input starts (`<from>-<to>:<key>`: all that
    /// time; with `VICTORY_KEYS_FROM=world`, after the world's first frame),
    /// with or without focus. Keys as [`key_code`] names them (the stand-in
    /// pad's table maps them to buttons). Also the keys of [`live`]
    /// (`VICTORY_KEYS_FILE`).
    fn scripted() -> Vec<u8> {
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
    struct LiveKey {
        from: Instant,
        hold: Duration,
        vk: u8,
    }

    /// One line of `VICTORY_KEYS_FILE`: `<key> [<hold s> [<after s>]]`, held
    /// 0.2 s by default, starting `after` seconds after it is read (0 by
    /// default). `None` for a line that says nothing of the kind.
    fn live_line(line: &str, read: Instant) -> Option<LiveKey> {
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
    fn live() -> Vec<u8> {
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

    #[test]
    fn live_key_lines() {
        let t = Instant::now();
        let k = live_line("Enter", t).unwrap();
        assert_eq!((k.vk, k.from, k.hold), (0x0D, t, Duration::from_millis(200)));
        let k = live_line("  w 3  ", t).unwrap();
        assert_eq!((k.vk, k.hold), (b'W', Duration::from_secs(3)));
        let k = live_line("Up 0.5 2", t).unwrap();
        assert_eq!((k.vk, k.from, k.hold), (0x26, t + Duration::from_secs(2), Duration::from_millis(500)));
        // Holds are kept to a minute; unknown keys and bad numbers say nothing or fall back.
        assert_eq!(live_line("S 999", t).unwrap().hold, Duration::from_secs(60));
        assert_eq!(live_line("D x", t).unwrap().hold, Duration::from_millis(200));
        assert!(live_line("Shift", t).is_none());
        assert!(live_line("", t).is_none());
    }

    #[test]
    fn keys_from_the_world() {
        let t = Instant::now();
        let world = t + Duration::from_secs(90);
        // VICTORY_KEYS: from input's start, or from the world (nothing before it).
        assert_eq!(script_base(t, None, false), Some(t));
        assert_eq!(script_base(t, Some(world), false), Some(t));
        assert_eq!(script_base(t, None, true), None);
        assert_eq!(script_base(t, Some(world), true), Some(world));
    }

    /// The foreground window is one of ours (the title's or our fallback).
    fn focused() -> bool {
        focused_window().is_some()
    }

    fn focused_window() -> Option<HWND> {
        let mut process = 0;
        // SAFETY: plain queries; a null window gives process 0.
        unsafe {
            let window = GetForegroundWindow();
            GetWindowThreadProcessId(window, &mut process);
            (process == GetCurrentProcessId()).then_some(window)
        }
    }

    #[test]
    fn mod_input_rearms_each_key_and_button_after_settings_or_focus_loss() {
        let mut input = ModInput::default();
        let mut raw = VictoryInputV1 { pad_buttons: 0x1000, pad_sticks: 1, ..Default::default() };
        raw.set_key(b'A');
        input.sample(raw);
        assert_eq!(input.visible, raw);
        input.suspend();
        assert_eq!(input.visible, VictoryInputV1::default());
        input.sample(raw);
        assert_eq!(input.visible, VictoryInputV1::default());
        raw.set_key(b'B');
        raw.pad_buttons |= 0x2000;
        input.sample(raw);
        assert!(input.visible.key_down(b'B'));
        assert!(!input.visible.key_down(b'A'));
        assert_eq!(input.visible.pad_buttons, 0x2000);
        input.sample(VictoryInputV1::default());
        input.sample(raw);
        assert_eq!(input.visible, raw);
    }

    #[test]
    fn mod_input_roundtrips_all_physical_buttons_and_combines_pads() {
        let mut reading = VictoryInputV1::default();
        for &(host_button, game_button) in &BUTTONS {
            let mut single = VictoryInputV1::default();
            let pad = PadState { buttons: game_button, ..PadState::default() };
            add_mod_pad(&mut single, &pad);
            assert_eq!(single.pad_buttons, u32::from(host_button));
            assert_eq!(game_buttons(host_button), game_button);
            add_mod_pad(&mut reading, &pad);
        }
        assert_eq!(reading.pad_buttons, 0xf3ff);
        add_mod_pad(&mut reading, &PadState {
            left_trigger: 30.0 / 255.0, right_trigger: 1.0, right_x: 0.1, ..PadState::default()
        });
        assert_eq!(reading.pad_buttons, 0x2_f3ff);
        assert_eq!(reading.pad_sticks, 0);
        add_mod_pad(&mut reading, &PadState { left_trigger: 1.0, left_x: -0.5, ..PadState::default() });
        assert_eq!(reading.pad_buttons, 0x3_f3ff);
        assert_eq!(reading.pad_sticks, 1);
    }

    #[test]
    fn mod_input_dualsense_and_xinput_report_the_same_south_button() {
        let mut sony_report = [0; 64];
        sony_report[0] = 1;
        sony_report[1..5].fill(128);
        sony_report[8] = 0x28; // Cross, d-pad centered.
        let sony = super::playstation::parse(super::playstation::Sony::DualSense, &sony_report, false).unwrap();
        let xbox = convert(&XINPUT_GAMEPAD { wButtons: XINPUT_GAMEPAD_A, ..Default::default() });
        for pad in [sony, xbox] {
            let mut reading = VictoryInputV1::default();
            add_mod_pad(&mut reading, &pad);
            assert_eq!(reading.pad_buttons, 0x1000);
        }
    }

    #[test]
    fn all_physical_pad_slots_share_one_idle_reset_per_second() {
        let mut activity = PadActivity::default();
        let start = Instant::now();
        let pressed = Some(PadState {
            buttons: A,
            ..Default::default()
        });
        let pads = [None, pressed, pressed, None];
        let mut resets = 0;
        for (ms, expected) in [(0, 1), (999, 1), (1000, 2)] {
            let first = activity.first_pad(
                &pads,
                || start + Duration::from_millis(ms),
                || true,
                || resets += 1,
                Vec::new,
            );
            assert_eq!(first, None);
            assert_eq!(resets, expected);
        }
    }

    #[test]
    fn pad_idle_reset_uses_normalized_xinput_thresholds() {
        let quiet = PadState {
            left_x: 7848.0 / 32767.0,
            right_y: -8689.0 / 32767.0,
            left_trigger: 30.0 / 255.0,
            right_trigger: 29.0 / 255.0,
            ..Default::default()
        };
        let mut activity = PadActivity::default();
        for pads in [[None; PADS], [Some(quiet); PADS]] {
            assert_eq!(
                activity.first_pad(
                    &pads,
                    Instant::now,
                    || true,
                    || panic!("idle input reset the timers"),
                    Vec::new,
                ),
                pads[0]
            );
        }
        for pad in [
            PadState {
                left_x: 7850.0 / 32767.0,
                ..quiet
            },
            PadState {
                right_y: -8690.0 / 32767.0,
                ..quiet
            },
            PadState {
                left_trigger: 31.0 / 255.0,
                ..quiet
            },
            PadState {
                right_trigger: 31.0 / 255.0,
                ..quiet
            },
            PadState {
                left_x: 0.2,
                left_y: 0.2,
                ..quiet
            },
        ] {
            assert!(pad_active(pad));
        }
    }

    #[test]
    fn a_background_pad_does_not_reset_idle_or_delay_the_first_foreground_reset() {
        let mut activity = PadActivity::default();
        let now = Instant::now();
        let pad = Some(PadState {
            buttons: B,
            ..Default::default()
        });
        let pads = [pad, None, None, None];
        let mut resets = 0;
        for (foreground, expected) in [(false, 0), (true, 1)] {
            let first = activity.first_pad(&pads, || now, || foreground, || resets += 1, Vec::new);
            assert_eq!(first, pad);
            assert_eq!(resets, expected);
        }
    }

    #[test]
    fn scripted_buttons_are_delivered_without_resetting_idle() {
        let mut activity = PadActivity::default();
        let pads = [Some(PadState::default()), None, None, None];
        let first = activity.first_pad(
            &pads,
            Instant::now,
            || true,
            || panic!("a scripted button reset the timers"),
            || vec![0x0D], // Enter -> A
        );
        assert_eq!(
            first,
            Some(PadState {
                buttons: A,
                ..Default::default()
            })
        );
        assert_eq!(pads[0], Some(PadState::default()));
    }

    #[test]
    fn host_pads_convert_to_console_pads() {
        let pad = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_START | XINPUT_GAMEPAD_DPAD_LEFT,
            bLeftTrigger: 255,
            sThumbLX: -32768,
            sThumbLY: 32767,
            ..Default::default()
        };
        let state = convert(&pad);
        assert_eq!(state.buttons, A | MENU | LEFT);
        assert_eq!(
            (
                state.left_trigger,
                state.left_x,
                state.left_y,
                state.right_x
            ),
            (1.0, -1.0, 1.0, 0.0)
        );
    }
}

#[cfg(test)]
mod tests;

/// Sizes and offsets as the GDK 2610 headers lay them out (a C++ probe
/// compiled against them).
#[cfg(test)]
mod abi;

#[cfg(test)]
mod raw;
