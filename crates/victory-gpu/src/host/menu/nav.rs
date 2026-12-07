use super::super::*;
use super::*;

impl Menu {
pub(crate) fn new() -> Menu {
    // Start the key thread now: F1 must be seen while the menu is closed.
    watch_keys();
    // `VICTORY_MENU_OPEN=1`: shown from the start (to look at it in a run nobody presses keys in).
    if std::env::var_os("VICTORY_MENU_OPEN").is_some_and(|v| v == "1") {
        crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
    }
    let values: Vec<String> = ITEMS
        .iter()
        .map(|i| {
            let v = hud_value(i.var).map_or_else(|| get(i.var), str::to_owned);
            if i.var == "VICTORY_VEHICLE_AUTO_CENTER" && v != "1" {
                String::new()
            } else {
                v
            }
        })
        .collect();
    let mut menu = Menu {
        started: values.clone(), launched: values.clone(), values, at: 0,
        note: String::new(), changed: true, overlay: Overlay::default(),
        fps_overlay: Overlay::default(), fps_text: String::new(),
        imports: Vec::new(), import_at: 0, picking: false, binds: None, mods: None, environment: None,
        window: 0, backbuffer: (0, 0), last_cursor: None, hud: [None; 3],
    };
    menu.select_category(Category::Display);
    menu
}

pub(super) fn open() -> bool {
    crate::SETTINGS_MENU_OPEN.load(Ordering::Relaxed)
}

/// The value of the setting `var` as the menu holds it now.
pub(super) fn value(&self, var: &str) -> &str {
    ITEMS.iter().position(|i| i.var == var).map_or("", |i| self.values[i].as_str())
}

pub(super) fn window_mode(&self) -> usize {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetPropW;
    if self.window == 0 { return 0; }
    // SAFETY: plain query on the root window associated with the presenter.
    unsafe { GetPropW(self.window as _, crate::SETTINGS_DISPLAY_MODE_PROP) as usize }
}

pub(super) fn is_live(&self, item: &Item) -> bool {
    live(item) || item.var == WINDOW_MODE && self.window_mode() != 0
}

/// Row `row` is left out: the picture row of the console not picked.
pub(super) fn hidden(&self, row: usize) -> bool {
    let series_s = self.value(CONSOLE) == "series-s";
    ITEMS.get(row).is_some_and(|i| if series_s { i.var == X_RES } else { i.var == S_RES })
}

pub(super) fn select_category(&mut self, category: Category) {
    self.mods = None;
    self.environment = None;
    ENV_EDITOR_OPEN.store(false, Ordering::Release);
    self.binds = None;
    self.picking = false;
    self.note.clear();
    if category == Category::Mods {
        self.activate_action(MODS, false);
        if self.mods.is_none() {
            self.at = ITEMS.len() + MODS;
        }
    } else if category == Category::Environment {
        self.activate_action(ENVIRONMENT, false);
        if self.environment.is_none() {
            self.at = ITEMS.len() + ENVIRONMENT;
        }
    } else if let Some(first) = self.category_rows(category).first() {
        self.at = *first;
    }
    self.changed = true;
}

pub(super) fn category_rows(&self, category: Category) -> Vec<usize> {
    (0..ITEMS.len() + ACTIONS.len())
        .filter(|&row| category_of(row) == category && !self.hidden(row))
        .collect()
}

pub(super) fn rows(&self) -> Vec<usize> {
    self.category_rows(category_of(self.at))
}

pub(super) fn visible_rows(&self) -> (usize, Vec<usize>, usize) {
    if let Some(environment) = &self.environment { return environment.visible(); }
    let (at, rows) = if let Some(page) = &self.mods {
        (page.at, (0..=page.catalog.packages.len()).collect::<Vec<_>>())
    } else if self.picking {
        (self.import_at, (0..=self.imports.len()).collect())
    } else if let Some(b) = &self.binds {
        (b.at, (0..=binds::ROWS.len()).collect())
    } else {
        (self.at, self.rows())
    };
    let total = rows.len();
    let at = rows.iter().position(|&row| row == at).unwrap_or(0);
    let first = at.saturating_sub(ROWS / 2).min(total.saturating_sub(ROWS));
    (first, rows[first..(first + ROWS).min(total)].to_vec(), total)
}

/// The row shown `step` (+1 / -1) from the one picked, round the ends.
pub(super) fn step(&self, step: isize) -> usize {
    let rows = self.rows();
    let n = rows.len() as isize;
    match rows.iter().position(|r| *r == self.at) {
        Some(p) => rows[(p as isize + step).rem_euclid(n) as usize],
        None => rows.iter().copied().find(|r| *r > self.at).unwrap_or(rows[0]),
    }
}

pub(super) fn setting_row(&self, row: usize) -> Row {
    let selected = row == self.at;
    let Some(item) = ITEMS.get(row) else {
        return Row::action(ACTIONS[row - ITEMS.len()].to_owned(), selected);
    };
    if item.var == BINDS {
        return Row::action(item.label.to_owned(), selected);
    }
    let state = if self.is_live(item) { "Live" }
        else if self.values[row] != self.launched[row] { "Restart required" }
        else { "On restart" };
    Row {
        label: item.label.to_owned(), value: shown_value(item, self.current_value(row)),
        state, control: Control::Choice, selected,
    }
}

pub(super) fn about(&self, streamline_configured: bool) -> [&'static str; 3] {
    let Some(item) = ITEMS.get(self.at) else {
        return match self.at - ITEMS.len() {
            MODS => ABOUT_MODS,
            ENVIRONMENT => ABOUT_ENVIRONMENT,
            PRELOAD => ABOUT_PRELOAD,
            CLEAR => ABOUT_CLEAR,
            EXPORT => ABOUT_EXPORT,
            IMPORT => ABOUT_IMPORT,
            SAVE_RESTART => ABOUT_SAVE_RESTART,
            SAVE_NEXT => ABOUT_SAVE_NEXT,
            SAVE_QUIT => ABOUT_SAVE_QUIT,
            RESET => ABOUT_RESET,
            CLOSE => ABOUT_CLOSE,
            _ => ["", "", ""],
        };
    };
    match item.var {
        DLSS if !matches!(self.values[self.at].as_str(), "" | "off") && !streamline_configured => ABOUT_NO_DLSS,
        FRAMEGEN if !live(item) && !matches!(self.values[self.at].as_str(), "" | "0") => ABOUT_FRAMEGEN_RESTART,
        _ => about_item(item.var),
    }
}

/// While a binding waits for its key: the key or button pressed is written.
pub(super) fn hear_binding(&mut self) {
    let Some(b) = self.binds.as_mut() else { return };
    let vk = match b.heard() {
        binds::Heard::Key(vk) => vk,
        binds::Heard::Lost => {
            self.note = BINDS_LOST.to_owned();
            self.changed = true;
            return;
        }
        binds::Heard::Nothing => return,
    };
    let (name, label) = binds::ROWS[b.at];
    let key = binds::name(vk);
    self.note = if b.set(name, &key) { format!("{label}: {}", key.to_ascii_uppercase()) } else { "COULD NOT SAVE BINDINGS.INI".to_owned() };
    self.changed = true;
}

/// Changes item `i` by `step` (+1 / -1) through its values, and the one it started with if
/// the list lacks it (set by hand, as `VICTORY_AMBIENT=1.5`): after the last one.
pub(super) fn change(&mut self, i: usize, step: isize) -> bool {
    let item = &ITEMS[i];
    let listed = setting_values(item);
    let own = self.launched.get(i).filter(|v| index_of(item, v).is_none());
    let n = (listed.len() + usize::from(own.is_some())) as isize;
    let current = self.current_value(i);
    let now = index_of(item, current).filter(|&j| j < listed.len())
        .or_else(|| own.is_some_and(|v| v == current).then_some(listed.len()))
        .map_or(-1, |x| x as isize);
    let mut next = if now < 0 { if step > 0 { 0 } else { n - 1 } } else { (now + step).rem_euclid(n) };
    // No DLAA on Series S (`S_MODES`): the DLSS line goes past it.
    if item.var == DLSS && listed.get(next as usize).is_some_and(|(v, _)| *v == "dlaa") && self.value(CONSOLE) == "series-s" {
        next = (next + step.signum()).rem_euclid(n);
    }
    // Past the list: `own`, the only value there.
    self.values[i] = listed.get(next as usize).map_or_else(|| own.cloned().unwrap_or_default(), |(v, _)| (*v).to_owned());
    let applied = self.is_live(item) && self.apply_live(i);
    self.note.clear();
    if item.var == FRAMEGEN && !live(item) && !matches!(self.values[i].as_str(), "" | "0") {
        "RESTART REQUIRED TO ENABLE FRAME GENERATION".clone_into(&mut self.note);
    }
    self.match_series_s(item.var);
    applied
}

pub(super) fn current_value(&self, row: usize) -> &str {
    let item = &ITEMS[row];
    let value = self.values[row].as_str();
    if item.var == FRAMEGEN && setting_values(item).len() == 2 && !matches!(value, "" | "0") {
        "2"
    } else {
        hud_value(item.var).unwrap_or(value)
    }
}

/// On Series S the scene's size and DLSS's mode are one choice: a change of either
/// (`changed`) sets the other. DLSS off is the game's 720, and 720 picked leaves it off.
pub(super) fn match_series_s(&mut self, changed: &str) {
    let (Some(dlss), Some(res)) = (ITEMS.iter().position(|i| i.var == DLSS), ITEMS.iter().position(|i| i.var == S_RES)) else {
        return;
    };
    if self.value(CONSOLE) != "series-s" {
        return;
    }
    // DLAA, picked on Series X before the console changed: the game's 720 at quality.
    if self.values[dlss] == "dlaa" {
        "quality".clone_into(&mut self.values[dlss]);
        "720".clone_into(&mut self.values[res]);
        return;
    }
    let off = matches!(self.values[dlss].as_str(), "" | "off");
    if changed == DLSS {
        let size = S_MODES.iter().find(|(_, m)| *m == self.values[dlss]).map_or("720", |(s, _)| *s);
        size.clone_into(&mut self.values[res]);
    } else if changed == S_RES
        && !(off && self.values[res] == "720")
        && let Some((_, mode)) = S_MODES.iter().find(|(s, _)| *s == self.values[res])
    {
        (*mode).clone_into(&mut self.values[dlss]);
    }
}

/// A setting the build reads at each use: changed in this run's environment at once.
pub(super) fn apply_live(&self, i: usize) -> bool {
    let (var, value) = (ITEMS[i].var, &self.values[i]);
    if var == WINDOW_MODE {
        use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;
        let mode = match value.as_str() { "1" => 2, "stretch" => 3, _ => 1 };
        // SAFETY: the title's procedure consumes this scalar request on its owner thread.
        return unsafe { PostMessageW(self.window as _, crate::SETTINGS_DISPLAY_MODE_MESSAGE, mode, 0) != 0 };
    }
    // SAFETY: the variables changed here are read by this build with
    // std::env::var at each use; Windows' environment block is locked by
    // the process heap's routines, and std holds its own lock.
    unsafe {
        if value.is_empty() {
            std::env::remove_var(var);
        } else {
            std::env::set_var(var, value);
        }
    }
    match var {
        // Off (0) or the frames shown for each one rendered, from the next present on.
        "VICTORY_MENU_FRAMEGEN" => crate::streamline::set_framegen(value.parse().unwrap_or(0)),
        "VICTORY_FPS_LINE" => fps_line_on().store(value != "0", Ordering::Relaxed),
        "VICTORY_PANEL" => super::super::panel::shown().store(value == "1", Ordering::Relaxed),
        "VICTORY_ADVISOR" => super::super::panel::advisor_shown().store(value == "1", Ordering::Relaxed),
        _ => {}
    }
    true
}
}

impl Menu {
pub(crate) fn category(&self) -> Category {
        if self.mods.is_some() { Category::Mods }
        else if self.environment.is_some() { Category::Environment }
        else { category_of(self.at) }
    }
}
