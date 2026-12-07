use super::*;

/// Installs the native mouse camera hook if `VICTORY_NATIVE_MOUSE != "0"`.
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
pub unsafe fn install(base: usize) {
    if !gameinput::native_mouse_enabled() {
        tracing::info!("native mouse aiming disabled by the input mode or VICTORY_NATIVE_MOUSE=0");
        return;
    }
    let stub = match callhook::after_stub(look_returned) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(error = %e, "native mouse hook not installed: after_stub failed");
            return;
        }
    };
    AFTER.store(stub, Ordering::Relaxed);
    BASE.store(base, Ordering::Release);
    // SAFETY: caller's promise; `hook_entry` validates the exact 8-byte prologue.
    match unsafe { callhook::hook_entry(base + LOOK_PULL, &LOOK_PULL_PROLOGUE, look_entered) } {
        Ok(()) => tracing::info!(
            at = format_args!("{:#x}", PREFERRED + LOOK_PULL),
            sens = gameinput::mouse_sensitivity(),
            invert_y = gameinput::mouse_invert_y(),
            "native mouse camera hook installed (auto-releases on Map/Menu/F1; Weapon Wheel uses mouse stick; F9 toggle; [/] sens)"
        ),
        Err(e) => {
            BASE.store(0, Ordering::Release);
            tracing::warn!(
                error = %e,
                found = ?bytes(base, LOOK_PULL, LOOK_PULL_PROLOGUE.len()),
                "native mouse camera hook skipped: prologue at 0x140e4e3d0 differs (another title/build?)"
            );
            return;
        }
    }

    match callhook::after_stub(auto_center_after) {
        Ok(ac_stub) => {
            AUTO_CENTER_AFTER.store(ac_stub, Ordering::Relaxed);
            // SAFETY: caller's promise; `redirect_call` verifies the 5-byte `call rel32` target.
            match unsafe {
                callhook::redirect_call(
                    base + AUTO_CENTER_CALL_SITE,
                    base + AUTO_CENTER_TARGET,
                    auto_center_before,
                )
            } {
                Ok(()) => tracing::info!(
                    site = format_args!("{:#x}", PREFERRED + AUTO_CENTER_CALL_SITE),
                    target = format_args!("{:#x}", PREFERRED + AUTO_CENTER_TARGET),
                    disabled = vehicle_auto_center_disabled(),
                    "vehicle camera auto-center hook installed (F8 / F1 toggle)"
                ),
                Err(e) => tracing::warn!(
                    error = %e,
                    "vehicle camera auto-center hook skipped: call site at 0x1407c5ee1 differs"
                ),
            }
        }
        Err(e) => tracing::warn!(
            error = %e,
            "vehicle camera auto-center hook skipped: after_stub failed"
        ),
    }

    // SAFETY: caller's promise; `hook_entry` validates the exact 8-byte prologue.
    let map_update_ok = match unsafe {
        callhook::hook_entry(base + MAP_UPDATE_ENTRY, &MAP_UPDATE_PROLOGUE, map_update_entered)
    } {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(
                error = %e,
                found = ?bytes(base, MAP_UPDATE_ENTRY, MAP_UPDATE_PROLOGUE.len()),
                "live map handler hook skipped: prologue at 0x142322ea0 differs"
            );
            false
        }
    };

    if map_update_ok {
        // SAFETY: `hook_entry` validates the 7-byte prologue of `MapInputHandler::BindInput`.
        if let Err(e) = unsafe {
            callhook::hook_entry(base + MAP_BIND_INPUT, &MAP_BIND_PROLOGUE, map_bind_entered)
        } {
            tracing::warn!(error = %e, "map bind hook skipped at 0x142323df0");
        }
        if bytes(base, MAP_UNBIND_INPUT, MAP_UNBIND_CHECK.len()) == MAP_UNBIND_CHECK {
            // SAFETY: validated 10-byte prefix; `hook_entry` validates the 5-byte prologue.
            if let Err(e) = unsafe {
                callhook::hook_entry(
                    base + MAP_UNBIND_INPUT,
                    &MAP_UNBIND_PROLOGUE,
                    map_unbind_or_dtor_entered,
                )
            } {
                tracing::warn!(error = %e, "map unbind hook skipped at 0x142322a20");
            }
        }
        // SAFETY: `hook_entry` validates the 6-byte prologue of MapInputHandler::dtor.
        if let Err(e) = unsafe {
            callhook::hook_entry(base + MAP_DTOR_ENTRY, &MAP_DTOR_PROLOGUE, map_unbind_or_dtor_entered)
        } {
            tracing::warn!(error = %e, "map dtor hook skipped at 0x142322dc0");
        }
    }

    if map_update_ok
        && bytes(base, MAP_ADD_TARGET_DELTA, MAP_ADD_TARGET_DELTA_PROLOGUE.len())
            == MAP_ADD_TARGET_DELTA_PROLOGUE
    {
        match callhook::after_stub(map_cam_returned) {
            Ok(map_stub) => {
                MAP_CAM_AFTER.store(map_stub, Ordering::Relaxed);
                // SAFETY: caller's promise; `redirect_call` verifies the 5-byte `call rel32` target.
                match unsafe {
                    callhook::redirect_call(
                        base + MAP_GET_CAM_SITE,
                        base + MAP_GET_CAM_TARGET,
                        map_get_cam_before,
                    )
                } {
                    Ok(()) => {
                        MAP_DRAG_HOOK_ACTIVE.store(true, Ordering::Release);
                        let zoom_ok = bytes(
                            base,
                            MAP_ZOOM_STEP_PIVOT,
                            MAP_ZOOM_STEP_PIVOT_PROLOGUE.len(),
                        ) == MAP_ZOOM_STEP_PIVOT_PROLOGUE;
                        MAP_ZOOM_HOOK_ACTIVE.store(zoom_ok, Ordering::Release);
                        let raycast_ok = bytes(
                            base,
                            MAP_SCREEN_NORM_TO_WORLD,
                            MAP_SCREEN_NORM_TO_WORLD_PROLOGUE.len(),
                        ) == MAP_SCREEN_NORM_TO_WORLD_PROLOGUE;
                        MAP_RAYCAST_OK.store(raycast_ok, Ordering::Release);
                        let helpers_ok = bytes(
                            base,
                            MAP_SET_INTERIOR_MODE,
                            MAP_SET_INTERIOR_MODE_PROLOGUE.len(),
                        ) == MAP_SET_INTERIOR_MODE_PROLOGUE
                            && bytes(base, MAP_ON_DRAG_POST, MAP_ON_DRAG_POST_PROLOGUE.len())
                                == MAP_ON_DRAG_POST_PROLOGUE
                            && bytes(base, MAP_SET_CURSOR_NORM, MAP_SET_CURSOR_NORM_PROLOGUE.len())
                                == MAP_SET_CURSOR_NORM_PROLOGUE
                            && bytes(base, MAP_INIT_CURSOR, MAP_INIT_CURSOR_PROLOGUE.len())
                                == MAP_INIT_CURSOR_PROLOGUE
                            && bytes(
                                base,
                                MAP_SET_CURSOR_ACTIVE,
                                MAP_SET_CURSOR_ACTIVE_PROLOGUE.len(),
                            ) == MAP_SET_CURSOR_ACTIVE_PROLOGUE
                            && bytes(base, MAP_MARK_PANNED, MAP_MARK_PANNED_PROLOGUE.len())
                                == MAP_MARK_PANNED_PROLOGUE
                            && bytes(base, MAP_MGR_RESET_IDLE, MAP_MGR_RESET_IDLE_PROLOGUE.len())
                                == MAP_MGR_RESET_IDLE_PROLOGUE;
                        MAP_HELPERS_OK.store(helpers_ok, Ordering::Release);
                        let cursor_retain_ok = if helpers_ok {
                            // SAFETY: `MAP_CENTER_CURSOR_SITE` is a verified `call MAP_SET_CURSOR_NORM` site.
                            match unsafe {
                                callhook::redirect_call(
                                    base + MAP_CENTER_CURSOR_SITE,
                                    base + MAP_SET_CURSOR_NORM,
                                    map_center_cursor_before,
                                )
                            } {
                                Ok(()) => true,
                                Err(e) => {
                                    tracing::warn!(
                                        error = %e,
                                        "map cursor retention hook skipped at 0x142323392"
                                    );
                                    false
                                }
                            }
                        } else {
                            false
                        };
                        tracing::info!(
                            site = format_args!("{:#x}", PREFERRED + MAP_GET_CAM_SITE),
                            target = format_args!("{:#x}", PREFERRED + MAP_GET_CAM_TARGET),
                            add_delta = format_args!("{:#x}", PREFERRED + MAP_ADD_TARGET_DELTA),
                            zoom_ok,
                            raycast_ok,
                            helpers_ok,
                            cursor_retain_ok,
                            sens = gameinput::map_drag_sensitivity(),
                            invert = gameinput::map_drag_invert(),
                            "native 1:1 map drag & cursor-pivot zoom hooks installed"
                        );
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        "native map drag hook skipped: call site at 0x142322ec3 differs (using stick fallback)"
                    ),
                }
            }
            Err(e) => tracing::warn!(
                error = %e,
                "native map drag hook skipped: after_stub failed (using stick fallback)"
            ),
        }
    } else if map_update_ok {
        tracing::warn!(
            found = ?bytes(base, MAP_ADD_TARGET_DELTA, MAP_ADD_TARGET_DELTA_PROLOGUE.len()),
            "native map drag hook skipped: prologue at 0x1422daac0 differs (using stick fallback)"
        );
    }

    let fwui_ok = bytes(base, FWUI_GET_BOUNDS, FWUI_GET_BOUNDS_PROLOGUE.len())
        == FWUI_GET_BOUNDS_PROLOGUE
        && bytes(base, FWUI_IS_FOCUSABLE_1, FWUI_IS_FOCUSABLE_1_PROLOGUE.len())
            == FWUI_IS_FOCUSABLE_1_PROLOGUE
        && bytes(base, FWUI_IS_FOCUSABLE_2, FWUI_IS_FOCUSABLE_2_PROLOGUE.len())
            == FWUI_IS_FOCUSABLE_2_PROLOGUE
        && bytes(base, FWUI_DYN_LIST_WIDGET, FWUI_DYN_LIST_WIDGET_PROLOGUE.len())
            == FWUI_DYN_LIST_WIDGET_PROLOGUE
        && bytes(base, FWUI_LIST_ITEM_ID0, FWUI_LIST_ITEM_ID0_PROLOGUE.len())
            == FWUI_LIST_ITEM_ID0_PROLOGUE
        && bytes(base, FWUI_CTRL_PROCESS_FOCUS, FWUI_CTRL_PROCESS_FOCUS_PROLOGUE.len())
            == FWUI_CTRL_PROCESS_FOCUS_PROLOGUE
        && bytes(base, FWUI_CTRL_SET_TARGET, FWUI_CTRL_SET_TARGET_PROLOGUE.len())
            == FWUI_CTRL_SET_TARGET_PROLOGUE
        && bytes(base, FWUI_MGR_PROCESS_FOCUS, FWUI_MGR_PROCESS_FOCUS_PROLOGUE.len())
            == FWUI_MGR_PROCESS_FOCUS_PROLOGUE
        && bytes(base, FWUI_MGR_SET_TARGET, FWUI_MGR_SET_TARGET_PROLOGUE.len())
            == FWUI_MGR_SET_TARGET_PROLOGUE;
    if fwui_ok {
        // SAFETY: caller's promise; `hook_entry` validates the exact 7-byte prologue.
        match unsafe {
            callhook::hook_entry(base + UI_SCREENS_LOOP, &UI_SCREENS_LOOP_PROLOGUE, ui_screens_before)
        } {
            Ok(()) => tracing::info!(
                at = format_args!("{:#x}", PREFERRED + UI_SCREENS_LOOP),
                "native menu hover-to-select hook installed"
            ),
            Err(e) => tracing::warn!(
                error = %e,
                "native menu hover-to-select hook skipped: prologue at 0x1422bf310 differs"
            ),
        }
    } else {
        tracing::warn!("native menu hover-to-select hook skipped: fwui helper prologues differ");
    }
}
