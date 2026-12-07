use super::*;

pub(crate) fn env_auto_center_disabled() -> bool {
    std::env::var_os("VICTORY_VEHICLE_AUTO_CENTER").is_none_or(|v| v != "1")
}

/// Returns `true` when vehicle camera auto-centering is bypassed (the default).
pub fn vehicle_auto_center_disabled() -> bool {
    AUTO_CENTER_DISABLED.load(Ordering::Relaxed)
}

/// Re-reads `VICTORY_VEHICLE_AUTO_CENTER` into the fast atomic flag (called when
/// the F1 settings menu changes live settings).
pub fn sync_vehicle_auto_center_from_env() {
    AUTO_CENTER_DISABLED.store(env_auto_center_disabled(), Ordering::Relaxed);
}

/// Toggles vehicle camera auto-center bypass (`F8` hotkey) and syncs the
/// environment variable so the F1 menu stays consistent. Returns the new
/// `disabled` state (`true` = auto-center bypassed).
pub fn toggle_vehicle_auto_center() -> bool {
    let prev = AUTO_CENTER_DISABLED.fetch_not(Ordering::SeqCst);
    let disabled = !prev;
    // SAFETY: Windows environment block is synchronized by std's lock;
    // `menu.rs` and `sync_vehicle_auto_center_from_env` follow the same contract.
    unsafe {
        if disabled {
            std::env::remove_var("VICTORY_VEHICLE_AUTO_CENTER");
        } else {
            std::env::set_var("VICTORY_VEHICLE_AUTO_CENTER", "1");
        }
    }
    tracing::info!(
        auto_center_disabled = disabled,
        "vehicle camera auto-center toggled (F8)"
    );
    disabled
}

/// Returns the title's current simulation millisecond clock (`ENGINE_TIME_MS`),
/// or `None` when the hook is not installed.
pub fn engine_time_ms() -> Option<u32> {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return None;
    }
    // SAFETY: `BASE` is non-zero only after matching `game_scarlett_master.exe`
    // 1.0.2.1's prologue; `ENGINE_TIME_MS` lies within its mapped `.data` section.
    Some(unsafe { ((base + ENGINE_TIME_MS) as *const u32).read_unaligned() })
}

pub(crate) fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

pub(crate) fn ptr_ok_u16(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 1) == 0
}

pub(crate) unsafe extern "C" fn look_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers and stack return slot.
    let regs = unsafe { &mut *regs };
    let block = regs.rcx;
    if !ptr_ok(block) {
        return;
    }
    LOOK_CALLS.with(|c| c.borrow_mut().push((regs.ret, block)));
    regs.ret = AFTER.load(Ordering::Relaxed) as u64;
}

pub(crate) unsafe extern "C" fn look_returned(_rax: u64, slot: *mut u64) {
    let Some((ret, block)) = LOOK_CALLS.with(|c| c.borrow_mut().pop()) else {
        std::process::abort();
    };
    // SAFETY: `after_code`'s return-address slot on the stack.
    unsafe { *slot = ret };

    if is_radial_wheel_active() {
        return;
    }

    let (dx, dy) = gameinput::take_mouse_delta_for_block(block as usize);
    if dx == 0 && dy == 0 {
        return;
    }

    let _ = std::panic::catch_unwind(|| {
        let base = BASE.load(Ordering::Relaxed);
        let sens = gameinput::mouse_sensitivity();
        let invert_y = gameinput::mouse_invert_y();

        // SAFETY: `block` is the live `LookInputBlock` whose callee just
        // populated `+0x00..+0x38`; `base + ENGINE_TIME_MS` lies inside mapped `.data`.
        unsafe {
            let zoom_x = (block as *const u8).add(0x30).cast::<f32>().read_unaligned();
            let zoom_y = (block as *const u8).add(0x34).cast::<f32>().read_unaligned();
            let sx = if zoom_x.is_finite() && (0.02..=2.0).contains(&zoom_x) {
                zoom_x
            } else {
                1.0
            };
            let sy = if zoom_y.is_finite() && (0.02..=2.0).contains(&zoom_y) {
                zoom_y
            } else {
                1.0
            };

            // RAGE Z-up right-handed axes (+X right, +Y forward, +Z up):
            // moving mouse right (+dx) rotates camera clockwise (-Heading),
            // moving mouse up (-dy) increases elevation (+Pitch).
            let dh = -(dx as f32) * sens * sx;
            let dp = if invert_y { dy as f32 } else { -(dy as f32) } * sens * sy;

            let heading_ptr = (block as *mut u8).cast::<f32>();
            let pitch_ptr = (block as *mut u8).add(0x04).cast::<f32>();
            let cur_h = heading_ptr.read_unaligned();
            let cur_p = pitch_ptr.read_unaligned();
            let new_h = if cur_h.is_finite() { cur_h + dh } else { dh };
            let new_p = if cur_p.is_finite() { cur_p + dp } else { dp };
            heading_ptr.write_unaligned(new_h);
            pitch_ptr.write_unaligned(new_p);

            let now_ms = ((base + ENGINE_TIME_MS) as *const u32).read_unaligned();
            (block as *mut u8).add(0x8c).cast::<f32>().write_unaligned(1.0);
            (block as *mut u8).add(0x90).cast::<u32>().write_unaligned(now_ms);
            (block as *mut u8).add(0x94).write(1);
        }
        static FIRST_MOTION: std::sync::Once = std::sync::Once::new();
        FIRST_MOTION.call_once(|| tracing::info!(dx, dy, "first native mouse movement applied to the camera"));
    });
}

pub(crate) unsafe fn reset_spring(spring: *mut u8, val: f32) {
    // Matches `camDampedSpring::Reset` (`0x1453e9e70` / `0x14076ff70`):
    // `+0x00 = val`, `+0x04 = 0.0` (velocity), `+0x10 = val`, `+0x18 = 1.0`.
    // SAFETY: caller guarantees `spring` points to a 0x1c-byte damped spring.
    unsafe {
        spring.cast::<f32>().write_unaligned(val);
        spring.add(0x04).cast::<f32>().write_unaligned(0.0);
        spring.add(0x10).cast::<f32>().write_unaligned(val);
        spring.add(0x18).cast::<f32>().write_unaligned(1.0);
    }
}

pub(crate) unsafe fn apply_auto_center_hold(ac: u64, cur_h: f32, cur_p: f32) {
    if !ptr_ok(ac) {
        return;
    }
    let out = [cur_h, cur_p, 0.0f32, 0.0f32];
    // SAFETY: `ac` is a live `camFollowAutoCenter` instance whose layout matches
    // `0x140b69900` (`Update`) and `0x140b6a610` (`Reset`).
    unsafe {
        let out_ptr = ((ac + 0xe8) as *const u64).read_unaligned();
        if ptr_ok(out_ptr) {
            (out_ptr as *mut [f32; 4]).write_unaligned(out);
        }
        let ac_ptr = ac as *mut u8;
        ac_ptr.add(0xf0).cast::<[f32; 4]>().write_unaligned(out);
        reset_spring(ac_ptr.add(0x48), 0.0);
        reset_spring(ac_ptr.add(0x64), 0.0);
        reset_spring(ac_ptr.add(0x80), cur_h);
        reset_spring(ac_ptr.add(0x9c), cur_p);
        // `camFollowAutoCenter::Reset` (`0x140b6a610`) zeroes `+0x178` and leaves `+0x17c` untouched.
        ac_ptr.add(0x178).cast::<f32>().write_unaligned(0.0);
    }
}

pub(crate) unsafe extern "C" fn auto_center_before(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers and stack return slot.
    let regs = unsafe { &mut *regs };
    if !vehicle_auto_center_disabled()
        || (regs.rdx & 0xff) != 0
        || vehicle_seat() == VehicleSeat::None
    {
        return;
    }
    let ac = regs.rcx;
    if !ptr_ok(ac) {
        return;
    }
    let after = AUTO_CENTER_AFTER.load(Ordering::Relaxed);
    if after == 0 {
        return;
    }
    // SAFETY: `ac + 0xd8` and `ac + 0xe0` hold pointers to current heading and pitch floats.
    let (cur_h, cur_p) = unsafe {
        let h_ptr = ((ac + 0xd8) as *const u64).read_unaligned();
        let p_ptr = ((ac + 0xe0) as *const u64).read_unaligned();
        if !ptr_ok(h_ptr) || !ptr_ok(p_ptr) {
            return;
        }
        (
            (h_ptr as *const f32).read_unaligned(),
            (p_ptr as *const f32).read_unaligned(),
        )
    };
    if !cur_h.is_finite() || !cur_p.is_finite() {
        return;
    }
    AUTO_CENTER_CALLS.with(|c| c.borrow_mut().push((regs.ret, ac, cur_h, cur_p)));
    regs.ret = after as u64;
}

pub(crate) unsafe extern "C" fn auto_center_after(_rax: u64, slot: *mut u64) {
    let Some((ret, ac, cur_h, cur_p)) = AUTO_CENTER_CALLS.with(|c| c.borrow_mut().pop()) else {
        std::process::abort();
    };
    // SAFETY: `after_code`'s return-address slot on the stack.
    unsafe { *slot = ret };

    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `ac` was validated in `auto_center_before` on this call frame.
        unsafe { apply_auto_center_hold(ac, cur_h, cur_p) };
    });
}
