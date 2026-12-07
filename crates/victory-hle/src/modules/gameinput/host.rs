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


mod input;
mod source;
mod live;

pub(crate) use input::*;
pub(crate) use live::*;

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
