use super::{COLUMNS, LINES, ROWS};
use victory_mods::{Catalog, Kind, Layout};

pub(super) const TITLE: &str = "MODS";

pub(super) struct Page {
    pub(super) catalog: Catalog,
    pub(super) at: usize,
    note: String,
}

impl Page {
    pub(super) fn open() -> anyhow::Result<Self> {
        Ok(Self::new(Catalog::discover(Layout::current()?)?))
    }

    fn new(catalog: Catalog) -> Self {
        Self {
            catalog,
            at: 0,
            note: String::new(),
        }
    }

    pub(super) fn visible(&self) -> std::ops::Range<usize> {
        let count = self.catalog.packages.len() + 1;
        let start = self
            .at
            .saturating_sub(ROWS / 2)
            .min(count.saturating_sub(ROWS));
        start..(start + ROWS).min(count)
    }

    pub(super) fn step(&mut self, step: isize) {
        let count = self.catalog.packages.len() + 1;
        self.at = (self.at as isize + step).rem_euclid(count as isize) as usize;
    }

    /// True when the player chose Back.
    pub(super) fn activate(&mut self, state: Option<bool>) -> bool {
        let Some(pkg) = self.catalog.packages.get(self.at) else {
            return true;
        };
        let enabled = state.unwrap_or(!pkg.enabled);
        if enabled != pkg.enabled {
            self.note = match self.catalog.set_enabled(self.at, enabled) {
                Ok(()) => "SAVED. APPLIES AT THE NEXT START".into(),
                Err(error) => {
                    tracing::warn!(%error, "could not save mod profile");
                    "COULD NOT SAVE MOD PROFILE".into()
                }
            };
        }
        false
    }

    pub(super) fn lines(&self) -> Vec<String> {
        let mut lines = vec![
            TITLE.into(),
            "ENTER / A  TOGGLE      ESC / B  BACK".into(),
            String::new(),
        ];
        for i in self.visible() {
            let cursor = if i == self.at { '>' } else { ' ' };
            lines.push(match self.catalog.packages.get(i) {
                Some(pkg) => {
                    let kind = if pkg.kind == Kind::Lua { "LUA" } else { "DLL" };
                    let state = if pkg.enabled { "ON" } else { "OFF" };
                    format!("{cursor} {state:<3}  {kind}  {}", pkg.name)
                        .chars()
                        .take(COLUMNS as usize)
                        .collect()
                }
                None => format!("{cursor} BACK"),
            });
        }
        lines.resize(3 + ROWS + 1, String::new());
        lines.push(if self.catalog.packages.is_empty() {
            "NO MODS FOUND".into()
        } else {
            format!(
                "ENABLED AT NEXT START  {} / {}",
                self.catalog.packages.iter().filter(|p| p.enabled).count(),
                self.catalog.packages.len()
            )
        });
        lines.push("LUA  MODS/LUA      DLL  MODS/COMPANIONS".into());
        lines.push(String::new());
        lines.push(self.note.clone());
        lines.push(String::new());
        debug_assert_eq!(lines.len(), LINES as usize);
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn package_choice_applies_next_start_and_back_is_clickable() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::at(temp.path(), &temp.path().join("bin"));
        let package = layout.lua.join("hello");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("mod.json"), "{}").unwrap();
        let mut menu = super::super::tests::blank_menu();
        let main = menu.rows();
        assert!(
            main.iter()
                .take(6)
                .any(|&r| r == super::super::ITEMS.len() + super::super::MODS)
        );
        assert_eq!(super::super::ACTIONS[super::super::MODS], "MODS");
        menu.mods = Some(Page::new(Catalog::discover(layout.clone()).unwrap()));
        assert_eq!(menu.visible_layout(), (3, vec![0, 1]));
        let lines = menu.lines();
        assert_eq!(lines[0], "MODS");
        assert!(lines[1].contains("TOGGLE"));
        assert_eq!(lines[3], "> ON   LUA  hello");
        assert!(
            lines
                .iter()
                .any(|line| line == "ENABLED AT NEXT START  1 / 1")
        );
        menu.handle_left_click(Some(super::super::BoxHit { row: 0, col: 4 }));
        let lines = menu.lines();
        assert_eq!(lines[3], "> OFF  LUA  hello");
        assert!(
            lines
                .iter()
                .any(|line| line == "ENABLED AT NEXT START  0 / 1")
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "SAVED. APPLIES AT THE NEXT START")
        );
        assert!(!Catalog::discover(layout).unwrap().packages[0].enabled);
        for line in lines {
            assert!(line.is_ascii());
            assert!(line.chars().count() <= COLUMNS as usize);
            assert!(
                line.chars()
                    .all(|c| super::super::super::font::menu_glyph(c)
                        != super::super::super::font::glyph(b'#'))
            );
        }
        menu.scroll(-1);
        assert_eq!(menu.mods.as_ref().unwrap().at, 1);
        menu.handle_left_click(Some(super::super::BoxHit { row: 1, col: 4 }));
        assert!(menu.mods.is_none());
    }

    #[test]
    fn empty_list_and_save_failure_show_english_messages() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::at(temp.path(), &temp.path().join("bin"));
        let empty = Page::new(Catalog::discover(layout.clone()).unwrap()).lines();
        assert_eq!(empty[3], "> BACK");
        assert!(empty.iter().any(|line| line == "NO MODS FOUND"));

        fs::create_dir_all(&layout.lua).unwrap();
        fs::write(layout.lua.join("example.zip"), []).unwrap();
        let mut page = Page::new(Catalog::discover(layout.clone()).unwrap());
        fs::write(layout.root.join("profile.json"), "invalid").unwrap();
        page.activate(Some(false));
        assert!(page.catalog.packages[0].enabled);
        assert!(
            page.lines()
                .iter()
                .any(|line| line == "COULD NOT SAVE MOD PROFILE")
        );
    }
}
