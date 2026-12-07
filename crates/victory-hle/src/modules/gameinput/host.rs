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
