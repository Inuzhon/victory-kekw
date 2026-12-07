use super::super::*;
use super::*;

impl Menu {
/// Closes the F1 menu and clears transient menu state.
pub(super) fn close_menu(&mut self) {
    self.mods = None;
    self.environment = None;
    ENV_EDITOR_OPEN.store(false, Ordering::Release);
    crate::SETTINGS_MENU_OPEN.store(false, Ordering::Relaxed);
    crate::SETTINGS_MENU_WHEEL.store(0, Ordering::Relaxed);
    self.note.clear();
    self.picking = false;
    self.binds = None;
    self.last_cursor = None;
    self.changed = true;
}

/// A frame was presented: the keys, mouse clicks, cursor hover, and wheel notches since the last one.
pub(crate) fn frame(&mut self, hwnd: HWND) {
    self.warmup();
    let (pressed, generation) = {
        let mut keys = MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner());
        (std::mem::take(&mut *keys), PAD_GENERATION.load(Ordering::Relaxed))
    };
    let was_open = Self::open();
    if !was_open && pressed.is_empty() {
        return;
    }
    // SAFETY: plain window-tree query. The root is the window that owns the display mode.
    let window = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::GetAncestor(
            hwnd.0, windows_sys::Win32::UI::WindowsAndMessaging::GA_ROOT,
        ) as usize
    };
    self.changed |= self.window != window;
    self.window = window;
    if was_open {
        let hud = ["VICTORY_FPS_LINE", "VICTORY_PANEL", "VICTORY_ADVISOR"].map(hud_value);
        self.changed |= self.hud != hud;
        self.hud = hud;
    }
    let toggles = pressed.iter().filter(|key| matches!(key, MenuKey::Pad(VK_F1))).count();
    let cursor = if was_open { self.cursor() } else { None };
    let mut pending_hit = if was_open { self.handle_hover(cursor) } else { None };
    for event in pressed {
        let vk = match event {
            MenuKey::Keyboard(vk) => vk,
            MenuKey::Pad(vk) if focused() && generation == PAD_GENERATION.load(Ordering::Acquire) => vk,
            MenuKey::Pad(_) => continue,
            MenuKey::Text(unit) => {
                if let Some(page) = &mut self.environment {
                    page.character(unit);
                    self.changed = true;
                }
                continue;
            }
        };
        let open = Self::open();
        if open && vk != VK_F1
            && let Some(page) = &mut self.environment
            && page.editing() {
            page.key(if vk == VK_RBUTTON { VK_ESCAPE } else { vk });
            ENV_EDITOR_OPEN.store(page.editing(), Ordering::Release);
            self.changed = true;
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
            continue;
        }
        if open && vk == VK_ESCAPE && self.mods.take().is_some() {
            self.note.clear();
            self.changed = true;
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
            continue;
        }
        // Esc in the key bindings: a wait for a key ends, else back to the settings.
        if open && vk == VK_ESCAPE && let Some(b) = self.binds.as_mut() {
            if b.waiting.take().is_none() {
                self.binds = None;
            }
            self.note.clear();
            self.changed = true;
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
            continue;
        }
        // Esc in the list of saves goes back to the settings.
        if open && self.picking && vk == VK_ESCAPE {
            self.picking = false;
            self.note.clear();
            self.changed = true;
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
            continue;
        }
        if vk == VK_F1 || (open && vk == VK_ESCAPE) {
            if !open && vk == VK_F1 {
                crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
                crate::SETTINGS_MENU_WHEEL.store(0, Ordering::Relaxed);
                self.note.clear();
                self.picking = false;
                self.binds = None;
                self.read_imports();
                if let Some(i) = ITEMS.iter().position(|item| item.var == "VICTORY_VEHICLE_AUTO_CENTER") {
                    self.values[i] = if get(ITEMS[i].var) == "1" { "1" } else { "" }.to_owned();
                }
                if let Some(value) = match self.window_mode() { 1 => Some(""), 2 => Some("1"), 3 => Some("stretch"), _ => None }
                    && let Some(i) = ITEMS.iter().position(|item| item.var == WINDOW_MODE)
                    && self.values[i] == self.started[i] {
                    // Alt+Enter can change the window without changing the saved preference.
                    value.clone_into(&mut self.values[i]);
                    value.clone_into(&mut self.started[i]);
                }
                self.last_cursor = self.cursor();
                self.changed = true;
            } else {
                self.close_menu();
            }
            pending_hit = None;
            continue;
        }
        if !open {
            continue;
        }
        if matches!(vk, PREVIOUS_CATEGORY | NEXT_CATEGORY)
            && !self.binds.as_ref().is_some_and(|b| b.waiting.is_some()) {
            let step = if vk == PREVIOUS_CATEGORY { -1 } else { 1 };
            self.select_category(self.category().step(step));
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
            continue;
        }
        if vk == VK_LBUTTON {
            self.handle_left_click(pending_hit);
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
            continue;
        }
        if vk == VK_RBUTTON {
            self.handle_right_click();
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
            continue;
        }
        if let Some(page) = &mut self.environment {
            page.key(vk);
            ENV_EDITOR_OPEN.store(page.editing(), Ordering::Release);
            self.changed = true;
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
            continue;
        }
        // Only an Enter right after the first one starts a preload, a clearing or an import
        // (any other key clears the note, so the line picked is the one the note is about).
        let confirmed = [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str());
        if confirmed {
            self.note.clear();
        }
        if let Some(page) = &mut self.mods {
            let back = match vk {
                VK_UP => { page.step(-1); false }
                VK_DOWN => { page.step(1); false }
                VK_RETURN => page.activate(None),
                VK_LEFT | VK_RIGHT if page.at < page.catalog.packages.len() => page.activate(Some(vk == VK_RIGHT)),
                _ => false,
            };
            if back { self.mods = None; }
            self.changed = true;
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
            continue;
        }
        if self.picking {
            let n = self.imports.len() + 1;
            match vk {
                VK_UP => self.import_at = (self.import_at + n - 1) % n,
                VK_DOWN => self.import_at = (self.import_at + 1) % n,
                VK_RETURN => self.activate_pick(confirmed),
                _ => {}
            }
            self.changed = true;
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
            continue;
        }
        if let Some(b) = self.binds.as_mut() {
            let n = binds::ROWS.len() + 1;
            let sensitivity = binds::ROWS.get(b.at).is_some_and(|(name, _)| *name == binds::SENSITIVITY);
            if b.waiting.is_none() {
                match vk {
                    VK_UP => b.at = (b.at + n - 1) % n,
                    VK_DOWN => b.at = (b.at + 1) % n,
                    VK_RETURN if b.at == binds::ROWS.len() => self.binds = None,
                    VK_LEFT | VK_RIGHT if sensitivity => {
                        self.note = match b.sensitivity(if vk == VK_LEFT { -1 } else { 1 }) {
                            Some(v) => format!("MOUSE SENSITIVITY: {v}"),
                            None => "COULD NOT SAVE BINDINGS.INI".to_owned(),
                        };
                    }
                    VK_RETURN if !sensitivity => {
                        let label = binds::ROWS[b.at].1;
                        b.listen();
                        self.note = format!("PRESS A KEY OR MOUSE BUTTON: {label}");
                    }
                    _ => {}
                }
            }
            self.changed = true;
            pending_hit = cursor.and_then(|pos| self.hit_test(pos));
            continue;
        }
        match vk {
            VK_UP => self.at = self.step(-1),
            VK_DOWN => self.at = self.step(1),
            VK_LEFT | VK_RIGHT if ITEMS.get(self.at).is_some_and(|i| i.var != BINDS) =>
                self.change_and_save(self.at, if vk == VK_LEFT { -1 } else { 1 }),
            VK_RETURN if ITEMS.get(self.at).is_some_and(|i| i.var == BINDS) => self.open_bindings(),
            VK_RETURN if self.at < ITEMS.len() => self.change_and_save(self.at, 1),
            VK_RETURN => self.activate_action(self.at - ITEMS.len(), confirmed),
            _ => {}
        }
        self.changed = true;
        pending_hit = cursor.and_then(|pos| self.hit_test(pos));
    }
    if Self::open() {
        let notches = crate::take_settings_menu_wheel_notches();
        if notches != 0 {
            self.scroll(notches);
        }
    }
    if toggles != 0 {
        PAD_TOGGLES.fetch_sub(toggles, Ordering::Release);
    }
    self.hear_binding();
}

pub(crate) fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, size: (u32, u32), format: DXGI_FORMAT) {
    self.backbuffer = size;
    // Our own copies are not part of a recorded frame.
    #[cfg(feature = "diagnostics")]
    let _ours = crate::replay::record::unrecorded();
    let target = Target { host, list, back, format };
    if Self::open() {
        let Some(geometry) = Geometry::new(size) else { return };
        let mut overlay = std::mem::take(&mut self.overlay);
        if overlay.draw(&target, geometry, self.changed,
                        || Canvas::menu(geometry.size, &self.view())) {
            self.changed = false;
        }
        self.overlay = overlay;
    } else if let Some(text) = fps_line() {
        let height = (size.1 / 39).clamp(16, 64);
        let width = (height * 8).min(size.0);
        if width < 24 || height > size.1 { return; }
        let geometry = Geometry { origin: (0, 0), size: (width, height) };
        let dirty = self.fps_text != text;
        if self.fps_overlay.draw(&target, geometry, dirty,
                                 || Canvas::counter(geometry.size, &text)) {
            self.fps_text = text;
        }
    }
}
}

impl Menu {
pub(crate) fn view(&self) -> Page<'_> {
        if let Some(environment) = &self.environment { return environment.view(); }
        let (first, visible, total) = self.visible_rows();
        let category = self.category();
        let mut page = Page {
            category, title: "", rows: Vec::new(), first, total,
            about: String::new(), note: &self.note, empty: "", back: true, help: "",
        };
        if let Some(mods) = &self.mods {
            page.rows = visible.into_iter().map(|row| mods.row(row)).collect();
            page.about = if mods.catalog.packages.is_empty() {
                "Put packages in mods/lua, mods/companions or mods/models.".into()
            } else {
                "Select a package to enable or disable it for the next start.".into()
            };
            page.note = mods.note();
        } else if self.picking {
            page.title = "Import save";
            page.about = ABOUT_PICK.join(" ");
            if self.imports.is_empty() { page.empty = PICK_NONE; }
            page.rows = visible.into_iter().map(|row| Row::action(
                self.imports.get(row).map_or_else(|| PICK_BACK.to_owned(), String::clone),
                self.import_at == row,
            )).collect();
        } else if let Some(b) = &self.binds {
            page.title = "Key bindings";
            page.about = ABOUT_BINDS.join(" ");
            page.rows = visible.into_iter().map(|row| {
                let Some(&(name, label)) = binds::ROWS.get(row) else {
                    return Row::action(BINDS_BACK.into(), b.at == row);
                };
                let value = b.value(name);
                Row {
                    label: label.to_owned(),
                    value: if value.is_empty() { "None".into() } else { value },
                    state: "Live",
                    control: if name == binds::SENSITIVITY { Control::Choice } else { Control::Action },
                    selected: b.at == row,
                }
            }).collect();
        } else {
            page.back = false;
            page.about = self.about(std::env::var_os("VICTORY_STREAMLINE_DIR").is_some()).join(" ");
            page.rows = visible.into_iter().map(|row| self.setting_row(row)).collect();
        }
        page
    }
}
