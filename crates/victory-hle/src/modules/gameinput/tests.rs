use std::sync::Arc;

use super::*;
use crate::HleResolver;
use crate::HostPolicy;
use victory_loader::Provenance;
use victory_pe::ImportSymbol;

/// The eight entries after the table's first `old_len` (what it had
/// before they were added) are there, are all different and answer like
/// the table's unwritten ones: `E_NOTIMPL`, or 0 for a reading's.
fn assert_room<const N: usize>(table: &super::Table<N>, old_len: usize, reading: bool) {
    assert!(N >= old_len + 8, "{N} entries, {old_len} before");
    let spare = &table.0[old_len..old_len + 8];
    for (i, &entry) in spare.iter().enumerate() {
        assert!(!entry.is_null(), "entry {}", old_len + i);
        assert!(!spare[..i].contains(&entry), "entry {i} repeats");
        if reading {
            type Spare = extern "system" fn(*const std::ffi::c_void) -> usize;
            // SAFETY: a spare entry, which takes the object and returns a value.
            let spare: Spare = unsafe { std::mem::transmute(entry) };
            assert_eq!(spare(std::ptr::null()), 0);
        } else {
            type Spare = extern "system" fn(*const std::ffi::c_void) -> i32;
            // SAFETY: a spare entry, which takes the object and returns a result.
            let spare: Spare = unsafe { std::mem::transmute(entry) };
            assert_eq!(spare(std::ptr::null()), super::E_NOTIMPL);
        }
    }
}

#[test]
fn the_input_table_has_room_after_its_last_method() {
    assert_room(&super::INPUT, 22, false);
}

#[test]
fn the_device_table_has_room_after_its_last_method() {
    // 0xa0 is the last of the table, 21 entries.
    assert_room(&super::DEVICE, 21, false);
}

#[test]
fn the_reading_table_has_room_after_its_last_method() {
    assert_room(&super::READING, 25, true);
}

#[derive(Default)]
struct FakeHost {
    mouse: Option<MouseState>,
    pads: [Option<PadState>; PADS],
    overlay: PadState,
    lt_override: Option<f32>,
    rt_override: Option<f32>,
    seat: VehicleSeat,
    keys: Vec<KeyState>,
    rumble: Vec<(usize, [u16; 4])>,
}

struct Fake(Arc<Mutex<FakeHost>>);

impl Source for Fake {
    fn mouse(&mut self) -> Option<MouseState> { self.0.lock().unwrap().mouse }
    fn pad_overlay(&mut self) -> PadState {
        self.0.lock().unwrap().overlay
    }
    fn overlay(&mut self, _pads: &[Option<PadState>; PADS], _keys: &[KeyState]) -> PadOverlay {
        let h = self.0.lock().unwrap();
        PadOverlay {
            pad: h.overlay,
            lt_override: h.lt_override,
            rt_override: h.rt_override,
            seat: h.seat,
            vehicle_wheel: false,
        }
    }

    fn pad(&mut self, slot: usize) -> Option<PadState> {
        self.0.lock().unwrap().pads[slot]
    }
    fn keys(&mut self) -> Vec<KeyState> {
        self.0.lock().unwrap().keys.clone()
    }
    fn rumble(&mut self, slot: usize, speeds: [u16; 4]) {
        self.0.lock().unwrap().rumble.push((slot, speeds));
    }
}

fn fake() -> (&'static Hub, Arc<Mutex<FakeHost>>) {
    fake_with(false)
}

fn fake_with(one_pad: bool) -> (&'static Hub, Arc<Mutex<FakeHost>>) {
    let host = Arc::new(Mutex::new(FakeHost::default()));
    let hub = Hub::new(Box::new(Fake(Arc::clone(&host))), one_pad);
    hub.poll();
    (hub, host)
}

fn key(virtual_key: u8) -> KeyState {
    KeyState {
        scan_code: letter_position(virtual_key).unwrap_or(u32::from(virtual_key) + 0x100),
        virtual_key,
        ..Default::default()
    }
}

fn slot<F: Copy, T>(object: *const T, offset: usize) -> F {
    // SAFETY: our objects start with their table, which has the slot.
    let f = unsafe { *(*(object as *const *const *const ())).add(offset / 8) };
    // SAFETY: the caller names the slot's signature.
    unsafe { std::mem::transmute_copy(&f) }
}

/// Device callbacks seen: device index, current and previous status.
type Log = Mutex<Vec<(usize, u32, u32)>>;

extern "system" fn record(
    _token: u64,
    context: *mut c_void,
    device: *const Device,
    _timestamp: u64,
    current: u32,
    previous: u32,
) {
    // SAFETY: the test passes its log and one of the hub's devices.
    let (log, index) = unsafe { (&*(context as *const Log), (*device).index) };
    log.lock().unwrap().push((index, current, previous));
}

fn register(hub: &Hub, kind: u32, enumeration: u32, log: &Log) -> u64 {
    type Register = extern "system" fn(
        This,
        *const Device,
        u32,
        u32,
        u32,
        *mut c_void,
        Option<DeviceCallback>,
        *mut u64,
    ) -> HRESULT;
    let mut token = 0;
    let context = log as *const Log as *mut c_void;
    let register = slot::<Register, _>(&hub.object, 0x48);
    let hr = register(
        &hub.object,
        std::ptr::null(),
        kind,
        1,
        enumeration,
        context,
        Some(record),
        &mut token,
    );
    assert_eq!(hr, S_OK);
    assert_ne!(token, 0);
    token
}

fn result(hr: HRESULT, out: *const c_void) -> Result<*const Reading, HRESULT> {
    if hr == S_OK {
        Ok(out.cast())
    } else {
        assert!(out.is_null());
        Err(hr)
    }
}

fn current(hub: &Hub, kind: u32, device: usize) -> Result<*const Reading, HRESULT> {
    type Current = extern "system" fn(This, u32, *const Device, Out) -> HRESULT;
    let mut out = std::ptr::null();
    let hr = slot::<Current, _>(&hub.object, 0x20)(
        &hub.object,
        kind,
        &hub.devices[device],
        &mut out,
    );
    result(hr, out)
}

fn walk(hub: &Hub, offset: usize, from: *const Reading) -> Result<*const Reading, HRESULT> {
    type Walk = extern "system" fn(This, *const Reading, u32, *const Device, Out) -> HRESULT;
    let mut out = std::ptr::null();
    let device = reading(from).device;
    let hr =
        slot::<Walk, _>(&hub.object, offset)(&hub.object, from, GAMEPAD_KIND, device, &mut out);
    result(hr, out)
}

fn pad(reading: *const Reading) -> PadState {
    let mut state = PadState::default();
    let get =
        slot::<extern "system" fn(*const Reading, *mut PadState) -> bool, _>(reading, 0xb0);
    assert!(get(reading, &mut state));
    state
}

fn stamp(reading: *const Reading) -> (u64, u64) {
    let time = slot::<extern "system" fn(*const Reading) -> u64, _>(reading, 0x28);
    let sequence = slot::<extern "system" fn(*const Reading, u32) -> u64, _>(reading, 0x20);
    (time(reading), sequence(reading, GAMEPAD_KIND))
}

fn release(reading: *const Reading) {
    slot::<extern "system" fn(*const Reading) -> u32, _>(reading, 0x10)(reading);
}

#[test]
fn ordinal_one_resolves_to_create() {
    let r = HleResolver::new(HostPolicy::none());
    assert_eq!(
        r.classify("GameInput.dll", &ImportSymbol::Ordinal(1)),
        Some(Provenance::Hle)
    );
    assert_eq!(r.classify("GameInput.dll", &ImportSymbol::Ordinal(2)), None);
}

#[test]
fn mouse_readings_connect_and_disconnect_in_both_pad_modes() {
    for one_pad in [false, true] {
        let (hub, host) = fake_with(one_pad);
        let log = Log::default();
        register(hub, MOUSE_KIND, 2, &log);
        assert!(log.lock().unwrap().is_empty());
        let sample = MouseState { position_x: 30, position_y: -12, buttons: 1, ..Default::default() };
        host.lock().unwrap().mouse = Some(sample);
        hub.poll();
        let r = current(hub, MOUSE_KIND, MOUSE).unwrap();
        let mut got = MouseState::default();
        let get = slot::<extern "system" fn(*const Reading, *mut MouseState) -> bool, _>(r, 0x80);
        assert!(get(r, &mut got));
        assert_eq!(got, sample);
        assert!(!get(r, std::ptr::null_mut()));
        release(r);
        host.lock().unwrap().mouse = None;
        hub.poll();
        assert_eq!(current(hub, MOUSE_KIND, MOUSE), Err(DEVICE_DISCONNECTED));
        assert_eq!(*log.lock().unwrap(), [(MOUSE, STATUS_CONNECTED, 0), (MOUSE, 0, STATUS_CONNECTED)]);
    }
}

#[test]
fn mouse_motion_turns_the_right_stick() {
    let config = LookConfig { on: true, sens: 0.1, floor: 0.25, invert_y: false };
    let mut look = MouseLook::default();
    let at = |x, y, buttons| Some(MouseState { position_x: x, position_y: y, buttons, ..Default::default() });
    // The first sample only sets the reference.
    assert_eq!(look.pad(at(100, 100, 0), &config), PadState::default());
    // Right and up: stick right and up, past the floor; left button: right trigger.
    let p = look.pad(at(120, 90, 0b01), &config);
    assert!(p.right_x > 0.25 && p.right_y > 0.25, "{p:?}");
    assert_eq!((p.right_trigger, p.left_trigger), (1.0, 0.0));
    // The mouse at rest: the stick eases back to the middle.
    for _ in 0..20 { look.pad(at(120, 90, 0), &config); }
    let p = look.pad(at(120, 90, 0b10), &config);
    assert_eq!((p.right_x, p.right_y, p.left_trigger), (0.0, 0.0, 1.0));
    // No mouse (window not focused): nothing, and no jump when it comes back.
    assert_eq!(look.pad(None, &config), PadState::default());
    assert_eq!(look.pad(at(500, 500, 0), &config), PadState::default());
    // Switched off.
    let off = LookConfig { on: false, ..config };
    assert_eq!(MouseLook::default().pad(at(0, 0, 1), &off), PadState::default());
}

#[test]
fn mouse_motion_and_buttons_are_suppressed_while_settings_menu_is_open() {
    let mut mouse = MouseState::default();
    let active = apply_mouse_sample(&mut mouse, (12, -5), 0b11, false);
    assert_eq!(active, MouseState { position_x: 12, position_y: -5, buttons: 0b11, ..Default::default() });

    // Opening the F1 menu drops motion deltas and clears buttons while keeping position.
    let paused = apply_mouse_sample(&mut mouse, (40, 25), 0b01, true);
    assert_eq!(paused, MouseState { position_x: 12, position_y: -5, buttons: 0, ..Default::default() });

    // Closing the F1 menu resumes cleanly from the preserved position with no jump.
    let resumed = apply_mouse_sample(&mut mouse, (3, 4), 0b10, false);
    assert_eq!(resumed, MouseState { position_x: 15, position_y: -1, buttons: 0b10, ..Default::default() });
}

#[test]
fn pads_connect_report_and_disconnect() {
    let (hub, host) = fake();
    let log = Log::default();
    register(hub, GAMEPAD_KIND, 2, &log);
    // Blocking enumeration ran before registration returned: with no
    // host pad the keyboard's stand-in is the only one.
    assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

    host.lock().unwrap().pads[1] = Some(PadState {
        buttons: A,
        left_x: 0.5,
        ..Default::default()
    });
    hub.poll();
    assert_eq!(
        log.lock().unwrap()[1..],
        [(1, STATUS_CONNECTED, 0), (FALLBACK, 0, STATUS_CONNECTED)]
    );

    let first = current(hub, GAMEPAD_KIND, 1).unwrap();
    assert_eq!(pad(first).buttons, A);
    assert_eq!(pad(first).left_x, 0.5);
    // No change, no new reading.
    hub.poll();
    let again = current(hub, GAMEPAD_KIND, 1).unwrap();
    assert_eq!(again, first);
    release(again);

    std::thread::sleep(Duration::from_millis(2));
    host.lock().unwrap().pads[1].as_mut().unwrap().buttons = B;
    hub.poll();
    let second = current(hub, GAMEPAD_KIND, 1).unwrap();
    assert_eq!(pad(second).buttons, B);
    let (t1, s1) = stamp(first);
    let (t2, s2) = stamp(second);
    assert!(t2 > t1 && s2 == s1 + 1);
    assert!(t2 <= now());

    // The title's edge check: previous of current, and back again.
    assert_eq!(walk(hub, 0x30, second), Ok(first));
    assert_eq!(walk(hub, 0x28, first), Ok(second));
    assert_eq!(walk(hub, 0x28, second), Err(READING_NOT_FOUND));
    assert_eq!(walk(hub, 0x30, first), Err(READING_NOT_FOUND));
    for r in [first, first, second, second] {
        release(r);
    }

    host.lock().unwrap().pads[1] = None;
    hub.poll();
    assert_eq!(
        log.lock().unwrap()[3..],
        [(1, 0, STATUS_CONNECTED), (FALLBACK, STATUS_CONNECTED, 0)]
    );
    assert_eq!(current(hub, GAMEPAD_KIND, 1), Err(DEVICE_DISCONNECTED));
    // The stand-in is back, at rest.
    let rest = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
    assert_eq!(pad(rest), PadState::default());
    release(rest);
}

/// A pad a receiver answers for while it is switched off comes back as a
/// success and an all-zero state. It is not a device the title can use:
/// counting it as one takes the keyboard's stand-in pad away, and the
/// title then waits for input from a pad nobody can press.
#[test]
fn an_all_zero_pad_is_not_a_device_the_title_can_use() {
    let (hub, host) = fake();
    let log = Log::default();
    register(hub, GAMEPAD_KIND, 2, &log);
    assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

    // The receiver answers, the pad is off: still only the stand-in.
    host.lock().unwrap().pads[0] = Some(PadState::default());
    hub.poll();
    assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

    // Its first input makes it a device.
    host.lock().unwrap().pads[0] = Some(PadState {
        buttons: A,
        ..Default::default()
    });
    hub.poll();
    assert_eq!(
        log.lock().unwrap()[1..],
        [(0, STATUS_CONNECTED, 0), (FALLBACK, 0, STATUS_CONNECTED)]
    );

    // At rest it stays connected: it has shown it is there.
    host.lock().unwrap().pads[0] = Some(PadState::default());
    hub.poll();
    assert_eq!(log.lock().unwrap().len(), 3);

    // The receiver stops answering: it goes, the stand-in returns.
    host.lock().unwrap().pads[0] = None;
    hub.poll();
    assert_eq!(
        log.lock().unwrap()[3..],
        [(0, 0, STATUS_CONNECTED), (FALLBACK, STATUS_CONNECTED, 0)]
    );
}

#[cfg(windows)]
#[test]
fn controller_prompts_unless_mouse_and_keyboard_is_on() {
    use super::{Controls, pads_only_for};
    assert!(pads_only_for(Controls::Auto, false), "AUTO with MOUSE AND KEYBOARD off");
    assert!(!pads_only_for(Controls::Auto, true), "AUTO with MOUSE AND KEYBOARD on");
    for mnk in [false, true] {
        assert!(pads_only_for(Controls::Gamepad, mnk));
        assert!(pads_only_for(Controls::DualSense, mnk));
        assert!(!pads_only_for(Controls::Keyboard, mnk));
    }
}

#[cfg(windows)]
#[test]
fn native_mouse_respects_the_selected_device_and_legacy_override() {
    assert!(native_mouse_for(Controls::Keyboard, false, true));
    assert!(native_mouse_for(Controls::Auto, true, true));
    assert!(!native_mouse_for(Controls::Auto, false, true));
    for mnk in [false, true] {
        assert!(!native_mouse_for(Controls::Gamepad, mnk, true));
        assert!(!native_mouse_for(Controls::DualSense, mnk, true));
        assert!(!native_mouse_for(Controls::Keyboard, mnk, false));
        assert!(!native_mouse_for(Controls::Auto, mnk, false));
    }
}

#[cfg(windows)]
#[test]
fn prompt_art_matches_the_active_input_path() {
    use super::{Controls, stock_key_prompts_for};
    // F1 AUTO: the launcher adds the profile when the user turns MNK on.
    assert!(!stock_key_prompts_for(Controls::Auto, false, false, false));
    assert!(stock_key_prompts_for(Controls::Auto, true, true, true));
    // An explicit controller mode wins even with native mouse and a profile.
    for mode in [Controls::Gamepad, Controls::DualSense] {
        assert!(!stock_key_prompts_for(mode, true, true, true));
    }
    assert!(stock_key_prompts_for(Controls::Keyboard, false, false, false));
    assert!(!stock_key_prompts_for(Controls::Keyboard, true, false, true));
    assert!(stock_key_prompts_for(Controls::Auto, true, false, false));
}

#[test]
fn mod_input_capture_filters_single_physical_and_fallback_pads_after_merging() {
    let overlay = PadOverlay {
        pad: PadState { buttons: Y, ..Default::default() }, ..Default::default()
    };
    for (one_pad, physical, slot) in [(true, true, FALLBACK), (false, true, 0), (false, false, FALLBACK)] {
        let (hub, _) = fake_with(one_pad);
        let mut pads = [None; PADS];
        if physical {
            pads[0] = Some(PadState { buttons: A | B, ..Default::default() });
        }
        for blocked in [A | Y, 0] {
            let routing = InputRouting { one_pad, pads_only: true, menu_open: false, captured_buttons: blocked };
            hub.state().poll(&hub.devices, routing, pads, Vec::new(), None, overlay);
            let r = current(hub, GAMEPAD_KIND, slot).unwrap();
            let visible = pad(r).buttons;
            release(r);
            let combined = if physical { A | B | Y } else { Y };
            assert_eq!(visible, combined & !blocked);
        }
    }
}

#[test]
fn captured_mouse_drives_the_pad_without_exposing_a_mouse_device() {
    let (hub, _) = fake_with(true);
    let mut raw_mouse = MouseState::default();
    let poll = |sample, menu_open, pads, one_pad| {
        let routing = InputRouting { one_pad, pads_only: true, menu_open, captured_buttons: 0 };
        hub.state().poll(&hub.devices, routing, pads, vec![key(b'W')], sample, PadOverlay::default());
        assert_eq!(current(hub, MOUSE_KIND, MOUSE), Err(DEVICE_DISCONNECTED));
        assert_eq!(current(hub, KEYBOARD_KIND, KEYBOARD), Err(DEVICE_DISCONNECTED));
        let slot = if one_pad { FALLBACK } else { 0 };
        let reading = current(hub, GAMEPAD_KIND, slot).unwrap();
        let state = pad(reading);
        release(reading);
        state
    };

    // No window capture, then the first focussed sample establishes a reference.
    let no_pads = [None; PADS];
    let neutral_look = |pad: PadState| {
        assert_eq!((pad.right_x, pad.right_y, pad.left_trigger, pad.right_trigger), (0.0, 0.0, 0.0, 0.0));
    };
    neutral_look(poll(None, false, no_pads, true));
    neutral_look(poll(Some(raw_mouse), false, no_pads, true));

    let physical_pad = PadState { buttons: A, left_x: -0.5, ..Default::default() };
    let physical = Some(physical_pad);
    let pads = std::array::from_fn(|slot| if slot == 0 { physical } else { None });
    let moved = apply_mouse_sample(&mut raw_mouse, (12, -8), 0b01, false);
    let pad = poll(Some(moved), false, pads, true);
    assert!(pad.right_x > 0.25 && pad.right_y > 0.25, "{pad:?}");
    assert_eq!((pad.buttons, pad.left_x, pad.left_y, pad.right_trigger), (A, -0.5, 1.0, 1.0));

    // F1 drops motion and clicks without moving the device reference.
    let menu = apply_mouse_sample(&mut raw_mouse, (1000, 1000), 0b11, true);
    assert_eq!((menu.position_x, menu.position_y), (moved.position_x, moved.position_y));
    neutral_look(poll(Some(menu), true, no_pads, true));
    neutral_look(poll(Some(menu), false, no_pads, true));
    let resumed = apply_mouse_sample(&mut raw_mouse, (-12, 8), 0b10, false);
    let pad = poll(Some(resumed), false, no_pads, true);
    assert!(pad.right_x < -0.25 && pad.right_y < -0.25, "{pad:?}");
    assert_eq!(pad.left_trigger, 1.0);

    // Focus loss drops the look, and reacquiring at a different position causes no jump.
    neutral_look(poll(None, false, no_pads, true));
    let reacquired = apply_mouse_sample(&mut raw_mouse, (1000, 1000), 0, false);
    neutral_look(poll(Some(reacquired), false, no_pads, true));

    // When the client wants individual devices, a physical pad owns its slot.
    let moved = apply_mouse_sample(&mut raw_mouse, (12, -8), 0b11, false);
    assert_eq!(poll(Some(moved), false, pads, false), physical_pad);
    assert_eq!(current(hub, GAMEPAD_KIND, FALLBACK), Err(DEVICE_DISCONNECTED));
}

#[test]
fn keys_feed_the_keyboard_and_the_stand_in_pad() {
    let (hub, host) = fake();
    let log = Log::default();
    register(hub, KEYBOARD_KIND, 2, &log);
    assert_eq!(*log.lock().unwrap(), [(KEYBOARD, STATUS_CONNECTED, 0)]);

    let keys = vec![key(b'W'), key(0x0D), key(b'L'), key(b'G')];
    host.lock().unwrap().keys = keys.clone();
    hub.poll();
    let r = current(hub, KEYBOARD_KIND, KEYBOARD).unwrap();
    let count = slot::<extern "system" fn(*const Reading) -> u32, _>(r, 0x70);
    let state =
        slot::<extern "system" fn(*const Reading, u32, *mut KeyState) -> u32, _>(r, 0x78);
    assert_eq!(count(r), 4);
    let mut got = [KeyState::default(); 8];
    assert_eq!(state(r, 8, got.as_mut_ptr()), 4);
    assert_eq!(got[..4], keys[..]);
    release(r);

    let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
    assert_eq!(
        pad(r),
        PadState {
            buttons: A,
            left_y: 1.0,
            right_x: 1.0,
            right_trigger: 1.0,
            ..Default::default()
        }
    );
    release(r);
    // A keyboard reading is no gamepad reading.
    assert_eq!(current(hub, GAMEPAD_KIND, KEYBOARD), Err(READING_NOT_FOUND));
}

/// The platform refuses a reading-callback registration (measured on the
/// host's GameInput.dll: E_NOTIMPL, the token cleared), so a title that
/// checks the HRESULT falls back to polling instead of waiting for
/// callbacks this runtime never calls.
#[test]
fn a_reading_callback_registration_is_refused_like_the_platform_does() {
    let (hub, _host) = fake();
    type Register = extern "system" fn(
        This,
        *const c_void,
        u32,
        f32,
        *mut c_void,
        *const c_void,
        *mut u64,
    ) -> HRESULT;
    let register = slot::<Register, _>(&hub.object, 0x40);
    let mut token = 0xdead_beef_u64;
    assert_eq!(
        register(
            &hub.object,
            std::ptr::null(),
            0,
            0.0,
            std::ptr::null_mut(),
            std::ptr::null(),
            &mut token
        ),
        E_NOTIMPL
    );
    assert_eq!(token, 0, "the token is cleared");
}

#[test]
fn the_stand_in_pad_reads_letters_by_their_place() {
    // An AZERTY keyboard: the key above S is marked Z, the one left of S is Q.
    let at = |scan_code, virtual_key| KeyState { scan_code, virtual_key, ..Default::default() };
    let pad = fallback(&[at(0x11, b'Z'), at(0x1E, b'Q')]);
    assert_eq!((pad.left_x, pad.left_y, pad.left_trigger), (-1.0, 1.0, 0.0));
    // Its key marked W is in the bottom row, where the left trigger is.
    // The physical right shoulder key is independent of its reported letter as well.
    let pad = fallback(&[at(0x2C, b'W'), at(0x12, b'.')]);
    assert_eq!((pad.left_x, pad.left_y, pad.left_trigger), (0.0, 0.0, 1.0));
    assert_eq!(pad.buttons, RIGHT_SHOULDER);
    // A letter in none of the pad's places presses nothing (Dvorak's S, right of L).
    assert_eq!(fallback(&[at(0x27, b'S')]), PadState::default());
    // Keys that are no letters are the same on every layout.
    assert_eq!(fallback(&[at(0x1C, 0x0D)]).buttons, A);
}

#[test]
fn a_host_pad_feeds_the_one_pad_which_never_goes() {
    let (hub, host) = fake_with(true);
    let log = Log::default();
    register(hub, GAMEPAD_KIND, 2, &log);
    assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);
    let pad = |hub: &Hub| match &hub.state().slots[FALLBACK].history.back().unwrap().value {
        Value::Pad(p) => *p,
        _ => unreachable!(),
    };
    host.lock().unwrap().keys = vec![key(b'D')];
    hub.poll();
    assert_eq!(pad(hub).left_x, 1.0);
    // A pad is switched on, in any slot: its input arrives, beside the
    // keyboard's, and no device comes or goes.
    host.lock().unwrap().pads[2] = Some(PadState { buttons: A, left_y: -0.5, ..Default::default() });
    hub.poll();
    let p = pad(hub);
    assert_eq!((p.buttons, p.left_x, p.left_y), (A, 1.0, -0.5));
    let device: *const Device = &hub.devices[FALLBACK];
    set_rumble(device, &[1.0, 0.0, 0.0, 0.0]);
    assert_eq!(host.lock().unwrap().rumble, [(2, [u16::MAX, 0, 0, 0])]);
    // And off again.
    host.lock().unwrap().pads[2] = None;
    host.lock().unwrap().keys.clear();
    hub.poll();
    assert_eq!(pad(hub), PadState::default());
    assert_eq!(log.lock().unwrap().len(), 1);
    assert!(!hub.state().slots[2].connected);
}

#[test]
fn async_enumeration_waits_for_the_poll_and_unregistering_stops_callbacks() {
    let (hub, host) = fake();
    let log = Log::default();
    let token = register(hub, GAMEPAD_KIND, ASYNC_ENUMERATION, &log);
    assert!(log.lock().unwrap().is_empty());
    hub.poll();
    assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

    let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
    assert!(unregister(&hub.object, token, 5000));
    host.lock().unwrap().pads[0] = Some(PadState::default());
    hub.poll();
    assert_eq!(log.lock().unwrap().len(), 1);
}

#[test]
fn unregistering_waits_for_a_running_callback() {
    use std::sync::atomic::AtomicBool;
    static INSIDE: AtomicBool = AtomicBool::new(false);
    static LEAVE: AtomicBool = AtomicBool::new(false);
    static FROM_INSIDE: AtomicU32 = AtomicU32::new(0);
    extern "system" fn slow(
        token: u64,
        context: *mut c_void,
        _: *const Device,
        _: u64,
        _: u32,
        _: u32,
    ) {
        // From inside its own callback, unregistering fails at once.
        let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(context, 0x68);
        if !unregister(context.cast(), token, 0) {
            FROM_INSIDE.fetch_add(1, Ordering::SeqCst);
        }
        INSIDE.store(true, Ordering::SeqCst);
        while !LEAVE.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let (hub, host) = fake();
    type Register = extern "system" fn(
        This,
        *const Device,
        u32,
        u32,
        u32,
        *mut c_void,
        Option<DeviceCallback>,
        *mut u64,
    ) -> HRESULT;
    let register = slot::<Register, _>(&hub.object, 0x48);
    let mut token = 0;
    let context = (&raw const hub.object).cast_mut().cast();
    assert_eq!(
        register(&hub.object, std::ptr::null(), GAMEPAD_KIND, 1, 0, context, Some(slow), &mut token),
        S_OK
    );
    // A pad with input is a device: the registration's callback runs
    // when it connects.
    host.lock().unwrap().pads[1] = Some(PadState {
        buttons: A,
        ..Default::default()
    });
    let poller = std::thread::spawn(|| hub.poll());
    while !INSIDE.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(1));
    }
    let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
    assert!(!unregister(&hub.object, token, 5000), "times out while it runs");
    let leave = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(50));
        LEAVE.store(true, Ordering::SeqCst);
    });
    let start = Instant::now();
    assert!(unregister(&hub.object, token, u64::MAX), "waits for it");
    assert!(start.elapsed() >= Duration::from_millis(40));
    assert_eq!(FROM_INSIDE.load(Ordering::SeqCst), 1);
    poller.join().unwrap();
    leave.join().unwrap();
}

#[test]
fn devices_are_found_by_id_and_rumble_reaches_the_host() {
    let (hub, host) = fake();
    host.lock().unwrap().pads[2] = Some(PadState::default());
    hub.poll();
    let device = &hub.devices[2] as *const Device;
    let info = slot::<extern "system" fn(*const Device) -> *const u8, _>(device, 0x18);
    // SAFETY: the info has the id at +0x20.
    let id = unsafe { *(info(device).add(0x20) as *const [u8; 32]) };
    assert_ne!(id, [0; 32]);

    type Find = extern "system" fn(This, *const [u8; 32], Out) -> HRESULT;
    let find = slot::<Find, _>(&hub.object, 0x80);
    let mut out = std::ptr::null();
    assert_eq!(find(&hub.object, &id, &mut out), S_OK);
    assert_eq!(out, device.cast());
    assert_eq!(find(&hub.object, &[1; 32], &mut out), DEVICE_NOT_FOUND);
    assert!(out.is_null());

    type Rumble = extern "system" fn(*const Device, *const [f32; 4]);
    let rumble = slot::<Rumble, _>(device, 0x50);
    rumble(device, &[0.5, 1.0, 2.0, 0.25]);
    rumble(&hub.devices[FALLBACK], &[1.0; 4]);
    rumble(device, std::ptr::null());
    assert_eq!(host.lock().unwrap().rumble, [(2, [32767, 65535, 65535, 16383]), (2, [0; 4])]);
}

/// RegisterSystemButtonCallback (slot 0x50) takes six arguments: the button
/// filter comes before the context and the callback. It used to share the
/// five-argument keyboard-layout handler, so its fifth argument (the
/// title's callback) was taken for the token out: the token was written
/// over the title's callback instead of into the title's token.
#[test]
fn a_system_button_registration_writes_its_token_and_not_the_callback() {
    let (hub, _host) = fake();
    type Register = extern "system" fn(
        This,
        *const Device,
        u32,
        *mut c_void,
        *const c_void,
        *mut u64,
    ) -> HRESULT;
    let register = slot::<Register, _>(&hub.object, 0x50);
    // What a title's callback code would be: writable, so the old
    // handler's stray write is observable here instead of fatal.
    let callback = [0xa5u8; 8];
    let mut token = 0;
    let hr = register(
        &hub.object,
        std::ptr::null(),
        1,
        std::ptr::null_mut(),
        callback.as_ptr().cast(),
        &mut token,
    );
    assert_eq!(hr, S_OK);
    assert_ne!(token, 0, "the token out is written");
    assert_eq!(callback, [0xa5u8; 8], "the callback is not written over");
}

#[test]
fn shooter_keys_and_overlay_merge_into_pads() {
    let (hub, host) = fake_with(true);
    host.lock().unwrap().keys = vec![key(0x20), key(b'R'), key(0xA0), key(0xA2)];
    host.lock().unwrap().overlay = PadState {
        buttons: RIGHT_STICK,
        left_trigger: 1.0,
        right_trigger: 1.0,
        ..Default::default()
    };
    hub.poll();
    let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
    assert_eq!(
        pad(r),
        PadState {
            buttons: A | X | LEFT_STICK | RIGHT_STICK,
            left_trigger: 1.0,
            right_trigger: 1.0,
            ..Default::default()
        }
    );
    release(r);

    // Multi-pad mode also merges overlay onto the active first pad.
    let (hub2, host2) = fake_with(false);
    host2.lock().unwrap().pads[1] = Some(PadState {
        buttons: X,
        ..Default::default()
    });
    host2.lock().unwrap().overlay = PadState {
        right_trigger: 1.0,
        ..Default::default()
    };
    hub2.poll();
    let r2 = current(hub2, GAMEPAD_KIND, 1).unwrap();
    assert_eq!(pad(r2).buttons, X);
    assert_eq!(pad(r2).right_trigger, 1.0);
    release(r2);
}

#[test]
fn mouse_delta_shares_across_blending_cameras_in_same_tick() {
    CAPTURE_WINDOW.store(0, Ordering::SeqCst);
    RAW_DX.store(12, Ordering::SeqCst);
    RAW_DY.store(-7, Ordering::SeqCst);
    assert_eq!(take_mouse_delta_at(0x1000, 10_000), (0, 0));

    CAPTURE_WINDOW.store(1, Ordering::SeqCst);
    RAW_DX.store(24, Ordering::SeqCst);
    RAW_DY.store(-9, Ordering::SeqCst);
    assert_eq!(take_mouse_delta_at(0x1000, 20_000), (24, -9));
    // Second camera blending in the same tick gets the same delta.
    assert_eq!(take_mouse_delta_at(0x2000, 20_500), (24, -9));
    // Next frame for camera 1 consumes fresh delta (now 0).
    assert_eq!(take_mouse_delta_at(0x1000, 36_000), (0, 0));
    CAPTURE_WINDOW.store(0, Ordering::SeqCst);
}

#[test]
fn menu_and_pause_states_release_and_recapture_mouse() {
    assert!(should_capture_mouse(true, true, true, false));
    assert!(!should_capture_mouse(true, true, true, true));
    assert!(!should_capture_mouse(true, true, false, false));
    assert!(!should_capture_mouse(true, false, true, false));
    assert!(!should_capture_mouse(false, true, true, false));
}

#[test]
fn radial_wheel_cursor_selects_sectors_clamps_and_holds_steady() {
    let mut ws = WheelState::default();
    let ctx = |now_us| WheelStepCtx {
        now_us,
        ..Default::default()
    };
    // Opening frame initializes wheel state and ignores pre-open mouse deltas.
    assert_eq!(
        step_radial_wheel(&mut ws, true, 120, -80, 0.008, ctx(1_000)),
        RadialWheelOut::default()
    );
    assert!(ws.active && ws.cursor_initialized);

    // Small tremor inside deadzone stays neutral.
    assert_eq!(
        step_radial_wheel(&mut ws, true, 10, 0, 0.008, ctx(17_000)),
        RadialWheelOut::default()
    );

    // Moving right deflects to >= 0.90 on right_x.
    let out = step_radial_wheel(&mut ws, true, 80, 0, 0.008, ctx(33_000));
    assert!(
        out.right_x >= 0.90
            && out.right_y.abs() < 1e-5
            && out.lt_override.is_none()
            && out.rt_override.is_none(),
        "got {out:?}"
    );

    // Holding mouse still preserves the selected sector.
    let held = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(49_000));
    assert_eq!(held, out);

    // Overshooting far right clamps to unit disk so moving up-left switches without wind-up lag.
    let _ = step_radial_wheel(&mut ws, true, 500, 0, 0.008, ctx(65_000));
    assert!((ws.cx - 1.0).abs() < 1e-5);
    let up_left = step_radial_wheel(&mut ws, true, -160, -160, 0.008, ctx(81_000));
    assert!(
        up_left.right_x < 0.0 && up_left.right_y > 0.7,
        "expected upper-left switch, got {up_left:?}"
    );

    // Closing resets state completely.
    assert_eq!(
        step_radial_wheel(&mut ws, false, 50, 50, 0.008, ctx(97_000)),
        RadialWheelOut::default()
    );
    assert!(!ws.active && !ws.cursor_initialized && ws.cx == 0.0 && ws.cy == 0.0);
}

#[test]
fn radial_wheel_scroll_down_pulses_rt_and_up_pulses_lt_with_invert() {
    let mut ws = WheelState::default();
    let ctx = |now_us| WheelStepCtx {
        now_us,
        ..Default::default()
    };
    let _ = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(10_000));

    // Scroll down (delta < 0) -> RT (1.0), then Gap (0.0), then Idle (None).
    queue_wheel_scroll(&mut ws, -120, false);
    let p1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(20_000));
    assert_eq!((p1.lt_override, p1.rt_override), (None, Some(1.0)));
    assert_eq!(
        step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(50_000)).rt_override,
        Some(1.0)
    );
    // After >= 45ms -> Gap(0.0)
    assert_eq!(
        step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(70_000)).rt_override,
        Some(0.0)
    );
    // After >= 45ms gap -> Idle(None)
    let idle = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(120_000));
    assert_eq!((idle.lt_override, idle.rt_override), (None, None));

    // Scroll up (delta > 0) -> LT (1.0), invertible with invert=true -> RT (1.0).
    queue_wheel_scroll(&mut ws, 120, false);
    let up = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(130_000));
    assert_eq!((up.lt_override, up.rt_override), (Some(1.0), None));
    assert_eq!(
        step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(180_000)).lt_override,
        Some(0.0)
    );
    assert_eq!(
        step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(230_000)).lt_override,
        None
    );

    queue_wheel_scroll(&mut ws, -120, true);
    let inv = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(240_000));
    assert_eq!((inv.lt_override, inv.rt_override), (Some(1.0), None));
}

#[test]
fn radial_wheel_scroll_inserts_pre_release_when_trigger_held_by_throttle() {
    let mut ws = WheelState::default();
    let ctx_held = |now_us, engine_time_ms, pad_delivered_ts| WheelStepCtx {
        now_us,
        engine_time_ms: Some(engine_time_ms),
        pad_delivered_ts,
        base_lt: 0.0,
        base_rt: 1.0, // e.g. W held while driving
    };
    // Idle while W is held: no trigger override, throttle stays untouched.
    let idle = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(10_000, 100, 10_000));
    assert_eq!((idle.lt_override, idle.rt_override), (None, None));

    // Scroll down 2 notches while W is still held: PreRelease(0.0) -> Pulse(1.0) -> Gap(0.0) -> Pulse(1.0) -> Gap(0.0) -> Idle(None).
    queue_wheel_scroll(&mut ws, -240, false);
    let pre = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(20_000, 100, 10_000));
    assert_eq!(pre.rt_override, Some(0.0));
    // Still holding PreRelease until game both reads it and steps sim frame.
    let pre_wait = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(28_000, 100, 20_000));
    assert_eq!(pre_wait.rt_override, Some(0.0));

    // Game read PreRelease (ts=20_000) and sim frame advanced (100 -> 116): Pulse(1.0) begins.
    let pulse1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(36_000, 116, 20_000));
    assert_eq!(pulse1.rt_override, Some(1.0));
    // Before 45ms, even with sim advance + delivery, Pulse holds 1.0.
    let pulse1_early = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(60_000, 133, 36_000));
    assert_eq!(pulse1_early.rt_override, Some(1.0));
    // At 15 FPS (>= 45ms elapsed, e.g. 85ms, but sim frame still 116 or not delivered yet): Pulse STILL holds!
    let pulse1_slow = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(85_000, 116, 36_000));
    assert_eq!(pulse1_slow.rt_override, Some(1.0));
    // Once >= 45ms AND sim frame advanced AND delivered: Gap(0.0).
    let gap1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(90_000, 166, 36_000));
    assert_eq!(gap1.rt_override, Some(0.0));

    // Second notch skips PreRelease because Gap already held RT at 0.0.
    let pulse2 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(140_000, 216, 90_000));
    assert_eq!(pulse2.rt_override, Some(1.0));
    let gap2 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(190_000, 266, 140_000));
    assert_eq!(gap2.rt_override, Some(0.0));
    let done = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(240_000, 316, 190_000));
    assert_eq!(done.rt_override, None);
}

#[test]
fn radial_wheel_scroll_before_first_poll_does_not_pollute_cursor() {
    // Simulates `on_mouse_wheel` firing before first `step_radial_wheel` poll.
    let mut ws = WheelState {
        active: true,
        ..Default::default()
    };
    queue_wheel_scroll(&mut ws, -120, false);

    // Pre-open camera deltas (500, -300) must be discarded while queued scroll still pulses RT.
    let first = step_radial_wheel(
        &mut ws,
        true,
        500,
        -300,
        0.008,
        WheelStepCtx {
            now_us: 10_000,
            ..Default::default()
        },
    );
    assert_eq!(first.right_x, 0.0);
    assert_eq!(first.right_y, 0.0);
    assert_eq!(first.rt_override, Some(1.0));
    assert_eq!((ws.cx, ws.cy), (0.0, 0.0));
    assert!(ws.cursor_initialized);
}

#[test]
fn driver_vs_passenger_seat_remaps_throttle_pitch_and_mouse_buttons() {
    let keys = vec![key(b'W'), key(b'F'), key(0x20), key(0xA0), key(0xA2)];
    // On foot / passenger: W drives left_y, LShift/LCtrl press L3/R3.
    let on_foot = fallback_for_seat(&keys, VehicleSeat::None, false);
    assert_eq!(on_foot.left_y, 1.0);
    assert_eq!(on_foot.right_trigger, 0.0);
    assert_eq!(on_foot.buttons, A | LEFT_STICK | RIGHT_STICK);

    let passenger = fallback_for_seat(&keys, VehicleSeat::Passenger, false);
    assert_eq!(passenger, on_foot);

    // Driver: W/S -> RT/LT, disconnected from left_y; LShift/LCtrl -> left_y (+1/-1) with L3/R3 suppressed; F -> L3 horn kept.
    let driver = fallback_for_seat(&[key(b'W'), key(b'F'), key(0x20)], VehicleSeat::Driver, false);
    assert_eq!(driver.right_trigger, 1.0);
    assert_eq!(driver.left_trigger, 0.0);
    assert_eq!(driver.left_y, 0.0);
    assert_eq!(driver.buttons, A | LEFT_STICK);

    let driver_brake = fallback_for_seat(&[key(b'S'), key(0xA2)], VehicleSeat::Driver, false);
    assert_eq!(driver_brake.left_trigger, 1.0);
    assert_eq!(driver_brake.left_y, -1.0);
    assert_eq!(driver_brake.buttons, 0); // LCtrl -> R3 suppressed

    let driver_pitch = fallback_for_seat(&[key(0xA0), key(0xA1), key(0xA3)], VehicleSeat::Driver, false);
    assert_eq!(driver_pitch.left_y, 1.0);
    assert_eq!(driver_pitch.buttons, 0); // LShift/RShift -> L3 & RCtrl -> R3 suppressed

    // Driver mouse buttons when wheel closed: RMB -> LB, LMB -> RB, MMB -> R3.
    assert_eq!(
        overlay_mouse_mapping(VehicleSeat::Driver, false, true, true, true),
        (LEFT_SHOULDER | RIGHT_SHOULDER | RIGHT_STICK, 0.0, 0.0)
    );
    // Driver mouse buttons when wheel open: LB/RB and LT/RT stay unmapped.
    assert_eq!(
        overlay_mouse_mapping(VehicleSeat::Driver, true, true, true, false),
        (0, 0.0, 0.0)
    );
    // Passenger / None / AircraftPilot keep RMB -> LT, LMB -> RT.
    assert_eq!(
        overlay_mouse_mapping(VehicleSeat::Passenger, false, true, true, false),
        (0, 1.0, 1.0)
    );
    assert_eq!(
        overlay_mouse_mapping(VehicleSeat::None, false, true, false, true),
        (RIGHT_STICK, 0.0, 1.0)
    );
    assert_eq!(
        overlay_mouse_mapping(VehicleSeat::AircraftPilot, false, true, true, true),
        (RIGHT_STICK, 1.0, 1.0)
    );

    // AircraftPilot keeps the on-foot axes: W/S -> left_y pitch, Z/G -> LT/RT, Shift/Ctrl -> L3/R3.
    let pilot = fallback_for_seat(&keys, VehicleSeat::AircraftPilot, false);
    assert_eq!(pilot, on_foot);
    let pilot_pitch_down = fallback_for_seat(
        &[key(b'S'), key(b'Z'), key(b'G')],
        VehicleSeat::AircraftPilot,
        false,
    );
    assert_eq!(pilot_pitch_down.left_y, -1.0);
    assert_eq!(pilot_pitch_down.left_trigger, 1.0);
    assert_eq!(pilot_pitch_down.right_trigger, 1.0);
}

#[test]
fn on_foot_keys_match_the_stock_prompts() {
    for (vk, button) in [
        (b'M', VIEW), (b'C', B), (b'R', X), (9, LEFT_SHOULDER), (b'E', RIGHT_SHOULDER),
        (b'V', 0), (b'Q', 0),
    ] {
        assert_eq!(keyboard_pad(&[key(vk)], VehicleSeat::None, false, &[]), PadState {
            buttons: button,
            ..Default::default()
        }, "virtual key {vk:#x}");
    }
}

#[test]
fn vehicle_quick_select_routes_each_key_in_only_its_own_direction() {
    let bound = [(b'Q', RIGHT_SHOULDER), (b'E', RIGHT_SHOULDER), (VK_UP, UP), (VK_DOWN, DOWN)];
    for (vk, button, y) in [
        (b'Q', LEFT_SHOULDER, 0.0), (b'E', RIGHT_SHOULDER, 0.0),
        (VK_UP, 0, 1.0), (VK_DOWN, 0, -1.0), (b'I', 0, 1.0), (b'K', 0, -1.0),
    ] {
        let input = keyboard_pad(&[key(vk)], VehicleSeat::Driver, true, &bound);
        assert_eq!((input.buttons, input.right_y), (button, y), "virtual key {vk:#x}");
    }
    for (vk, button) in [(VK_UP, UP), (VK_DOWN, DOWN)] {
        let input = keyboard_pad(&[key(vk)], VehicleSeat::Driver, false, &bound);
        assert_eq!((input.buttons, input.right_y), (button, 0.0));
    }
}

#[test]
fn state_poll_applies_trigger_overrides_over_held_throttle() {
    let (hub, host) = fake_with(true);
    {
        let mut h = host.lock().unwrap();
        h.seat = VehicleSeat::Driver;
        h.keys = vec![key(b'W')];
        h.rt_override = Some(0.0);
        h.lt_override = Some(1.0);
    }
    hub.poll();
    let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
    let p = pad(r);
    assert_eq!(p.right_trigger, 0.0);
    assert_eq!(p.left_trigger, 1.0);
    assert_eq!(p.left_y, 0.0);
    release(r);
}

#[test]
fn effective_base_triggers_matches_one_pad_and_multi_pad_poll_rules() {
    let keys = vec![key(b'W')];
    let pad0 = PadState::default();
    let pads_with_real = [Some(pad0), None, None, None];
    let no_pads = [None, None, None, None];

    // one_pad=true merges keyboard driver W -> rt=1.0 even with a real pad idle.
    assert_eq!(
        effective_base_triggers(true, &pads_with_real, &keys, VehicleSeat::Driver, 0.0, 0.0),
        (0.0, 1.0)
    );
    // one_pad=false with a real pad uses the real pad (0.0), avoiding false PreRelease stalls.
    assert_eq!(
        effective_base_triggers(false, &pads_with_real, &keys, VehicleSeat::Driver, 0.0, 0.0),
        (0.0, 0.0)
    );
    // one_pad=false with no real pad uses fallback_for_seat (W -> rt=1.0).
    assert_eq!(
        effective_base_triggers(false, &no_pads, &keys, VehicleSeat::Driver, 0.0, 0.0),
        (0.0, 1.0)
    );
}

#[test]
fn input_mode_priority_respects_f1_map_menu_wheel_gameplay() {
    assert_eq!(resolve_input_mode(true, true, true, true, true), InputMode::F1Menu);
    assert_eq!(resolve_input_mode(false, true, true, true, true), InputMode::Map);
    assert_eq!(resolve_input_mode(false, false, true, true, true), InputMode::Menu);
    assert_eq!(resolve_input_mode(false, false, false, true, true), InputMode::RadialWheel);
    assert_eq!(resolve_input_mode(false, false, false, false, true), InputMode::Gameplay);
    assert_eq!(resolve_input_mode(false, false, false, true, false), InputMode::Idle);

    assert_eq!(resolve_ui_mode(true, true, true, true), UiMode::None);
    assert_eq!(resolve_ui_mode(false, false, true, true), UiMode::None);
    assert_eq!(resolve_ui_mode(false, true, true, true), UiMode::Map);
    assert_eq!(resolve_ui_mode(false, true, false, true), UiMode::Menu);
    assert_eq!(resolve_ui_mode(false, true, false, false), UiMode::None);
}

#[test]
fn map_drag_threshold_distinguishes_click_vs_drag_and_mmb() {
    let mut ui = UiState::default();
    let ctx = |now_us| WheelStepCtx {
        now_us,
        ..Default::default()
    };
    let phys = |lmb, rmb, mmb, xb1, xb2| PhysMouseButtons {
        lmb,
        rmb,
        mmb,
        xb1,
        xb2,
    };
    let idle_phys = PhysMouseButtons::default();
    ui.sync_mode(UiMode::Map, false, false, false);

    // Short LMB click (<= 3 px motion < 4 px threshold) -> no drag, A pulse on release.
    ui.on_lmb_down(UiMode::Map, 100, 100, ctx(1_000));
    let (dx, dy, started) = ui.on_mouse_move(UiMode::Map, 102, 102);
    assert_eq!((dx, dy, started), (0, 0, false));
    assert!(!ui.is_map_dragging());
    let (during_press, _) = ui.step(UiMode::Map, ctx(5_000), phys(true, false, false, false, false));
    assert_eq!(during_press.buttons, 0);

    let ended = ui.on_lmb_up(UiMode::Map, ctx(10_000));
    assert!(!ended);
    let (after_click, _) = ui.step(UiMode::Map, ctx(20_000), idle_phys);
    assert_eq!(after_click.buttons, A);
    let (expired, _) = ui.step(
        UiMode::Map,
        WheelStepCtx {
            now_us: 25_000,
            pad_delivered_ts: 20_000,
            ..Default::default()
        },
        idle_phys,
    );
    assert_eq!(expired.buttons, 0);

    // LMB drag (>= 4 px threshold) -> starts drag, emits deltas, NO A pulse on release.
    ui.on_lmb_down(UiMode::Map, 200, 200, ctx(80_000));
    let (dx1, dy1, started1) = ui.on_mouse_move(UiMode::Map, 204, 200);
    assert_eq!((dx1, dy1, started1), (4, 0, true));
    assert!(ui.is_map_dragging());
    let (dx2, dy2, started2) = ui.on_mouse_move(UiMode::Map, 210, 205);
    assert_eq!((dx2, dy2, started2), (6, 5, false));
    let ended = ui.on_lmb_up(UiMode::Map, ctx(90_000));
    assert!(ended);
    assert!(!ui.is_map_dragging());
    let (after_drag, _) = ui.step(UiMode::Map, ctx(95_000), idle_phys);
    assert_eq!(after_drag.buttons, 0);

    // MMB short click -> X pulse; MMB drag -> drag deltas without X pulse.
    ui.on_mmb_down(UiMode::Map, 300, 300);
    let _ = ui.on_mouse_move(UiMode::Map, 301, 301);
    assert!(!ui.on_mmb_up(UiMode::Map, ctx(100_000)));
    let (mmb_click, _) = ui.step(UiMode::Map, ctx(110_000), idle_phys);
    assert_eq!(mmb_click.buttons, X);
    let _ = ui.step(
        UiMode::Map,
        WheelStepCtx {
            now_us: 120_000,
            pad_delivered_ts: 110_000,
            ..Default::default()
        },
        idle_phys,
    );

    ui.on_mmb_down(UiMode::Map, 300, 300);
    let (mdx, mdy, mstart) = ui.on_mouse_move(UiMode::Map, 300, 305);
    assert_eq!((mdx, mdy, mstart), (0, 5, true));
    assert!(ui.on_mmb_up(UiMode::Map, ctx(170_000)));
    let (mmb_drag_done, _) = ui.step(UiMode::Map, ctx(175_000), idle_phys);
    assert_eq!(mmb_drag_done.buttons, 0);
}

#[test]
fn menu_mouse_entry_swallow_clicks_tabs_and_wheel_handshake() {
    let mut ui = UiState::default();
    let ctx = |now_us, engine_ms, delivered| WheelStepCtx {
        now_us,
        engine_time_ms: Some(engine_ms),
        pad_delivered_ts: delivered,
        ..Default::default()
    };
    let phys = |lmb, rmb, mmb, xb1, xb2| PhysMouseButtons {
        lmb,
        rmb,
        mmb,
        xb1,
        xb2,
    };
    let idle_phys = PhysMouseButtons::default();

    // Entering Menu while LMB/RMB are already physically held swallows both until released.
    ui.sync_mode(UiMode::Menu, true, true, false);
    ui.on_lmb_down(UiMode::Menu, 10, 10, ctx(1_000, 10, 0));
    ui.on_rmb_down(UiMode::Menu, ctx(1_000, 10, 0));
    let (held_entry, _) = ui.step(UiMode::Menu, ctx(2_000, 10, 0), phys(true, true, false, false, false));
    assert_eq!(held_entry.buttons, 0);

    // Releasing clears entry swallow; fresh clicks trigger A / B / LB / RB.
    let _ = ui.on_lmb_up(UiMode::Menu, ctx(5_000, 10, 0));
    ui.on_rmb_up();
    ui.on_lmb_down(UiMode::Menu, 10, 10, ctx(10_000, 10, 0));
    let (a_pad, _) = ui.step(UiMode::Menu, ctx(20_000, 10, 0), phys(true, false, false, false, false));
    assert_eq!(a_pad.buttons, A);
    let _ = ui.on_lmb_up(UiMode::Menu, ctx(25_000, 10, 0));
    let (a_settled, _) = ui.step(UiMode::Menu, ctx(80_000, 30, 20_000), idle_phys);
    assert_eq!(a_settled.buttons, 0);

    ui.on_rmb_down(UiMode::Menu, ctx(90_000, 40, 80_000));
    ui.on_xbutton_down(UiMode::Menu, 1, ctx(90_000, 40, 80_000));
    ui.on_xbutton_down(UiMode::Menu, 2, ctx(90_000, 40, 80_000));
    let (btns, _) = ui.step(UiMode::Menu, ctx(100_000, 40, 80_000), phys(false, true, false, true, true));
    assert_eq!(btns.buttons, B | LEFT_SHOULDER | RIGHT_SHOULDER);
    ui.on_rmb_up();
    ui.on_xbutton_up(1);
    ui.on_xbutton_up(2);
    let _ = ui.step(UiMode::Menu, ctx(160_000, 60, 100_000), idle_phys);

    // Wheel scroll in Menu: 2 notches down with frozen pause engine_ms -> fast frame-consumed
    // stepping (Pulse -> >=12ms + delivered -> Gap -> Pulse -> Gap -> Idle).
    ui.queue_wheel(UiMode::Menu, -240, false);
    let (p1, _) = ui.step(UiMode::Menu, ctx(200_000, 100, 160_000), idle_phys);
    assert_eq!(p1.buttons, DOWN);
    // Too early (< 12 ms) -> stays held even if delivered.
    let (p1_early, _) = ui.step(UiMode::Menu, ctx(208_000, 100, 200_000), idle_phys);
    assert_eq!(p1_early.buttons, DOWN);
    // >= 12 ms elapsed, NOT yet delivered, < 80 ms fallback -> stays held.
    let (p1_undelivered, _) = ui.step(UiMode::Menu, ctx(220_000, 100, 160_000), idle_phys);
    assert_eq!(p1_undelivered.buttons, DOWN);
    // >= 12 ms AND delivered, even with frozen engine_ms -> advances to Gap(0).
    let (gap1, _) = ui.step(UiMode::Menu, ctx(222_000, 100, 200_000), idle_phys);
    assert_eq!(gap1.buttons, 0);
    // Gap also advances on >= 12 ms + delivered -> second DOWN pulse.
    let (p2, _) = ui.step(UiMode::Menu, ctx(238_000, 100, 222_000), idle_phys);
    assert_eq!(p2.buttons, DOWN);
    // Fallback timeout (>= 80 ms) still advances even without a fresh pad delivery timestamp.
    let (gap2, _) = ui.step(UiMode::Menu, ctx(320_000, 100, 222_000), idle_phys);
    assert_eq!(gap2.buttons, 0);
    let (idle, _) = ui.step(UiMode::Menu, ctx(340_000, 100, 320_000), idle_phys);
    assert_eq!(idle.buttons, 0);

    // Inverted scroll up in Map -> fallback LT (zoom out) when wheel hits trigger path.
    ui.sync_mode(UiMode::Map, false, false, false);
    ui.queue_wheel(UiMode::Map, 120, true);
    let (zoom_out, _) = ui.step(UiMode::Map, ctx(350_000, 100, 340_000), idle_phys);
    assert_eq!((zoom_out.left_trigger, zoom_out.right_trigger), (1.0, 0.0));
}

#[test]
fn ui_cursor_hover_seq_and_map_drag_step_tracking() {
    let mut ui = UiState::default();
    let ctx = WheelStepCtx {
        now_us: 10_000,
        engine_time_ms: Some(100),
        pad_delivered_ts: 0,
        ..Default::default()
    };
    ui.sync_mode(UiMode::Map, false, false, false);
    ui.on_lmb_down(UiMode::Map, 500, 400, ctx);

    // Below 4px threshold: no drag delta emitted, drag not started.
    let (dx0, dy0, started0, _) =
        ui.on_mouse_move_with_norm(UiMode::Map, 502, 401, [0.502, 0.501]);
    assert_eq!((dx0, dy0, started0), (0, 0, false));

    // Crossing 4px threshold emits full accumulated delta and anchor prev_norm from LMB down.
    let (dx1, dy1, started1, prev1) =
        ui.on_mouse_move_with_norm(UiMode::Map, 510, 408, [0.51, 0.51]);
    assert_eq!((dx1, dy1, started1), (10, 8, true));
    assert!((prev1[0] - 0.5).abs() < 1e-6 && (prev1[1] - 0.5).abs() < 1e-6);

    // Next drag segment anchors `prev_norm` at previous step's `lmb_last_norm`.
    let (dx2, dy2, started2, prev2) =
        ui.on_mouse_move_with_norm(UiMode::Map, 520, 412, [0.52, 0.515]);
    assert_eq!((dx2, dy2, started2), (10, 4, false));
    assert!((prev2[0] - 0.51).abs() < 1e-6 && (prev2[1] - 0.51).abs() < 1e-6);

    // Unclamped raw_ui_norm preserves drag deltas near/past window edge; flag toggles cleanly.
    let raw_oob = raw_ui_norm(-100, 900, Some((1000, 800)));
    assert!((raw_oob[0] - (-0.1)).abs() < 1e-6 && (raw_oob[1] - 1.125).abs() < 1e-6);
    set_map_mouse_cursor_active(true);
    assert!(map_mouse_cursor_active());
    set_map_mouse_cursor_active(false);
    assert!(!map_mouse_cursor_active());

    // Hover cursor sequence only triggers once per actual client XY move.
    let first = update_ui_cursor(200, 150, Some((1000, 600)), true);
    assert!((first[0] - 0.2).abs() < 1e-6 && (first[1] - 0.25).abs() < 1e-6);
    let hovered = take_menu_hover_cursor_seq_if_moved().expect("moved cursor");
    assert!((hovered[0] - 0.2).abs() < 1e-6 && (hovered[1] - 0.25).abs() < 1e-6);
    // Same coordinates again -> no duplicate hover emit.
    let _ = update_ui_cursor(200, 150, Some((1000, 600)), true);
    assert_eq!(take_menu_hover_cursor_seq_if_moved(), None);
    // Moving again -> emits new coordinates.
    let _ = update_ui_cursor(250, 300, Some((1000, 600)), true);
    let hovered2 = take_menu_hover_cursor_seq_if_moved().expect("moved cursor again");
    assert!((hovered2[0] - 0.25).abs() < 1e-6 && (hovered2[1] - 0.5).abs() < 1e-6);

    // Map zoom wheel accumulator swaps cleanly to zero.
    MAP_ZOOM_WHEEL_DELTA.store(240, Ordering::Relaxed);
    assert_eq!(take_map_zoom_wheel_delta(), 240);
    assert_eq!(take_map_zoom_wheel_delta(), 0);

    // MapDragStep take clears both step and integer pixel accumulators.
    *lock(&MAP_DRAG_STEP) = Some(MapDragStep {
        prev_norm: [0.5, 0.5],
        cur_norm: [0.55, 0.52],
        dx_px: 50,
        dy_px: 20,
    });
    let step = take_map_drag_step().expect("drag step");
    assert_eq!((step.dx_px, step.dy_px), (50, 20));
    assert!(take_map_drag_step().is_none());
}

#[test]
fn recapture_swallows_held_lmb_rmb_and_mmb_and_fallback_scales() {
    assert_eq!(swallow_on_capture(false, false, false, false), (false, false, false));
    assert_eq!(swallow_on_capture(true, false, false, false), (true, false, false));
    assert_eq!(swallow_on_capture(false, true, true, true), (true, true, true));

    let (lx, ly) = map_drag_stick_fallback(10, -20, 2.5, false);
    assert!(lx < 0.0 && ly < 0.0);
    let (lx_inv, ly_inv) = map_drag_stick_fallback(10, -20, 2.5, true);
    assert!((lx_inv + lx).abs() < 1e-6 && (ly_inv + ly).abs() < 1e-6);
}
