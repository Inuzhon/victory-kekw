use super::{Control, Row};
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

    pub(super) fn row(&self, index: usize) -> Row {
        let Some(package) = self.catalog.packages.get(index) else {
            return Row::action("Back to Settings".into(), index == self.at);
        };
        let kind = match package.kind {
            Kind::Lua => "Lua",
            Kind::Native => "DLL",
            Kind::Model => "MODEL",
        };
        Row {
            label: format!("{} · {kind}", package.name),
            value: if package.enabled { "On" } else { "Off" }.into(),
            state: "On restart",
            control: Control::Choice,
            selected: index == self.at,
        }
    }

    pub(super) fn note(&self) -> &str {
        &self.note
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
        menu.mods = Some(Page::new(Catalog::discover(layout.clone()).unwrap()));
        assert_eq!(menu.category(), super::super::Category::Mods);
        assert_eq!(menu.visible_rows().1, [0, 1]);
        let view = menu.view();
        assert_eq!(view.rows[0].label, "hello · Lua");
        assert_eq!(view.rows[0].value, "On");
        assert_eq!(view.rows[0].state, "On restart");
        menu.handle_left_click(Some(super::super::Hit::Row(0, -1)));
        assert_eq!(menu.view().rows[0].value, "Off");
        assert_eq!(menu.view().note, "SAVED. APPLIES AT THE NEXT START");
        assert!(!Catalog::discover(layout).unwrap().packages[0].enabled);
        menu.scroll(-1);
        assert_eq!(menu.mods.as_ref().unwrap().at, 1);
        menu.handle_left_click(Some(super::super::Hit::Row(1, 0)));
        assert!(menu.mods.is_none());
    }

    #[test]
    fn model_packages_need_an_explicit_choice_that_persists() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::at(temp.path(), &temp.path().join("bin"));
        let model = layout.root.join("models/Roadster");
        fs::create_dir_all(&model).unwrap();
        fs::write(model.join("model.json"), "{}").unwrap();
        fs::write(layout.root.join("profile.json"), r#"{"version":1,"disabled":["lua/hello"]}"#).unwrap();

        let mut page = Page::new(Catalog::discover(layout.clone()).unwrap());
        assert_eq!(page.row(0).label, "Roadster · MODEL");
        assert_eq!(page.row(0).value, "Off");
        page.activate(None);
        assert_eq!(page.row(0).value, "On");
        let mut restarted = Page::new(Catalog::discover(layout.clone()).unwrap());
        assert_eq!(restarted.row(0).value, "On");
        assert_eq!(restarted.catalog.disabled_lua_packages().collect::<Vec<_>>(), ["hello"]);
        restarted.activate(None);
        assert_eq!(Page::new(Catalog::discover(layout).unwrap()).row(0).value, "Off");
    }

    #[test]
    fn empty_list_and_save_failure_show_english_messages() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::at(temp.path(), &temp.path().join("bin"));
        let empty = Page::new(Catalog::discover(layout.clone()).unwrap());
        assert_eq!(empty.row(0).label, "Back to Settings");

        fs::create_dir_all(&layout.lua).unwrap();
        fs::write(layout.lua.join("example.zip"), []).unwrap();
        let mut page = Page::new(Catalog::discover(layout.clone()).unwrap());
        fs::write(layout.root.join("profile.json"), "invalid").unwrap();
        page.activate(Some(false));
        assert!(page.catalog.packages[0].enabled);
        assert_eq!(page.note(), "COULD NOT SAVE MOD PROFILE");
    }
}
