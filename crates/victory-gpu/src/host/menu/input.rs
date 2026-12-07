use super::super::*;
use super::*;

impl Menu {
/// Queries the foreground window cursor and maps it to swap-chain coordinates `(bx, by)`.
pub(super) fn cursor(&self) -> Option<(u32, u32)> {
    let (width, height) = self.backbuffer;
    if width == 0 || height == 0 {
        return None;
    }
    // SAFETY: plain window and cursor queries against the foreground window.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut process = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut process));
        if process != std::process::id() {
            return None;
        }
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() || !ScreenToClient(hwnd, &mut pt).as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        if GetClientRect(hwnd, &mut rect).is_err() {
            return None;
        }
        client_to_backbuffer(pt.x, pt.y, rect.right - rect.left, rect.bottom - rect.top, width, height)
    }
}

pub(super) fn hit_test(&self, pos: (u32, u32)) -> Option<Hit> {
    Geometry::new(self.backbuffer)?.hit(pos, &self.visible_rows().1)
}

/// Updates hover selection only when the cursor actually moved (`!= last_cursor`).
pub(super) fn handle_hover(&mut self, cursor: Option<(u32, u32)>) -> Option<Hit> {
    if self.binds.as_ref().is_some_and(|b| b.waiting.is_some())
        || self.environment.as_ref().is_some_and(environment::Environment::editing) {
        return None;
    }
    let Some(pos) = cursor else {
        self.last_cursor = None;
        return None;
    };
    let hit = self.hit_test(pos);
    if self.last_cursor != Some(pos) {
        self.last_cursor = Some(pos);
        if let Some(Hit::Row(row, _)) = hit {
            let row_changed = if let Some(page) = &mut self.environment {
                let changed = page.at != row;
                page.at = row;
                changed
            } else if let Some(page) = &mut self.mods {
                let changed = page.at != row;
                page.at = row;
                changed
            } else if self.picking {
                let changed = self.import_at != row;
                self.import_at = row;
                changed
            } else if let Some(b) = self.binds.as_mut() {
                let changed = b.at != row;
                b.at = row;
                changed
            } else {
                let changed = self.at != row;
                self.at = row;
                changed
            };
            if row_changed {
                if [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str()) {
                    self.note.clear();
                }
                self.changed = true;
            }
        }
    }
    hit
}

/// Runs Enter / Left-Click logic in `picking` mode for the selected `import_at`.
pub(super) fn activate_pick(&mut self, confirmed: bool) {
    if self.import_at >= self.imports.len() {
        self.picking = false;
        self.note.clear();
    } else if !confirmed {
        self.note = CONFIRM_IMPORT.to_owned();
    } else {
        self.import_save();
    }
}

/// Runs Enter / Left-Click logic for main-menu action index `action` (`0..ACTIONS.len()`).
pub(super) fn activate_action(&mut self, action: usize, confirmed: bool) {
    match action {
        ENVIRONMENT => {
            let path = env_path(victory_core::envfile::ACTIVE_PATH)
                .or_else(|| victory_home().map(|home| home.join(".env")));
            match path.map(environment::Environment::open).transpose() {
                Ok(Some(page)) => { self.environment = Some(page); self.note.clear(); }
                Ok(None) => self.note = "NO LOCATION FOR .ENV".into(),
                Err(error) => {
                    tracing::warn!(%error, "could not read .env");
                    self.note = format!("Could not open .env: {error}");
                }
            }
        }
        MODS => match mods::Page::open() {
            Ok(page) => { self.mods = Some(page); self.note.clear(); }
            Err(error) => {
                tracing::warn!(%error, "could not read mod profile");
                self.note = "COULD NOT READ MOD PROFILE. SEE GAME LOG".into();
            }
        },
        SAVE_RESTART => {
            if self.save() {
                self.restart(Then::Play);
            }
        }
        SAVE_NEXT => {
            self.save();
        }
        SAVE_QUIT => {
            if self.save() {
                tracing::info!("settings menu: saved, closing the game");
                crate::run_trace::finish();
                // Ended at once, as a restart ends it (`restart_as` says why).
                // SAFETY: this process, with nothing of its own left to save.
                #[cfg(windows)]
                unsafe {
                    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
                    TerminateProcess(GetCurrentProcess(), 0);
                }
                std::process::exit(0);
            }
        }
        PRELOAD if !confirmed => self.note = CONFIRM_PRELOAD.to_owned(),
        PRELOAD => {
            if self.save() {
                self.restart(Then::Preload);
            }
        }
        CLEAR if !confirmed => self.note = CONFIRM_CLEAR.to_owned(),
        CLEAR => {
            if self.save() {
                self.restart(Then::ClearShaders);
            }
        }
        RESET => self.reset(),
        EXPORT => self.export_save(),
        IMPORT => {
            self.read_imports();
            self.import_at = 0;
            self.picking = true;
        }
        _ => self.close_menu(),
    }
}

/// Handles a Left-Click at optional box hit `hit`.
pub(super) fn handle_left_click(&mut self, hit: Option<Hit>) {
    if self.binds.as_ref().is_some_and(|b| b.waiting.is_some())
        || self.environment.as_ref().is_some_and(environment::Environment::editing) {
        return;
    }
    let confirmed = [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str());
    if confirmed {
        self.note.clear();
    }
    let (row, step) = match hit {
        Some(Hit::Category(category)) => {
            if self.category() != category || self.binds.is_some() || self.picking {
                self.select_category(category);
            } else if confirmed {
                self.changed = true;
            }
            return;
        }
        Some(Hit::Close) => { self.close_menu(); return; }
        Some(Hit::Row(row, step)) => (row, step),
        None => { self.changed |= confirmed; return; }
    };
    if let Some(page) = &mut self.environment {
        page.at = row;
        page.select();
        ENV_EDITOR_OPEN.store(page.editing(), Ordering::Release);
    } else if let Some(page) = &mut self.mods {
        page.at = row;
        let state = (step != 0).then_some(step > 0);
        if page.activate(state) { self.mods = None; }
    } else if self.picking {
        let same_row = self.import_at == row;
        self.import_at = row;
        self.activate_pick(confirmed && same_row);
    } else if let Some(b) = self.binds.as_mut() {
        b.at = row;
        if row == binds::ROWS.len() {
            self.binds = None;
            self.note.clear();
        } else if binds::ROWS[row].0 == binds::SENSITIVITY {
            if step != 0 {
                self.note = match b.sensitivity(step) {
                    Some(v) => format!("MOUSE SENSITIVITY: {v}"),
                    None => "COULD NOT SAVE BINDINGS.INI".to_owned(),
                };
            }
        } else {
            b.listen();
            self.note = format!("PRESS A KEY OR MOUSE BUTTON: {}", binds::ROWS[row].1);
        }
    } else {
        let same_row = self.at == row;
        self.at = row;
        if row >= ITEMS.len() {
            self.activate_action(row - ITEMS.len(), confirmed && same_row);
        } else if ITEMS[row].var == BINDS {
            self.open_bindings();
        } else if step != 0 {
            self.change_and_save(row, step);
        }
    }
    self.changed = true;
}

pub(super) fn open_bindings(&mut self) {
    self.binds = binds::Binds::open();
    self.note = if self.binds.is_some() { String::new() } else { BINDS_OFF.to_owned() };
}

/// Handles a Right-Click while the menu is open (back from binds/picking, or close main menu).
pub(super) fn handle_right_click(&mut self) {
    if self.binds.as_ref().is_some_and(|b| b.waiting.is_some()) {
        return;
    }
    if let Some(page) = &mut self.environment && page.editing() {
        page.key(VK_ESCAPE);
        ENV_EDITOR_OPEN.store(false, Ordering::Release);
        self.changed = true;
    } else if self.mods.take().is_some() || self.binds.take().is_some() {
        self.note.clear();
        self.changed = true;
    } else if self.picking {
        self.picking = false;
        self.note.clear();
        self.changed = true;
    } else {
        self.close_menu();
    }
}

/// Steps selection by `notches` wheel clicks (positive = up, negative = down).
pub(super) fn scroll(&mut self, notches: i32) {
    if notches == 0 || self.binds.as_ref().is_some_and(|b| b.waiting.is_some()) {
        return;
    }
    let dir = if notches > 0 { -1 } else { 1 };
    let count = notches.unsigned_abs().min(64);
    for _ in 0..count {
        if let Some(page) = &mut self.environment {
            page.step(dir);
        } else if let Some(page) = &mut self.mods {
            page.step(dir);
        } else if self.picking {
            let n = self.imports.len() + 1;
            self.import_at = (self.import_at as isize + dir).rem_euclid(n as isize) as usize;
        } else if let Some(b) = self.binds.as_mut() {
            let n = binds::ROWS.len() + 1;
            b.at = (b.at as isize + dir).rem_euclid(n as isize) as usize;
        } else {
            self.at = self.step(dir);
        }
    }
    if [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str()) {
        self.note.clear();
    }
    self.changed = true;
}
}
