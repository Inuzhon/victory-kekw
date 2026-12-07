use super::*;

pub(crate) extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == wm::WM_SETCURSOR
        && (lparam as u16) == wm::HTCLIENT as u16
        && !super::super::gameinput::native_mouse_enabled()
        && super::super::gameinput::mnk::enabled()
        && unsafe { wm::GetForegroundWindow() } == hwnd
    {
        // F1 open: the arrow, for the mouse is free then.
        let menu = victory_gpu::SETTINGS_MENU_OPEN.load(std::sync::atomic::Ordering::Relaxed);
        unsafe {
            wm::SetCursor(if menu { wm::LoadCursorW(std::ptr::null_mut(), wm::IDC_ARROW) } else { std::ptr::null_mut() })
        };
        return 1;
    }
    if message == wm::WM_SETFOCUS {
        english_input();
    }
    // The title's own icon is let through; ours arrive the same way.
    if message == wm::WM_SETICON && !super::super::icon::is_ours(lparam) {
        tracing::debug!(big = wparam == wm::ICON_BIG as usize, "icon: the title set its own");
    }
    // A live theme switch: the top-level window's caption follows it.
    // SAFETY: a plain query on our window.
    if message == wm::WM_SETTINGCHANGE && unsafe { wm::GetParent(hwnd) }.is_null() {
        super::super::theme::apply_for_setting(hwnd, lparam);
    }
    if message == wm::WM_MOUSEWHEEL {
        // The wheel as WheelUp / WheelDown in the mouse and keyboard bindings.
        super::super::gameinput::mnk::wheel_scroll(hwnd, ((wparam >> 16) as u16 as i16).into());
    }
    // A close asked of the window ends the title as the console would (`close_request`).
    // SAFETY: the window this procedure runs for.
    let top_level = message == wm::WM_CLOSE && unsafe { wm::GetParent(hwnd) }.is_null();
    if let Some(why) = close_request(message, wparam, top_level) {
        super::super::gameinput::on_window_unfocused(hwnd);
        end_title(why, Box::new(|| {}));
        return 0;
    }
    // Alt or F10 puts a window into menu mode: the system runs a modal menu
    // loop on the thread that owns the window, which is the title's. The
    // title then stops (no frames, no input) until a key ends the loop, and
    // nothing shows it, since the window has no menu bar;
    // the title aborts itself about half a minute later. A console has no window
    // menu. The mouse still opens it from the title bar.
    if message == wm::WM_SYSCOMMAND && wparam & 0xFFF0 == wm::SC_KEYMENU as usize {
        return 0;
    }
    // The mouse buttons as the loop sees them, for the poll: a press the
    // 8 ms poll races with is not lost, and a release is the real up. The
    // message goes on to the title's own procedure as before.
    let _ = super::super::gameinput::mnk::note_button(message, wparam);
    let f1_open = victory_gpu::SETTINGS_MENU_OPEN.load(Ordering::Relaxed);
    if f1_open && message == wm::WM_CHAR && victory_gpu::settings_env_character(wparam as u16) {
        return 0;
    }
    let mod_owned = victory_mods::active()
        && mod_owns_message(hwnd, message, wparam, lparam, f1_open, victory_mods::input::key_captured);
    match message {
        wm::WM_SETCURSOR => {
            if super::super::gameinput::native_mouse_enabled()
                && (lparam & 0xffff) == wm::HTCLIENT as isize
            {
                // SAFETY: hides cursor during live gameplay capture; shows four-way drag
                // cursor while panning the Map, and standard arrow otherwise.
                unsafe {
                    if super::super::gameinput::mouse_captured_by(hwnd) {
                        wm::SetCursor(std::ptr::null_mut());
                    } else if !f1_open && super::super::gameinput::is_map_dragging() {
                        wm::SetCursor(wm::LoadCursorW(std::ptr::null_mut(), wm::IDC_SIZEALL));
                    } else {
                        wm::SetCursor(wm::LoadCursorW(std::ptr::null_mut(), wm::IDC_ARROW));
                    }
                }
                return 1;
            }
        }
        wm::WM_INPUT => {
            if super::super::gameinput::mouse_captured_by(hwnd) {
                super::super::gameinput::on_raw_input(hwnd, lparam);
                // SAFETY: Win32 requires default processing to release foreground raw input.
                return unsafe { wm::DefWindowProcW(hwnd, message, wparam, lparam) };
            }
        }
        wm::WM_KILLFOCUS => {
            MOUSE_DRAGGING.store(false, Ordering::Relaxed);
            super::super::gameinput::mnk::forget_buttons();
            release_drag_capture(hwnd);
            capture_mouse(hwnd, false);
            super::super::gameinput::on_window_unfocused(hwnd);
        }
        wm::WM_NCDESTROY => {
            MOUSE_DRAGGING.store(false, Ordering::Relaxed);
            super::super::gameinput::mnk::forget_buttons();
            release_drag_capture(hwnd);
            capture_mouse(hwnd, false);
            super::super::gameinput::on_window_unfocused(hwnd);
        }
        wm::WM_ENTERSIZEMOVE | wm::WM_NCLBUTTONDOWN => {
            MOUSE_DRAGGING.store(true, Ordering::Relaxed);
            capture_mouse(hwnd, false);
        }
        wm::WM_EXITSIZEMOVE => {
            if MOUSE_DRAGGING.swap(false, Ordering::Relaxed) {
                capture_mouse(hwnd, true);
            }
        }
        wm::WM_MOUSEMOVE if !f1_open => {
            let (x, y) = client_xy(lparam);
            super::super::gameinput::on_ui_mouse_move(hwnd, x, y, client_size(hwnd));
        }
        wm::WM_LBUTTONDOWN if !mod_owned => {
            MOUSE_DRAGGING.store(false, Ordering::Relaxed);
            capture_mouse(hwnd, true);
            if !f1_open {
                let (x, y) = client_xy(lparam);
                let size = client_size(hwnd);
                if super::super::gameinput::on_client_lbutton_down(hwnd, x, y, size) {
                    return 0;
                }
                if crate::mousehook::is_map_active() && super::super::gameinput::menu_mouse_enabled() {
                    // SAFETY: holds drag mouse events if the cursor leaves client bounds.
                    unsafe { SetCapture(hwnd) };
                }
            }
        }
        wm::WM_LBUTTONUP => {
            super::super::gameinput::on_lbutton_up(hwnd);
            if !super::super::gameinput::is_ui_map_button_held() {
                release_drag_capture(hwnd);
            }
        }
        wm::WM_RBUTTONDOWN if !f1_open && !mod_owned => {
            let (x, y) = client_xy(lparam);
            super::super::gameinput::on_ui_rbutton_down(hwnd, x, y, client_size(hwnd));
        }
        wm::WM_RBUTTONUP => {
            super::super::gameinput::on_rbutton_up();
        }
        wm::WM_MBUTTONDOWN if !f1_open && !mod_owned => {
            let (x, y) = client_xy(lparam);
            super::super::gameinput::on_ui_mbutton_down(hwnd, x, y, client_size(hwnd));
            if crate::mousehook::is_map_active() && super::super::gameinput::menu_mouse_enabled() {
                // SAFETY: holds drag mouse events if the cursor leaves client bounds.
                unsafe { SetCapture(hwnd) };
            }
        }
        wm::WM_MBUTTONUP => {
            super::super::gameinput::on_mbutton_up(hwnd);
            if !super::super::gameinput::is_ui_map_button_held() {
                release_drag_capture(hwnd);
            }
        }
        wm::WM_XBUTTONDOWN if !f1_open && !mod_owned => {
            let button = ((wparam >> 16) & 0xffff) as u16;
            super::super::gameinput::on_ui_xbutton_down(button);
        }
        wm::WM_XBUTTONUP => {
            let button = ((wparam >> 16) & 0xffff) as u16;
            super::super::gameinput::on_ui_xbutton_up(button);
        }
        wm::WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) as u16) as i16;
            if f1_open {
                victory_gpu::push_settings_menu_wheel(delta);
                return 0;
            } else if super::super::gameinput::mouse_captured() {
                super::super::gameinput::on_mouse_wheel(delta);
                return 0;
            } else if crate::mousehook::is_menu_or_paused()
                && super::super::gameinput::menu_mouse_enabled()
            {
                if let Some((x, y)) = wheel_client_xy(hwnd) {
                    super::super::gameinput::refresh_ui_cursor(x, y, client_size(hwnd));
                }
                super::super::gameinput::on_ui_mouse_wheel(delta);
                return 0;
            }
        }
        wm::WM_KEYDOWN if (lparam & (1 << 30)) == 0 && !f1_open => match wparam as u32 {
            0x77 if super::super::gameinput::native_mouse_enabled() => {
                // VK_F8 toggles vehicle camera auto-center bypass
                crate::mousehook::toggle_vehicle_auto_center();
                return 0;
            }
            0x78 => {
                // VK_F9 toggles manual capture override
                super::super::gameinput::toggle_user_mouse_capture(hwnd);
                return 0;
            }
            0xDB if super::super::gameinput::native_mouse_enabled() => {
                // '[' decreases sensitivity
                super::super::gameinput::adjust_mouse_sensitivity(1.0 / 1.15);
                return 0;
            }
            0xDD if super::super::gameinput::native_mouse_enabled() => {
                // ']' increases sensitivity
                super::super::gameinput::adjust_mouse_sensitivity(1.15);
                return 0;
            }
            _ => {}
        },
        wm::WM_ACTIVATE => {
            let active = wparam & 0xffff != wm::WA_INACTIVE as usize;
            if !active {
                MOUSE_DRAGGING.store(false, Ordering::Relaxed);
            }
            capture_mouse(hwnd, active);
            if active {
                // SAFETY: `backdrop` was stored by `spawn_backdrop` for this window.
                unsafe {
                    let backdrop = wm::GetPropW(hwnd, BACKDROP_PROP);
                    if !backdrop.is_null() {
                        wm::SetWindowPos(
                            backdrop,
                            hwnd,
                            0,
                            0,
                            0,
                            0,
                            wm::SWP_NOMOVE | wm::SWP_NOSIZE | wm::SWP_NOACTIVATE,
                        );
                    }
                }
            }
        }
        wm::WM_ACTIVATEAPP if wparam == 0 => {
            release_drag_capture(hwnd);
            super::super::gameinput::on_window_unfocused(std::ptr::null_mut());
        }
        wm::WM_SETFOCUS => capture_mouse(hwnd, true),
        wm::WM_MOVE | wm::WM_SIZE => {
            if !MOUSE_DRAGGING.load(Ordering::Relaxed) {
                capture_mouse(hwnd, true);
            }
            super::super::gameinput::refresh_cursor_clip(hwnd);
        }
        _ => {}
    }
    // Alt+Enter toggles borderless full screen; the title does not see it,
    // and the system's own switch to exclusive full screen is off
    // (`DXGI_MWA_NO_ALT_ENTER` on every swap chain the host makes).
    if message == victory_gpu::SETTINGS_DISPLAY_MODE_MESSAGE {
        // SAFETY: only the hooked top-level title window exposes the mode property.
        if (1..=3).contains(&wparam) && !unsafe { wm::GetPropW(hwnd, victory_gpu::SETTINGS_DISPLAY_MODE_PROP) }.is_null() {
            set_display_mode(hwnd, wparam);
        }
        return 0;
    }
    if is_alt_enter(message, wparam, lparam) {
        // Not on key repeat (bit 30), and only for a top-level window.
        // SAFETY: a plain query on the window of this call.
        if message == wm::WM_SYSKEYDOWN && lparam & (1 << 30) == 0 && unsafe { wm::GetParent(hwnd) }.is_null() {
            toggle_fullscreen(hwnd);
        }
        return 0;
    }
    // `VICTORY_WINDOW_OFFSCREEN`: a move of a top-level window stays off the
    // screen, and nothing activates it.
    if message == wm::WM_WINDOWPOSCHANGING
        && lparam != 0
        && offscreen()
        // SAFETY: a plain query of the window this message is for.
        && unsafe { wm::GetParent(hwnd) }.is_null()
    {
        // SAFETY: the system passes a WINDOWPOS with this message.
        let pos = unsafe { &mut *(lparam as *mut wm::WINDOWPOS) };
        pos.x = OFFSCREEN;
        pos.y = OFFSCREEN;
        pos.flags = (pos.flags & !wm::SWP_NOMOVE) | wm::SWP_NOACTIVATE;
    }
    if mod_owned {
        return 0;
    }
    // CONTROLS GAMEPAD (or AUTO without MOUSE AND KEYBOARD): the title gets no key, character
    // or mouse message either. It took those as "a keyboard is in use" and showed its key
    // prompts, although it was given no keyboard device (`gameinput::pads_only`).
    if super::super::gameinput::pads_only() && keys_or_mouse(message) {
        // SAFETY: the system's default handling of a message of this window.
        return unsafe { wm::DefWindowProcW(hwnd, message, wparam, lparam) };
    }
    // SAFETY: the procedure `hook` stored, called the way the system would.
    unsafe {
        let title = wm::GetPropW(hwnd, TITLE_PROC);
        if message == wm::WM_NCDESTROY {
            remove_backdrop(hwnd);
            wm::RemovePropW(hwnd, victory_gpu::SETTINGS_DISPLAY_MODE_PROP);
            let mut windowed = WINDOWED.lock().unwrap_or_else(|e| e.into_inner());
            if windowed.as_ref().is_some_and(|w| w.window == hwnd as usize) {
                *windowed = None;
            }
            wm::RemovePropW(hwnd, TITLE_PROC);
        }
        let title = std::mem::transmute::<*mut c_void, wm::WNDPROC>(title);
        // Mouse messages also carry the held-button bitmap while the pointer moves.
        let wparam = if !f1_open && victory_mods::active()
            && (wm::WM_MOUSEFIRST..=wm::WM_MOUSELAST).contains(&message)
        {
            mod_mouse_wparam(wparam, super::super::gameinput::mnk::mouse_flag_captured)
        } else {
            wparam
        };
        wm::CallWindowProcW(title, hwnd, message, wparam, lparam)
    }
}
