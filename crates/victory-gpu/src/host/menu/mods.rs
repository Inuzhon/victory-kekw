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
mod tests;
