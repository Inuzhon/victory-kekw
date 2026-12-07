use super::*;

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

/// Stops the motors of the PlayStation pads read over HID, before the
/// process ends (XInput pads stop by themselves when it does).
pub(crate) fn stop_rumble() {
    #[cfg(windows)]
    if playstation::stop_rumble() {
        // Their readers send it with their next report.
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The scan code of the stand-in pad's letter `vk` on a US layout.
pub(crate) fn letter_position(vk: u8) -> Option<u32> {
    LETTER_POSITIONS.iter().find(|(_, letter)| *letter == vk).map(|&(scan, _)| scan)
}

/// Which of the stand-in pad's keys `key` is. A letter key counts by where
/// it is, not by what the layout prints on it: with the virtual key, an
/// AZERTY keyboard had forward on the key marked W, in the bottom row. Other
/// keys (Esc, Enter, the arrows) are the same key on every layout. 0: a
/// letter key in none of the pad's places.
pub(crate) fn pad_key(key: &KeyState) -> u8 {
    match LETTER_POSITIONS.iter().find(|(scan, _)| *scan == key.scan_code) {
        Some(&(_, letter)) => letter,
        None if key.virtual_key.is_ascii_uppercase() => 0,
        None => key.virtual_key,
    }
}

/// Applies one captured mouse sample. While the F1 settings menu is open,
/// motion deltas are discarded and button bits are cleared while keeping the
/// virtual mouse connected at its last position (so closing the menu causes
/// no camera jump and no disconnect/reconnect churn).
pub(crate) fn apply_mouse_sample(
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

pub(crate) fn vehicle_wheel_key(vk: u8) -> bool {
    matches!(vk, b'Q' | b'E' | VK_UP | VK_DOWN)
}

pub(crate) fn fallback_for_seat(keys: &[KeyState], seat: VehicleSeat, vehicle_wheel: bool) -> PadState {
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

pub(crate) fn keyboard_pad(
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
