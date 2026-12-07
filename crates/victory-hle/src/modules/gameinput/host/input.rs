use super::*;

/// Asking XInput about an empty slot is slow; look again this often.
pub(crate) const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);

pub(crate) type GetState = unsafe extern "system" fn(u32, *mut XINPUT_STATE) -> u32;
pub(crate) type SetState = unsafe extern "system" fn(u32, *const XINPUT_VIBRATION) -> u32;

pub(crate) fn gameinput_shim() -> Option<(GetState, SetState)> {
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

pub(crate) const BUTTONS: [(u16, u32); 14] = [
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

pub(crate) fn game_buttons(bits: u16) -> u32 {
    BUTTONS.iter().filter(|(host, _)| bits & host != 0)
        .fold(0, |all, (_, bit)| all | bit)
}

pub(crate) fn captured_game_buttons() -> u32 {
    match victory_mods::input::captured_pad_buttons() {
        0 => 0,
        bits => game_buttons(bits),
    }
}

pub(crate) fn add_mod_pad(reading: &mut VictoryInputV1, pad: &PadState) {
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
pub(crate) struct ModInput {
    pub(crate) visible: VictoryInputV1,
    pub(crate) held_at_focus: VictoryInputV1,
    pub(crate) suspended: bool,
}

impl ModInput {
pub(crate) fn suspend(&mut self) {
        self.visible = VictoryInputV1::default();
        self.suspended = true;
    }

pub(crate) fn sample(&mut self, raw: VictoryInputV1) {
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

pub(crate) static MOD_INPUT: LazyLock<Mutex<ModInput>> = LazyLock::new(Mutex::default);

pub(crate) fn mod_input_focused() -> bool {
    let (open, pending) = victory_gpu::settings_pad_capture();
    // SAFETY: this just queries the current foreground window.
    let foreground = unsafe { GetForegroundWindow() };
    !open && !pending && super::super::super::lifecycle::foreground_title_window(foreground)
}

pub(crate) fn read_mod_input() -> VictoryInputV1 {
    let focused = mod_input_focused();
    let mut input = lock(&MOD_INPUT);
    if !focused {
        input.suspend();
    }
    input.visible
}

pub(crate) fn suspend_mod_input() {
    if victory_mods::active() {
        lock(&MOD_INPUT).suspend();
    }
}

/// Raw values, no dead zone: titles apply their own.
pub(crate) fn convert(pad: &XINPUT_GAMEPAD) -> PadState {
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
pub(crate) fn pad_active(pad: PadState) -> bool {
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
pub(crate) struct PadActivity {
    pub(crate) last_reset: Option<Instant>,
}

impl PadActivity {
    /// Checks all physical pads once per poll, then returns slot zero
    /// with the scripted keys it would get anyway.
pub(crate) fn first_pad(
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

pub(crate) fn reset_idle_timers() {
    // SAFETY: supported flags combined without ES_CONTINUOUS, so this
    // only restarts the current display and system idle timers.
    unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
}

#[derive(Default)]
pub(crate) struct Host {
    pub(crate) empty_until: [Option<Instant>; PADS],
    pub(crate) shim_slots: [bool; PADS],
    pub(crate) mouse: MouseState,
    pub(crate) menu_pad: menu_pad::MenuPad,
    /// The input snapshot for this poll and the HID connection owning each slot.
    pub(crate) pads: [Option<PadState>; PADS],
    /// Physical buttons and sticks for Lua, before settings, replay, or keyboard bindings.
    pub(crate) mod_pads: VictoryInputV1,
    pub(crate) hid_slots: [Option<u64>; PADS],
    pub(crate) pad_activity: PadActivity,
}
