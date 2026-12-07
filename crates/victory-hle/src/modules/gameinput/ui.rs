#![allow(dead_code)] // read by the mouse hook, whose callers may be feature-gated

use super::*;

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

pub(crate) fn clear_map_inputs() {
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

pub(crate) fn overlay_mouse_mapping(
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

pub(crate) fn ui_phase_ready(start_us: u64, ctx: WheelStepCtx) -> bool {
    let elapsed_us = ctx.now_us.saturating_sub(start_us);
    if elapsed_us >= UI_PHASE_FALLBACK_US {
        return true;
    }
    elapsed_us >= UI_PHASE_MIN_US && ctx.pad_delivered_ts >= start_us
}

pub(crate) fn phase_ready(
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

pub(crate) fn trigger_override(rt: bool, value: f32) -> (Option<f32>, Option<f32>) {
    if rt {
        (None, Some(value))
    } else {
        (Some(value), None)
    }
}

pub(crate) fn step_radial_wheel(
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

pub(crate) fn queue_wheel_scroll(ws: &mut WheelState, delta: i16, invert: bool) {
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

pub(crate) fn take_mouse_delta_at(block_addr: usize, now_us: u64) -> (i32, i32) {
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
pub(crate) fn register_raw_mouse(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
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
pub(crate) fn notify_window_cursor(hwnd: windows_sys::Win32::Foundation::HWND) {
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
    if mouse_captured_by(hwnd) && super::super::lifecycle::foreground_title_window(hwnd) {
        clip_to_client(hwnd);
    }
}

#[cfg(windows)]
pub(crate) fn clip_to_client(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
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
pub(crate) fn current_ui_mode() -> UiMode {
    let f1_open = victory_gpu::SETTINGS_MENU_OPEN.load(Ordering::Relaxed);
    resolve_ui_mode(
        f1_open,
        menu_mouse_enabled(),
        crate::mousehook::is_map_active(),
        crate::mousehook::is_menu_or_paused(),
    )
}

#[cfg(windows)]
pub(crate) fn ui_step_ctx() -> WheelStepCtx {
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
        && super::super::lifecycle::foreground_title_window(hwnd);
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
    if !native_mouse_enabled() || !super::super::lifecycle::foreground_title_window(hwnd) {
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
