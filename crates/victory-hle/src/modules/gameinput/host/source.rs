use super::*;

impl Host {
pub(crate) fn xinput(&mut self, slot: usize) -> Option<PadState> {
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
                .fold(0, |bits, (i, vk)| bits | u32::from(super::super::mnk::key_held(vk)) << i)
        };
        Some(super::super::apply_mouse_sample(&mut self.mouse, delta, buttons, menu_open))
    }
    fn overlay(&mut self, pads: &[Option<PadState>; PADS], keys: &[KeyState]) -> PadOverlay {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_XBUTTON1, VK_XBUTTON2};

        let f1_open = victory_gpu::SETTINGS_MENU_OPEN.load(std::sync::atomic::Ordering::Relaxed);
        let prev_f1_open = super::super::WAS_MENU_OPEN.swap(f1_open, Ordering::Relaxed);
        if f1_open || prev_f1_open {
            crate::mousehook::sync_vehicle_auto_center_from_env();
        }
        let focused = focused_window();
        let map_active = crate::mousehook::is_map_active();
        let in_menu = crate::mousehook::is_menu_or_paused();
        let want = super::super::should_capture_mouse(
            super::super::native_mouse_enabled(),
            super::super::USER_WANT_CAPTURE.load(Ordering::Relaxed),
            focused.is_some(),
            in_menu,
        );
        super::super::apply_effective_capture(focused.unwrap_or(std::ptr::null_mut()), want, false);
        let seat = crate::mousehook::vehicle_seat();
        let wheel_active = crate::mousehook::is_radial_wheel_active();
        let vehicle_wheel = seat != VehicleSeat::None && wheel_active;
        let mode = super::super::resolve_input_mode(
            f1_open,
            map_active,
            in_menu,
            wheel_active,
            super::super::mouse_captured(),
        );

        let (phys_lmb, phys_rmb, phys_mmb, phys_xb1, phys_xb2) = (
            super::super::mnk::key_held(VK_LBUTTON as u8),
            super::super::mnk::key_held(VK_RBUTTON as u8),
            super::super::mnk::key_held(VK_MBUTTON as u8),
            super::super::mnk::key_held(VK_XBUTTON1 as u8),
            super::super::mnk::key_held(VK_XBUTTON2 as u8),
        );

        let ui_mode = if focused.is_some() {
            super::super::resolve_ui_mode(f1_open, super::super::menu_mouse_enabled(), map_active, in_menu)
        } else {
            super::super::UiMode::None
        };
        let ui_ctx = super::super::ui_step_ctx();
        let (ui_pad, drag_ended) = {
            let mut ui = super::super::lock(&super::super::UI_STATE);
            let transition_drag_ended =
                ui.sync_mode(ui_mode, phys_lmb, phys_rmb, phys_mmb);
            if ui_mode != super::super::UiMode::Map {
                super::super::set_map_mouse_cursor_active(false);
            }
            if transition_drag_ended || ui_mode != super::super::UiMode::Map {
                super::super::clear_map_inputs();
            }
            let (pad, step_drag_ended) = ui.step(
                ui_mode,
                ui_ctx,
                super::super::PhysMouseButtons {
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
            super::super::notify_window_cursor(hwnd);
        }

        match mode {
            super::super::InputMode::F1Menu | super::super::InputMode::Idle => {
                super::super::clear_map_inputs();
                PadOverlay {
                    seat,
                    vehicle_wheel,
                    ..Default::default()
                }
            }
            super::super::InputMode::Map => {
                let mut pad = ui_pad;
                if !crate::mousehook::map_drag_hook_active() {
                    let (dx, dy) = super::super::take_map_drag_delta();
                    let (lx, ly) = super::super::map_drag_stick_fallback(
                        dx,
                        dy,
                        super::super::map_drag_sensitivity(),
                        super::super::map_drag_invert(),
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
            super::super::InputMode::Menu => {
                super::super::clear_map_inputs();
                PadOverlay {
                    pad: ui_pad,
                    seat,
                    ..Default::default()
                }
            }
            super::super::InputMode::RadialWheel | super::super::InputMode::Gameplay => {
                super::super::clear_map_inputs();
                if !phys_lmb {
                    super::super::SWALLOW_LMB.store(false, Ordering::Relaxed);
                }
                if !phys_rmb {
                    super::super::SWALLOW_RMB.store(false, Ordering::Relaxed);
                }
                if !phys_mmb {
                    super::super::SWALLOW_MMB.store(false, Ordering::Relaxed);
                }
                let lmb = phys_lmb && !super::super::SWALLOW_LMB.load(Ordering::Relaxed);
                let rmb = phys_rmb && !super::super::SWALLOW_RMB.load(Ordering::Relaxed);
                let mmb = phys_mmb && !super::super::SWALLOW_MMB.load(Ordering::Relaxed);
                let (buttons, left_trigger, right_trigger) =
                    super::super::overlay_mouse_mapping(seat, wheel_active, lmb, rmb, mmb);

                let wheel = {
                    let mut ws = super::super::lock(&super::super::WHEEL_STATE);
                    if wheel_active || ws.active {
                        let mut dx = super::super::RAW_DX.swap(0, Ordering::AcqRel);
                        let mut dy = super::super::RAW_DY.swap(0, Ordering::AcqRel);
                        *super::super::lock(&super::super::BLEND_LATCH) = (0, 0, 0, 0);
                        if vehicle_wheel && keys.iter().any(|key| {
                            let vk = super::super::pad_key(key);
                            super::super::vehicle_wheel_key(vk)
                                || vk == super::super::fallback_key(super::super::PadControl::RightStickUp)
                                || vk == super::super::fallback_key(super::super::PadControl::RightStickDown)
                        }) {
                            // A parked mouse cursor would otherwise add a second stick direction.
                            ws.cx = 0.0;
                            ws.cy = 0.0;
                            dx = 0;
                            dy = 0;
                        }
                        let (base_lt, base_rt) = super::super::effective_base_triggers(
                            super::super::one_pad(),
                            pads,
                            keys,
                            seat,
                            left_trigger,
                            right_trigger,
                        );
                        let ctx = super::super::WheelStepCtx {
                            now_us: super::super::now(),
                            engine_time_ms: crate::mousehook::engine_time_ms(),
                            pad_delivered_ts: super::super::PAD_DELIVERED_TS.load(Ordering::Relaxed),
                            base_lt,
                            base_rt,
                        };
                        super::super::step_radial_wheel(
                            &mut ws,
                            wheel_active,
                            dx,
                            dy,
                            super::super::wheel_sensitivity(),
                            ctx,
                        )
                    } else {
                        super::super::RadialWheelOut::default()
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
            use super::super::playstation::Mode;
            let dualsense_only = controls() == Controls::DualSense;
            let route = XInputRoute::for_poll(
                dualsense_only,
                super::super::native_mouse_enabled(),
                super::super::mnk::enabled(),
            );
            let xinput = if route == XInputRoute::Gameplay || mods {
                std::array::from_fn(|slot| self.xinput(slot))
            } else {
                [None; PADS]
            };
            let gameplay_xinput = if route == XInputRoute::Gameplay { xinput } else { [None; PADS] };
            let sony = if dualsense_only { Mode::Both } else { super::super::playstation::mode() };
            let generic = super::super::generic::enabled();
            let hid_mode = if sony == Mode::Off && generic { Mode::Auto } else { sony };
            let previous_hid = self.hid_slots[0];
            self.pads = super::super::playstation::slots(hid_mode, gameplay_xinput, &mut self.hid_slots, || {
                let mut pads =
                    if sony == Mode::Off { Vec::new() } else { super::super::playstation::pads() };
                if generic {
                    pads.extend(super::super::generic::pads());
                }
                pads
            });
            if super::super::playstation::triggers_enabled() {
                let (open, pending) = victory_gpu::settings_pad_capture();
                let allowed = !keyboard_only && !open && !pending
                    && self.hid_slots.iter().any(|id| id.is_some_and(|id| id & super::super::generic::ID == 0))
                    && focused() && !crate::mousehook::is_menu_or_paused();
                super::super::playstation::route_triggers(&self.hid_slots, allowed);
            }
            // A Stadia controller takes the first slot XInput and the
            // PlayStation pads leave empty (`VICTORY_HID_PADS=0`: not).
            if let Some(stadia) = super::super::stadia::latest()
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
                    for (_, pad) in super::super::playstation::pads() {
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
                    if super::super::mnk::physical_key_held(vk) {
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
                scan_code: (i < scripted_keys).then_some(vk).and_then(super::super::letter_position).unwrap_or_else(|| {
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
        super::super::playstation::has_trigger_motors(slots)
    }

    fn rumble(&mut self, slot: usize, speeds: [u16; 4]) {
        // A physical pad can be sampled exclusively for the mod's input API.
        if controls() == Controls::Keyboard {
            return;
        }
        // A slot a HID pad has is one XInput left empty. Generic pads do not rumble.
        if let Some(id) = self.hid_slots[slot] {
            if id & super::super::generic::ID == 0 {
                super::super::playstation::rumble(id, speeds);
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
