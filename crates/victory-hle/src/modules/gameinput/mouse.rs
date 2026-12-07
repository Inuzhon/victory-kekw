#![allow(dead_code)] // read by the mouse hook, whose callers may be feature-gated

use super::*;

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

pub(crate) fn resolve_input_mode(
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

pub(crate) fn resolve_ui_mode(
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

pub(crate) fn should_capture_mouse(enabled: bool, user_wants: bool, focused: bool, in_menu: bool) -> bool {
    enabled && user_wants && focused && !in_menu
}

pub(crate) fn swallow_on_capture(
    swallow_lmb_arg: bool,
    lmb_down: bool,
    rmb_down: bool,
    mmb_down: bool,
) -> (bool, bool, bool) {
    (swallow_lmb_arg || lmb_down, rmb_down, mmb_down)
}

pub(crate) fn map_drag_stick_fallback(dx: i32, dy: i32, sens: f32, invert: bool) -> (f32, f32) {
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
pub(crate) fn native_mouse_for(mode: Controls, mnk: bool, native_requested: bool) -> bool {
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

pub(crate) fn raw_ui_norm(x: i32, y: i32, client_size: Option<(i32, i32)>) -> [f32; 2] {
    if let Some((w, h)) = client_size
        && w > 0
        && h > 0
    {
        [x as f32 / w as f32, y as f32 / h as f32]
    } else {
        ui_cursor_norm()
    }
}

pub(crate) fn update_ui_cursor(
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

pub(crate) fn take_menu_hover_cursor_seq_if_moved() -> Option<[f32; 2]> {
    let seq = MENU_HOVER_SEQ.load(Ordering::Acquire);
    let consumed = MENU_HOVER_CONSUMED_SEQ.load(Ordering::Relaxed);
    if seq == consumed {
        return None;
    }
    MENU_HOVER_CONSUMED_SEQ.store(seq, Ordering::Release);
    Some(ui_cursor_norm())
}


impl MouseLook {
pub(super) fn pad(&mut self, mouse: Option<MouseState>, config: &LookConfig) -> PadState {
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


impl InputRouting {
// Apply capture after merging real, emulated and mouse input. F1 already saw the raw pad.
pub(super) fn gamepad(&self, mut pad: PadState) -> Value {
    pad.buttons &= !self.captured_buttons;
    Value::Pad(pad)
}
}


impl UiState {
pub(super) fn reset(&mut self) {
    *self = Self::default();
}

pub(super) fn is_map_dragging(&self) -> bool {
    self.mode == UiMode::Map && (self.lmb_dragged || self.mmb_dragged)
}

pub(super) fn is_map_button_held(&self) -> bool {
    self.mode == UiMode::Map && (self.lmb_down || self.mmb_down)
}

pub(super) fn sync_mode(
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

pub(super) fn push_pulse(&mut self, button: u32, ctx: WheelStepCtx) {
    self.pulses.retain(|p| p.button != button);
    self.pulses.push(BtnPulse {
        button,
        start_us: ctx.now_us,
        start_engine_ms: ctx.engine_time_ms,
    });
}

pub(super) fn on_lmb_down_norm(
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
pub(super) fn on_lmb_down(&mut self, mode: UiMode, x: i32, y: i32, ctx: WheelStepCtx) {
    self.on_lmb_down_norm(mode, x, y, [0.5, 0.5], ctx);
}

pub(super) fn on_mouse_move_with_norm(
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
pub(super) fn on_mouse_move(&mut self, mode: UiMode, x: i32, y: i32) -> (i32, i32, bool) {
    let (dx, dy, started, _) =
        self.on_mouse_move_with_norm(mode, x, y, [0.5, 0.5]);
    (dx, dy, started)
}

pub(super) fn on_lmb_up(&mut self, mode: UiMode, ctx: WheelStepCtx) -> bool {
    self.swallow_entry_lmb = false;
    let was_down = std::mem::replace(&mut self.lmb_down, false);
    let was_dragged = std::mem::replace(&mut self.lmb_dragged, false);
    if mode == UiMode::Map && was_down && !was_dragged {
        self.push_pulse(A, ctx);
    }
    was_dragged && !self.mmb_dragged
}

pub(super) fn on_mmb_down_norm(&mut self, mode: UiMode, x: i32, y: i32, norm: [f32; 2]) {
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
pub(super) fn on_mmb_down(&mut self, mode: UiMode, x: i32, y: i32) {
    self.on_mmb_down_norm(mode, x, y, [0.5, 0.5]);
}

pub(super) fn on_mmb_up(&mut self, mode: UiMode, ctx: WheelStepCtx) -> bool {
    self.swallow_entry_mmb = false;
    let was_down = std::mem::replace(&mut self.mmb_down, false);
    let was_dragged = std::mem::replace(&mut self.mmb_dragged, false);
    if mode == UiMode::Map && was_down && !was_dragged {
        self.push_pulse(X, ctx);
    }
    was_dragged && !self.lmb_dragged
}

pub(super) fn on_rmb_down(&mut self, mode: UiMode, ctx: WheelStepCtx) {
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

pub(super) fn on_rmb_up(&mut self) {
    self.swallow_entry_rmb = false;
    self.rmb_down = false;
}

pub(super) fn on_xbutton_down(&mut self, mode: UiMode, button: u16, ctx: WheelStepCtx) {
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

pub(super) fn on_xbutton_up(&mut self, button: u16) {
    match button {
        1 => self.xb1_down = false,
        2 => self.xb2_down = false,
        _ => {}
    }
}

pub(super) fn queue_wheel(&mut self, mode: UiMode, delta: i16, invert: bool) {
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

pub(super) fn step(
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
