use super::*;

/// Returns `true` when the native 1:1 `MapCam::AddTargetDelta` drag hook is installed.
pub fn map_drag_hook_active() -> bool {
    MAP_DRAG_HOOK_ACTIVE.load(Ordering::Relaxed)
}

/// Returns `true` when the native cursor-pivot `MapCam::ZoomStepWithPivot` hook is active.
pub fn map_zoom_hook_active() -> bool {
    MAP_ZOOM_HOOK_ACTIVE.load(Ordering::Relaxed)
}

/// Converts client-pixel drag `(dx_px, dy_px)` into world XY target delta
/// `[dx_world, dy_world]` for `MapCam::AddTargetDelta`, rotated by `heading_deg`
/// and scaled inversely by `zoom` (`[MapCam + 0x314]`).
pub(crate) fn map_drag_world_delta(
    dx_px: i32,
    dy_px: i32,
    heading_deg: f32,
    zoom: f32,
    sens: f32,
    invert: bool,
) -> [f32; 2] {
    if dx_px == 0 && dy_px == 0 {
        return [0.0, 0.0];
    }
    let sign = if invert { -1.0 } else { 1.0 };
    let u = -(dx_px as f32) * sign;
    let v = (dy_px as f32) * sign;
    let safe_zoom = if zoom.is_finite() && zoom > 0.05 {
        zoom
    } else {
        1.0
    };
    let scale = sens / safe_zoom;
    let rad = if heading_deg.is_finite() {
        heading_deg.to_radians()
    } else {
        0.0
    };
    let (sin_h, cos_h) = rad.sin_cos();
    [(u * cos_h + v * sin_h) * scale, (v * cos_h - u * sin_h) * scale]
}

pub(crate) fn clamp_drag_ray_pair(prev_norm: [f32; 2], cur_norm: [f32; 2]) -> ([f32; 2], [f32; 2]) {
    let in_safe_viewport = |p: [f32; 2]| {
        (0.02..=0.98).contains(&p[0]) && (0.12..=0.98).contains(&p[1])
    };
    if in_safe_viewport(prev_norm) && in_safe_viewport(cur_norm) {
        return (prev_norm, cur_norm);
    }
    let dnx = (cur_norm[0] - prev_norm[0]).clamp(-0.8, 0.8);
    let dny = (cur_norm[1] - prev_norm[1]).clamp(-0.7, 0.7);
    (
        [0.5 - 0.5 * dnx, 0.5 - 0.5 * dny],
        [0.5 + 0.5 * dnx, 0.5 + 0.5 * dny],
    )
}

pub(crate) unsafe fn raycast_map_drag_world_delta(
    base: usize,
    map_cam: u64,
    prev_norm: [f32; 2],
    cur_norm: [f32; 2],
    sens: f32,
    invert: bool,
) -> Option<[f32; 2]> {
    if !MAP_RAYCAST_OK.load(Ordering::Relaxed)
        || prev_norm == cur_norm
        || !prev_norm[0].is_finite()
        || !prev_norm[1].is_finite()
        || !cur_norm[0].is_finite()
        || !cur_norm[1].is_finite()
    {
        return None;
    }
    // SAFETY: `map_cam` is a live aligned `MapCam*` validated by `ptr_ok`, and
    // `MAP_SCREEN_NORM_TO_WORLD` prologue matched at hook install.
    unsafe {
        let vp_ctx = ((map_cam + 0x1c0) as *const u64).read_unaligned();
        if !ptr_ok(vp_ctx) {
            return None;
        }
        let z_plane = ((map_cam + 0x308) as *const f32).read_unaligned();
        if !z_plane.is_finite() {
            return None;
        }
        type NormToWorldFn =
            unsafe extern "C" fn(u64, *const [f32; 4], f32, *mut [f32; 4]) -> u8;
        let to_world: NormToWorldFn =
            std::mem::transmute(base + MAP_SCREEN_NORM_TO_WORLD);
        let (safe_prev, safe_cur) = clamp_drag_ray_pair(prev_norm, cur_norm);
        let a = AlignedVec4([safe_prev[0], safe_prev[1], 0.0, 0.0]);
        let b = AlignedVec4([safe_cur[0], safe_cur[1], 0.0, 0.0]);
        let mut wa = AlignedVec4([f32::NAN; 4]);
        let mut wb = AlignedVec4([f32::NAN; 4]);
        if to_world(vp_ctx, &a.0, z_plane, &mut wa.0) == 0
            || to_world(vp_ctx, &b.0, z_plane, &mut wb.0) == 0
        {
            return None;
        }
        let sign = if invert { -1.0 } else { 1.0 };
        let user_mul = (sens / 2.5) * sign;
        let dx = (wa.0[0] - wb.0[0]) * user_mul;
        let dy = (wa.0[1] - wb.0[1]) * user_mul;
        if !dx.is_finite()
            || !dy.is_finite()
            || (dx == 0.0 && dy == 0.0)
            || dx.hypot(dy) > 8_000.0
        {
            return None;
        }
        Some([dx, dy])
    }
}

pub(crate) unsafe fn ensure_map_cursor_ready(base: usize, handler: u64) {
    if !MAP_HELPERS_OK.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: `handler` is a validated live `MapInputHandler*` on the map update thread,
    // and helper prologues were validated at install time. Initializes the cursor only when
    // inactive (`+0x159 == 0`), matching `MapInputHandler::OnInputEvent` (`0x1423237a6`),
    // without touching `MapCam + 0x3cc` (`m_bInteriorMode`).
    unsafe {
        if ((handler + 0x159) as *const u8).read() == 0 {
            type InitCursorFn = unsafe extern "C" fn(u64);
            type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
            let init_cursor: InitCursorFn = std::mem::transmute(base + MAP_INIT_CURSOR);
            let set_active: SetCursorActiveFn =
                std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
            init_cursor(handler);
            set_active(handler, 1);
        }
    }
}

pub(crate) unsafe fn cancel_map_pan_lerp(map_cam: u64) {
    // SAFETY: `map_cam` is a validated live `MapCam*` on the map update thread.
    unsafe {
        if ((map_cam + 0x350) as *const u32).read_unaligned() != 0 {
            ((map_cam + 0x350) as *mut u32).write_unaligned(0);
            ((map_cam + 0x478) as *mut u32).write_unaligned(0);
        }
    }
}

pub(crate) unsafe fn notify_map_pan_or_zoom(base: usize, handler: u64) {
    if !MAP_HELPERS_OK.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: `handler` and optional `MAP_MGR` are pointer-validated before calling.
    unsafe {
        let map_mgr = ((base + MAP_MGR) as *const u64).read_unaligned();
        if ptr_ok(map_mgr) {
            type ResetIdleFn = unsafe extern "C" fn(u64);
            let reset_idle: ResetIdleFn = std::mem::transmute(base + MAP_MGR_RESET_IDLE);
            reset_idle(map_mgr);
        }
        type MarkPannedFn = unsafe extern "C" fn(u64, u8);
        let mark_panned: MarkPannedFn = std::mem::transmute(base + MAP_MARK_PANNED);
        mark_panned(handler, 1);
    }
}

pub(crate) unsafe fn is_map_handler_bound(base: usize, handler: u64) -> bool {
    if base == 0 || !ptr_ok(handler) {
        return false;
    }
    // SAFETY: `handler` is pointer-validated; matches vtable `0x1461bae50`,
    // root uiBehavior active byte (`+0x3c != 0`), and live input binding (`+0x48 != 0`).
    unsafe {
        if (handler as *const u64).read_unaligned() != (base + MAP_INPUT_HANDLER_VTABLE) as u64 {
            return false;
        }
        if ((handler + 0x3c) as *const u8).read() == 0 {
            return false;
        }
        ptr_ok(((handler + 0x48) as *const u64).read_unaligned())
    }
}

pub(crate) unsafe extern "C" fn map_update_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let regs = unsafe { &*regs };
    let base = BASE.load(Ordering::Acquire);
    let handler = regs.rcx;
    if base == 0 || !ptr_ok(handler) {
        return;
    }
    // SAFETY: `handler` is pointer-validated; verifies vtable + active uiBehavior binding.
    unsafe {
        if (handler as *const u64).read_unaligned() != (base + MAP_INPUT_HANDLER_VTABLE) as u64 {
            return;
        }
        if is_map_handler_bound(base, handler) {
            LIVE_MAP_HANDLER.store(handler as usize, Ordering::Release);
            LAST_MAP_UPDATE_US.store(gameinput::monotonic_us(), Ordering::Release);
        } else if LIVE_MAP_HANDLER.load(Ordering::Relaxed) == handler as usize {
            LIVE_MAP_HANDLER.store(0, Ordering::Release);
            LIVE_MAP_CAM.store(0, Ordering::Release);
            LAST_MAP_UPDATE_US.store(0, Ordering::Release);
            gameinput::set_map_mouse_cursor_active(false);
        }
    }
}

pub(crate) unsafe extern "C" fn map_bind_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let regs = unsafe { &*regs };
    let base = BASE.load(Ordering::Acquire);
    let handler = regs.rcx;
    if base == 0 || !ptr_ok(handler) {
        return;
    }
    // SAFETY: `handler` is pointer-validated; verifies vtable + live input binding.
    unsafe {
        if (handler as *const u64).read_unaligned() != (base + MAP_INPUT_HANDLER_VTABLE) as u64
            || !is_map_handler_bound(base, handler)
        {
            return;
        }
        LIVE_MAP_HANDLER.store(handler as usize, Ordering::Release);
        LAST_MAP_UPDATE_US.store(gameinput::monotonic_us(), Ordering::Release);
        if let Some(cam) = widget_from_holder(((handler + 0x30) as *const u64).read_unaligned())
            && (cam & 0x0f) == 0
        {
            LIVE_MAP_CAM.store(cam as usize, Ordering::Release);
        }
    }
}

pub(crate) unsafe extern "C" fn map_unbind_or_dtor_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let handler = unsafe { (*regs).rcx as usize };
    if handler != 0 && LIVE_MAP_HANDLER.load(Ordering::Acquire) == handler {
        LIVE_MAP_HANDLER.store(0, Ordering::Release);
        LIVE_MAP_CAM.store(0, Ordering::Release);
        LAST_MAP_UPDATE_US.store(0, Ordering::Release);
        gameinput::set_map_mouse_cursor_active(false);
    }
}

pub(crate) unsafe extern "C" fn map_center_cursor_before(regs: *mut Regs) {
    if victory_gpu::SETTINGS_MENU_OPEN.load(Ordering::Relaxed)
        || !gameinput::menu_mouse_enabled()
        || !gameinput::map_mouse_cursor_active()
    {
        return;
    }
    // SAFETY: `callhook`'s saved volatile registers at `call MAP_SET_CURSOR_NORM` (`0x142323392`).
    let regs = unsafe { &*regs };
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !ptr_ok(regs.rcx) || !ptr_ok(regs.rdx) {
        return;
    }
    let norm = gameinput::ui_cursor_norm();
    // SAFETY: `regs.rdx` points to `[rsp + 0xf0]` `[f32; 4]` cursor buffer; preserves `rcx + 0x159`.
    unsafe {
        (regs.rdx as *mut [f32; 2]).write_unaligned(norm);
        if MAP_HELPERS_OK.load(Ordering::Relaxed) && ((regs.rcx + 0x159) as *const u8).read() == 0 {
            type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
            let set_active: SetCursorActiveFn = std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
            set_active(regs.rcx, 1);
        }
    }
}

pub(crate) unsafe extern "C" fn map_get_cam_before(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers and stack return slot.
    let regs = unsafe { &mut *regs };
    let after = MAP_CAM_AFTER.load(Ordering::Relaxed);
    if after == 0 {
        return;
    }
    MAP_CAM_CALLS.with(|c| c.borrow_mut().push(regs.ret));
    regs.ret = after as u64;
}

pub(crate) unsafe extern "C" fn map_cam_returned(rax: u64, slot: *mut u64) {
    let Some(ret) = MAP_CAM_CALLS.with(|c| c.borrow_mut().pop()) else {
        std::process::abort();
    };
    // SAFETY: `after_code`'s return-address slot on the stack.
    unsafe { *slot = ret };

    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !ptr_ok(rax) || (rax & 0x0f) != 0 {
        let _ = gameinput::take_map_drag_step();
        let _ = gameinput::take_map_zoom_wheel_delta();
        return;
    }
    LIVE_MAP_CAM.store(rax as usize, Ordering::Release);
    let handler = LIVE_MAP_HANDLER.load(Ordering::Acquire) as u64;
    // SAFETY: `handler` and `rax` are pointer-validated before inspecting map state.
    if !unsafe { is_map_active_at(base, handler, rax, true) } {
        let _ = gameinput::take_map_drag_step();
        let _ = gameinput::take_map_zoom_wheel_delta();
        return;
    }
    LAST_MAP_UPDATE_US.store(gameinput::monotonic_us(), Ordering::Release);
    if !LOGGED_MAP_ACTIVE.swap(true, Ordering::Relaxed) {
        tracing::info!(
            handler = format_args!("{handler:#x}"),
            map_cam = format_args!("{rax:#x}"),
            "live interactive map captured"
        );
    }

    // Hold queued drag/wheel inputs during active opening transition without discarding them.
    // SAFETY: `rax` is a validated live `MapCam*`.
    if unsafe { ((rax + 0x450) as *const u32).read_unaligned() } != 0 {
        return;
    }

    let drag_step = gameinput::take_map_drag_step();
    let wheel_delta = gameinput::take_map_zoom_wheel_delta();
    let _ = gameinput::take_map_cursor_if_moved();
    let mouse_cursor = gameinput::map_mouse_cursor_active();

    if !mouse_cursor && drag_step.is_none() && wheel_delta == 0 {
        return;
    }

    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `handler` and `rax` (`MapCam*`) are validated on this frame, and all
        // helper/hook prologues passed verification in `install`.
        unsafe {
            if MAP_HELPERS_OK.load(Ordering::Relaxed) && mouse_cursor {
                ensure_map_cursor_ready(base, handler);
                // Keep `MapCam + 0x48b` non-zero while mouse cursor mode is active so
                // `0x1422da940` never sticky-locks `[MapCam + 0x474]` past `snap_radius`
                // (`0x142324ec6`) or pulls the camera toward a hovered blip (`0x1422c7a29`).
                ((rax + 0x48b) as *mut u8).write(2);
                let norm_xy = gameinput::ui_cursor_norm();
                type SetCursorNormFn = unsafe extern "C" fn(u64, *const [f32; 2]);
                type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
                let set_norm: SetCursorNormFn = std::mem::transmute(base + MAP_SET_CURSOR_NORM);
                let set_active: SetCursorActiveFn =
                    std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
                set_norm(handler, &norm_xy);
                set_active(handler, 1);
            }

            if let Some(drag) = drag_step {
                ensure_map_cursor_ready(base, handler);
                cancel_map_pan_lerp(rax);
                let sens = gameinput::map_drag_sensitivity();
                let invert = gameinput::map_drag_invert();
                let world_delta = raycast_map_drag_world_delta(
                    base,
                    rax,
                    drag.prev_norm,
                    drag.cur_norm,
                    sens,
                    invert,
                )
                .unwrap_or_else(|| {
                    let heading = ((rax + 0x238) as *const f32).read_unaligned();
                    let zoom = ((rax + 0x314) as *const f32).read_unaligned();
                    map_drag_world_delta(drag.dx_px, drag.dy_px, heading, zoom, sens, invert)
                });
                if world_delta[0].is_finite()
                    && world_delta[1].is_finite()
                    && (world_delta[0] != 0.0 || world_delta[1] != 0.0)
                {
                    let delta = AlignedVec4([world_delta[0], world_delta[1], 0.0, 0.0]);
                    type AddTargetDeltaFn = unsafe extern "C" fn(u64, *const [f32; 4]) -> u8;
                    let add_delta: AddTargetDeltaFn =
                        std::mem::transmute(base + MAP_ADD_TARGET_DELTA);
                    let _ = add_delta(rax, &delta.0);
                    if MAP_HELPERS_OK.load(Ordering::Relaxed) {
                        ((rax + 0x48b) as *mut u8).write(2);
                        type OnDragPostFn = unsafe extern "C" fn(u64);
                        let on_drag_post: OnDragPostFn =
                            std::mem::transmute(base + MAP_ON_DRAG_POST);
                        on_drag_post(rax);
                        notify_map_pan_or_zoom(base, handler);
                    }
                    if !LOGGED_MAP_DRAG.swap(true, Ordering::Relaxed) {
                        tracing::info!(
                            dx_px = drag.dx_px,
                            dy_px = drag.dy_px,
                            world_dx = world_delta[0],
                            world_dy = world_delta[1],
                            "applied native map mouse drag"
                        );
                    }
                }
            }

            if wheel_delta != 0 && MAP_ZOOM_HOOK_ACTIVE.load(Ordering::Relaxed) {
                ensure_map_cursor_ready(base, handler);
                cancel_map_pan_lerp(rax);
                let in_interior = ((rax + 0x3cc) as *const u8).read() != 0;
                if in_interior {
                    if wheel_delta < 0 && MAP_HELPERS_OK.load(Ordering::Relaxed) {
                        let map_mgr = ((base + MAP_MGR) as *const u64).read_unaligned();
                        let locked_interior =
                            ptr_ok(map_mgr) && ((map_mgr + 0x486) as *const u8).read() != 0;
                        if !locked_interior {
                            type SetInteriorFn = unsafe extern "C" fn(u64, u8, u8);
                            type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
                            let set_interior: SetInteriorFn =
                                std::mem::transmute(base + MAP_SET_INTERIOR_MODE);
                            let set_active: SetCursorActiveFn =
                                std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
                            set_interior(rax, 0, 1);
                            set_active(handler, 1);
                            notify_map_pan_or_zoom(base, handler);
                        }
                    }
                } else {
                    let steps = (wheel_delta as f32 / 120.0).clamp(-12.0, 12.0);
                    let factor = 1.24_f32.powf(steps);
                    if factor.is_finite() && factor > 0.0 {
                        let [nx, ny] = gameinput::ui_cursor_norm();
                        let pivot = AlignedVec4([nx, ny, 0.0, 0.0]);
                        type ZoomStepPivotFn = unsafe extern "C" fn(u64, f32, *const [f32; 4]) -> u8;
                        let zoom_step: ZoomStepPivotFn =
                            std::mem::transmute(base + MAP_ZOOM_STEP_PIVOT);
                        let _ = zoom_step(rax, factor, &pivot.0);
                        if MAP_HELPERS_OK.load(Ordering::Relaxed) {
                            ((rax + 0x48b) as *mut u8).write(2);
                            type OnDragPostFn = unsafe extern "C" fn(u64);
                            let on_drag_post: OnDragPostFn =
                                std::mem::transmute(base + MAP_ON_DRAG_POST);
                            on_drag_post(rax);
                            notify_map_pan_or_zoom(base, handler);
                        }
                        if !LOGGED_MAP_ZOOM.swap(true, Ordering::Relaxed) {
                            tracing::info!(
                                wheel_delta,
                                factor,
                                nx,
                                ny,
                                "applied native map cursor-pivot wheel zoom"
                            );
                        }
                    }
                }
            }
        }
    });
}
