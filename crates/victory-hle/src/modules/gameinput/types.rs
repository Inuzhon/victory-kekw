use super::*;

/// A gamepad reading: triggers 0 to 1, sticks -1 to 1 (up positive).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PadState {
    pub(super) buttons: u32,
    pub(super) left_trigger: f32,
    pub(super) right_trigger: f32,
    pub(super) left_x: f32,
    pub(super) left_y: f32,
    pub(super) right_x: f32,
    pub(super) right_y: f32,
}

/// One key held down: scan code (0xE0xx when extended), character, key.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct KeyState {
    pub(super) scan_code: u32,
    pub(super) code_point: u32,
    pub(super) virtual_key: u8,
    pub(super) dead_key: bool,
}

/// GameInput v0: cumulative motion; scroll axes are not sampled.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct MouseState {
    pub(super) buttons: u32,
    pub(super) position_x: i64,
    pub(super) position_y: i64,
    pub(super) wheel_x: i64,
    pub(super) wheel_y: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PadOverlay {
    pub(super) pad: PadState,
    pub(super) lt_override: Option<f32>,
    pub(super) rt_override: Option<f32>,
    pub(super) seat: VehicleSeat,
    pub(super) vehicle_wheel: bool,
}

/// Mouse look for a title that reads only the gamepad: the captured mouse's
/// motion becomes the stand-in pad's right stick, its left and right buttons
/// the right and left triggers. Needs `VICTORY_MOUSE_CAPTURE=1`.
/// `VICTORY_MOUSE_STICK=0` turns it off; `VICTORY_MOUSE_SENS` is the stick
/// per pixel moved in one poll (default 0.06), `VICTORY_MOUSE_FLOOR` the
/// least push once the mouse moves, above the title's dead zone (default
/// 0.25); `VICTORY_MOUSE_INVERT_Y=1` inverts up and down.
pub(crate) struct LookConfig {
    pub(super) on: bool,
    pub(super) sens: f32,
    pub(super) floor: f32,
    pub(super) invert_y: bool,
}

#[derive(Default)]
pub(crate) struct MouseLook {
    pub(super) last: Option<(i64, i64)>,
    pub(super) x: f32,
    pub(super) y: f32,
}

#[repr(C)]
pub(crate) struct Table<const N: usize>(pub(crate) [*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

/// The input object; one per hub.
#[repr(C)]
pub struct Object {
    pub(super) vtable: &'static Table<30>,
    pub(super) hub: *const Hub,
}

#[repr(C)]
pub struct Device {
    pub(super) vtable: &'static Table<29>,
    pub(super) hub: *const Hub,
    pub(super) index: usize,
    pub(super) info: DeviceInfo,
    #[cfg(windows)]
    pub(super) trigger_info: DeviceInfo,
}

/// What a device says about itself. The title reads `id` (+0x20); the rest
/// follows the public layout and is zero where we have nothing to say.
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // read by title code
pub(crate) struct DeviceInfo {
    pub(super) size: u32,
    pub(super) vendor: u16,
    pub(super) product: u16,
    pub(super) revision: u16,
    pub(super) interface: u8,
    pub(super) collection: u8,
    pub(super) usage: [u16; 2],
    pub(super) versions: [u16; 8],
    pub(super) id: [u8; 32],
    pub(super) root_id: [u8; 32],
    pub(super) family: i32,
    pub(super) capabilities: u32,
    pub(super) supported_input: u32,
    pub(super) rumble_motors: u32,
    /// Counts and optional detail pointers.
    pub(super) rest: [u64; 26],
}

#[repr(C)]
pub struct Reading {
    pub(super) vtable: &'static Table<33>,
    pub(super) refs: AtomicU32,
    pub(super) device: *const Device,
    pub(super) sequence: u64,
    pub(super) timestamp: u64,
    pub(super) value: Value,
}

/// A counted reference to a reading.
pub(crate) struct Ref(pub(crate) NonNull<Reading>);

impl Ref {

}

#[derive(Clone, Copy)]
pub(crate) struct Registration {
    pub(super) token: u64,
    /// One device's address, or 0 for any.
    pub(super) device: usize,
    pub(super) kind: u32,
    pub(super) status: u32,
    pub(super) context: usize,
    pub(super) callback: DeviceCallback,
}

pub(crate) struct Event {
    pub(super) registration: Registration,
    pub(super) device: usize,
    pub(super) timestamp: u64,
    pub(super) current: u32,
    pub(super) previous: u32,
}

#[derive(Default)]
pub(crate) struct Slot {
    pub(super) connected: bool,
    pub(super) sequence: u64,
    pub(super) history: VecDeque<Ref>,
}

pub(crate) struct State {
    pub(super) slots: [Slot; DEVICES],
    pub(super) callbacks: Vec<Registration>,
    /// Asynchronous enumerations, delivered by the next poll.
    pub(super) pending: Vec<Event>,
    /// Device callbacks running now: token and thread.
    pub(super) running: Vec<(u64, ThreadId)>,
    pub(super) look: MouseLook,
    /// Host pads that have shown input. Some wireless receivers answer for a
    /// pad that is switched off with a success and an all-zero state: that is
    /// not a device the title can use, and counting it as one would take the
    /// keyboard's stand-in pad away.
    pub(super) shown_input: [bool; PADS],
}

pub struct Hub {
    pub(super) object: Object,
    pub(super) devices: [Device; DEVICES],
    /// Apart from the state: XInput can be slow, and the title reads
    /// readings every frame.
    pub(super) source: Mutex<Box<dyn Source>>,
    /// The title sees one pad ([`one_pad`]).
    pub(super) one_pad: bool,
    pub(super) state: Mutex<State>,
    /// A device callback returned.
    pub(super) returned: Condvar,
}

pub(crate) struct InputRouting {
    pub(super) one_pad: bool,
    pub(super) pads_only: bool,
    pub(super) menu_open: bool,
    pub(super) captured_buttons: u32,
}

// shortcut: trigger motors are dropped (XInput has none). The host API that
// drives them without a redistributable is Windows.Gaming.Input (WinRT
// `Gamepad.Vibration`), which needs WinRT bindings this crate lacks outside
// diagnostics builds; the title sends trigger levels in slot 0x50.
/// `GameInputBatteryState`: four rates and capacities, then the status.
#[repr(C)]
pub(crate) struct BatteryState {
    pub(super) charge_rate: f32,
    pub(super) max_charge_rate: f32,
    pub(super) remaining_capacity: f32,
    pub(super) full_charge_capacity: f32,
    pub(super) status: i32,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WheelState {
    pub(super) active: bool,
    pub(super) cursor_initialized: bool,
    pub(super) cx: f32,
    pub(super) cy: f32,
    pub(super) wheel_rem: i32,
    pub(super) scroll_steps: i32,
    pub(super) phase: WheelPhase,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RadialWheelOut {
    pub(super) right_x: f32,
    pub(super) right_y: f32,
    pub(super) lt_override: Option<f32>,
    pub(super) rt_override: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WheelStepCtx {
    pub(super) now_us: u64,
    pub(super) engine_time_ms: Option<u32>,
    pub(super) pad_delivered_ts: u64,
    pub(super) base_lt: f32,
    pub(super) base_rt: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MapDragStep {
    pub prev_norm: [f32; 2],
    pub cur_norm: [f32; 2],
    pub dx_px: i32,
    pub dy_px: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BtnPulse {
    pub(super) button: u32,
    pub(super) start_us: u64,
    pub(super) start_engine_ms: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PhysMouseButtons {
    pub(super) lmb: bool,
    pub(super) rmb: bool,
    pub(super) mmb: bool,
    pub(super) xb1: bool,
    pub(super) xb2: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct UiState {
    pub(super) mode: UiMode,
    pub(super) swallow_entry_lmb: bool,
    pub(super) swallow_entry_rmb: bool,
    pub(super) swallow_entry_mmb: bool,
    pub(super) lmb_down: bool,
    pub(super) lmb_origin: (i32, i32),
    pub(super) lmb_last: (i32, i32),
    pub(super) lmb_origin_norm: [f32; 2],
    pub(super) lmb_last_norm: [f32; 2],
    pub(super) lmb_dragged: bool,
    pub(super) mmb_down: bool,
    pub(super) mmb_origin: (i32, i32),
    pub(super) mmb_last: (i32, i32),
    pub(super) mmb_origin_norm: [f32; 2],
    pub(super) mmb_last_norm: [f32; 2],
    pub(super) mmb_dragged: bool,
    pub(super) rmb_down: bool,
    pub(super) xb1_down: bool,
    pub(super) xb2_down: bool,
    pub(super) pulses: Vec<BtnPulse>,
    pub(super) wheel_rem: i32,
    pub(super) wheel_steps: i32,
    pub(super) wheel_phase: UiWheelPhase,
}


#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum VehicleSeat {
    #[default]
    None,
    Driver,
    AircraftPilot,
    Passenger,
}

#[derive(PartialEq)]
pub(crate) enum Value {
    Mouse(MouseState),
    Pad(PadState),
    Keys(Vec<KeyState>),
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Controls {
    Auto,
    Keyboard,
    Gamepad,
    DualSense,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WheelPhase {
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UiMode {
    #[default]
    None,
    Menu,
    Map,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputMode {
    F1Menu,
    Map,
    Menu,
    RadialWheel,
    Gameplay,
    Idle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UiWheelPhase {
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


pub(crate) type DeviceCallback = extern "system" fn(u64, *mut c_void, *const Device, u64, u32, u32);

pub(crate) type This = *const Object;

pub(crate) type Out = *mut *const c_void;


/// The documented errors.
pub const DEVICE_DISCONNECTED: HRESULT = 0x838A_0001_u32 as i32;

pub const DEVICE_NOT_FOUND: HRESULT = 0x838A_0002_u32 as i32;

pub const READING_NOT_FOUND: HRESULT = 0x838A_0003_u32 as i32;

pub const REFERENCE_TOO_OLD: HRESULT = 0x838A_0004_u32 as i32;

pub(crate) const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;

/// Input kinds (bits) our devices have.
pub(crate) const KEYBOARD_KIND: u32 = 0x10;

pub(crate) const MOUSE_KIND: u32 = 0x20;

pub(crate) const GAMEPAD_KIND: u32 = 0x4_0000;

/// Device status of a connected device: connected, input enabled.
pub(crate) const STATUS_CONNECTED: u32 = 0x3;

pub(crate) const ASYNC_ENUMERATION: u32 = 1;

/// Gamepad buttons; the title maps each bit to one of its pad buttons.
pub(crate) const MENU: u32 = 0x1;

pub(crate) const VIEW: u32 = 0x2;

pub(crate) const A: u32 = 0x4;

pub(crate) const B: u32 = 0x8;

pub(crate) const X: u32 = 0x10;

pub(crate) const Y: u32 = 0x20;

pub(crate) const UP: u32 = 0x40;

pub(crate) const DOWN: u32 = 0x80;

pub(crate) const LEFT: u32 = 0x100;

pub(crate) const RIGHT: u32 = 0x200;

pub(crate) const LEFT_SHOULDER: u32 = 0x400;

pub(crate) const RIGHT_SHOULDER: u32 = 0x800;

pub(crate) const LEFT_STICK: u32 = 0x1000;

pub(crate) const RIGHT_STICK: u32 = 0x2000;

/// Devices: host pad slots, the keyboard's stand-in pad, the keyboard, and the mouse.
pub(crate) const PADS: usize = 4;

pub(crate) const FALLBACK: usize = PADS;

pub(crate) const KEYBOARD: usize = PADS + 1;

pub(crate) const MOUSE: usize = PADS + 2;

pub(crate) const DEVICES: usize = PADS + 3;

/// Readings kept per device for next/previous lookups.
pub(crate) const HISTORY: usize = 256;

pub(crate) const POLL: Duration = Duration::from_millis(8);

/// The keyboard's stand-in gamepad (key, button); README lists it.
/// Sticks: W/A/S/D left, I/J/K/L right; triggers Z and G. The letters are
/// where a US keyboard has them ([`pad_key`]): the same keys under the
/// fingers on every layout (Z/Q/S/D on AZERTY).
/// Extra keys append Space (A), Backspace (B), X (X), Shift (L3), Ctrl (R3).
pub(crate) const FALLBACK_BUTTONS: [(u8, u32); 21] = [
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
pub(crate) const LETTER_POSITIONS: [(u32, u8); 19] = [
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

const _: () = assert!(size_of::<KeyState>() == 12 && size_of::<PadState>() == 28);

const _: () = assert!(size_of::<MouseState>() == 40);

const _: () = assert!(std::mem::offset_of!(DeviceInfo, id) == 0x20);

/// Native mouse capture & radian-hook shared state (`#[cfg(windows)]` + tests).
pub(crate) const DEFAULT_MOUSE_SENS: f32 = 0.0015;

pub(crate) const MIN_MOUSE_SENS: f32 = 0.00005;

pub(crate) const MAX_MOUSE_SENS: f32 = 0.05;

pub(crate) const DEFAULT_WHEEL_SENS: f32 = 0.008;

pub(crate) const MIN_WHEEL_SENS: f32 = 0.0005;

pub(crate) const MAX_WHEEL_SENS: f32 = 0.1;

pub(crate) const DEFAULT_MAP_DRAG_SENS: f32 = 2.5;

pub(crate) const MIN_MAP_DRAG_SENS: f32 = 0.05;

pub(crate) const MAX_MAP_DRAG_SENS: f32 = 50.0;

pub(crate) const MAP_DRAG_THRESHOLD_SQ: i32 = 16; // 4 px drag deadzone

pub(crate) const WHEEL_DEADZONE: f32 = 0.28;

pub(crate) const WHEEL_MIN_DEFLECTION: f32 = 0.90;

pub(crate) const WHEEL_MIN_PHASE_US: u64 = 45_000;

pub(crate) const WHEEL_STALL_CAP_US: u64 = 500_000;

pub(crate) const UI_PHASE_MIN_US: u64 = 12_000;

pub(crate) const UI_PHASE_FALLBACK_US: u64 = 80_000;

pub(crate) const HALF_F32_BITS: u32 = 0x3f00_0000;


pub(crate) static LOOK: LazyLock<LookConfig> = LazyLock::new(|| {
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

pub(crate) static START: LazyLock<Instant> = LazyLock::new(Instant::now);

pub(crate) static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

pub(crate) static INPUT: Table<30> = Table([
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

pub(crate) static DEVICE: Table<29> = Table([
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

pub(crate) static READING: Table<33> = Table([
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

pub(crate) static MENU_MOUSE_ON: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_MENU_MOUSE").is_none_or(|v| v != "0"));

pub(crate) static MOUSE_INVERT_Y: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_MOUSE_INVERT_Y").is_some_and(|v| v == "1"));

pub(crate) static WHEEL_SCROLL_INVERT: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_WHEEL_SCROLL_INVERT").is_some_and(|v| v == "1"));

pub(crate) static MAP_DRAG_INVERT: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_MAP_DRAG_INVERT").is_some_and(|v| v == "1"));

pub(crate) static MOUSE_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_MOUSE_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_MOUSE_SENS)
        .clamp(MIN_MOUSE_SENS, MAX_MOUSE_SENS);
    AtomicU32::new(sens.to_bits())
});

pub(crate) static WHEEL_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_WHEEL_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_WHEEL_SENS)
        .clamp(MIN_WHEEL_SENS, MAX_WHEEL_SENS);
    AtomicU32::new(sens.to_bits())
});

pub(crate) static MAP_DRAG_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_MAP_DRAG_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_MAP_DRAG_SENS)
        .clamp(MIN_MAP_DRAG_SENS, MAX_MAP_DRAG_SENS);
    AtomicU32::new(sens.to_bits())
});

pub(crate) static WHEEL_STATE: Mutex<WheelState> = Mutex::new(WheelState {
    active: false,
    cursor_initialized: false,
    cx: 0.0,
    cy: 0.0,
    wheel_rem: 0,
    scroll_steps: 0,
    phase: WheelPhase::Idle,
});

pub(crate) static PAD_DELIVERED_TS: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
pub(crate) static WAS_MENU_OPEN: AtomicBool = AtomicBool::new(false);

pub(crate) static USER_WANT_CAPTURE: AtomicBool = AtomicBool::new(true);

// Zero while released, otherwise the HWND that receives WM_INPUT and owns the cursor clip.
pub(crate) static CAPTURE_WINDOW: AtomicUsize = AtomicUsize::new(0);

#[cfg(windows)]
pub(crate) static CAPTURE_TRANSITION: Mutex<()> = Mutex::new(());

pub(crate) static SWALLOW_LMB: AtomicBool = AtomicBool::new(false);

pub(crate) static SWALLOW_RMB: AtomicBool = AtomicBool::new(false);

pub(crate) static SWALLOW_MMB: AtomicBool = AtomicBool::new(false);

pub(crate) static RAW_DX: AtomicI32 = AtomicI32::new(0);

pub(crate) static RAW_DY: AtomicI32 = AtomicI32::new(0);

pub(crate) static MAP_DRAG_DX: AtomicI32 = AtomicI32::new(0);

pub(crate) static MAP_DRAG_DY: AtomicI32 = AtomicI32::new(0);

pub(crate) static MAP_DRAG_STEP: Mutex<Option<MapDragStep>> = Mutex::new(None);

pub(crate) static MAP_ZOOM_WHEEL_DELTA: AtomicI32 = AtomicI32::new(0);

pub(crate) static MAP_MOUSE_CURSOR_ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) static UI_CURSOR_NX_BITS: AtomicU32 = AtomicU32::new(HALF_F32_BITS);

pub(crate) static UI_CURSOR_NY_BITS: AtomicU32 = AtomicU32::new(HALF_F32_BITS);

pub(crate) static LAST_CLIENT_XY: Mutex<Option<(i32, i32)>> = Mutex::new(None);

pub(crate) static MENU_HOVER_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) static MENU_HOVER_CONSUMED_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) static MAP_CURSOR_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) static MAP_CURSOR_CONSUMED_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) static BLEND_LATCH: Mutex<(usize, u64, i32, i32)> = Mutex::new((0, 0, 0, 0));

pub(crate) static UI_STATE: Mutex<UiState> = Mutex::new(UiState {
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
