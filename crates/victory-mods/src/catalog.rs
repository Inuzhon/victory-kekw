use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::models::MANIFEST;

pub const LUA_DLL: &str = "victory_mods_lua.dll";

#[derive(Clone, Debug)]
pub struct Layout {
    pub root: PathBuf,
    pub lua: PathBuf,
    pub extra_lua: Option<PathBuf>,
    pub runtime: PathBuf,
    native_dirs: Vec<PathBuf>,
    extra: Vec<PathBuf>,
}

fn setting(keys: &[&str]) -> Option<PathBuf> {
    keys.iter().find_map(|k| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
}

impl Layout {
    pub fn current() -> Result<Self> {
        let home = victory_core::config::home_override()
            .or_else(|| setting(&["LOCALAPPDATA"]).map(|base| base.join("victory")))
            .context("cannot find the mod profile; set VICTORY_HOME")?;
        let exe = std::env::current_exe()?;
        Ok(Self::configured(
            &home,
            exe.parent().context("missing program directory")?,
        ))
    }

    pub fn configured(home: &Path, bin: &Path) -> Self {
        let mut layout = Self::at(home, bin);
        if let Some(list) = setting(&["PALMHOOK_COMPANION", "VICTORY_COMPANION"]) {
            layout.extra = list
                .to_string_lossy()
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
            if let Some(folder) = layout
                .extra
                .iter()
                .find(|p| {
                    p.file_name()
                        .is_some_and(|s| s.eq_ignore_ascii_case("palmhook_lua.dll"))
                })
                .and_then(|p| p.parent())
            {
                layout.extra_lua = Some(folder.join("lua"));
            }
        }
        if let Some(dir) = setting(&["PALMHOOK_MODS_DIR", "VICTORY_MODS_DIR"]) {
            layout.lua = dir.join("lua");
            layout.extra_lua = None;
            layout.native_dirs = vec![dir, layout.root.join("companions")];
        }
        if let Some(dir) = setting(&["PALMHOOK_LUA_DIR", "VI_LUA_DIR"]) {
            layout.lua = dir;
            layout.extra_lua = None;
        }
        if let Some(dir) = setting(&["VICTORY_MODS_EXTRA_LUA_DIR"]) {
            layout.extra_lua = Some(dir);
        }
        layout
    }

    pub fn at(home: &Path, bin: &Path) -> Self {
        let root = home.join("mods");
        Self {
            lua: root.join("lua"),
            extra_lua: Some(bin.join("mods").join("lua")),
            native_dirs: vec![root.join("companions"), bin.join("mods")],
            extra: Vec::new(),
            runtime: bin.join(LUA_DLL),
            root,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Lua,
    Native,
    Model,
}

#[derive(Clone, Debug)]
pub struct Package {
    id: String,
    pub name: String,
    pub kind: Kind,
    pub path: PathBuf,
    pub enabled: bool,
}

#[derive(Serialize, Deserialize)]
struct Profile {
    version: u32,
    disabled: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    enabled_models: BTreeSet<String>,
}

impl Profile {
    fn read(root: &Path) -> Result<Self> {
        let file = root.join("profile.json");
        match File::open(&file) {
            Ok(reader) => {
                let profile: Self = serde_json::from_reader(reader)
                    .with_context(|| format!("reading {}", file.display()))?;
                ensure!(
                    profile.version == 1,
                    "unsupported mod profile version {}",
                    profile.version
                );
                Ok(profile)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Self {
                version: 1,
                disabled: BTreeSet::new(),
                enabled_models: BTreeSet::new(),
            }),
            Err(error) => Err(error).with_context(|| format!("opening {}", file.display())),
        }
    }
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
    match fs::read_dir(dir) {
        Ok(iter) => iter.map(|e| Ok(e?.path())).collect(),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("listing {}", dir.display())),
    }
}

fn extension(path: &Path, ext: &str) -> bool {
    path.extension()
        .is_some_and(|s| s.eq_ignore_ascii_case(ext))
}

pub struct Catalog {
    pub layout: Layout,
    pub packages: Vec<Package>,
    profile: Profile,
}

impl Catalog {
    pub fn discover(layout: Layout) -> Result<Self> {
        let profile = Profile::read(&layout.root)?;
        let mut packages = Vec::new();
        let mut lua_ids = BTreeSet::new();
        for dir in std::iter::once(&layout.lua).chain(layout.extra_lua.iter()) {
            for path in entries(dir)? {
                if !(path.is_dir() && path.join("mod.json").is_file()
                    || path.is_file() && extension(&path, "zip"))
                {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|s| s.to_str()).map(str::to_owned)
                else {
                    continue;
                };
                let id = format!("lua/{}", name.to_lowercase());
                if lua_ids.insert(id.clone()) {
                    packages.push(Package {
                        enabled: !profile.disabled.contains(&id),
                        id,
                        name,
                        kind: Kind::Lua,
                        path,
                    });
                }
            }
        }
        // A DLL can be present in a search directory and also explicitly named.
        // Keep the first occurrence in Palmhook's order, even with alternate case.
        let mut native = Vec::new();
        for dir in &layout.native_dirs {
            let mut paths = entries(dir)?;
            paths.retain(|p| p.is_file() && extension(p, "dll"));
            paths.sort_by_key(|p| p.to_string_lossy().to_lowercase());
            let source = if dir == &layout.root.join("companions") {
                "profile"
            } else {
                "palmhook"
            };
            native.extend(paths.into_iter().map(|p| (p, Some(source))));
        }
        native.extend(layout.extra.iter().cloned().map(|p| (p, None)));
        let mut seen = BTreeSet::new();
        for (path, source) in native {
            let Some(name) = path.file_name().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            // Both names denote the Lua runtime. Load the bundled ABI-compatible
            // version once, with the selected packages and the game's input provider.
            if name.eq_ignore_ascii_case(LUA_DLL) || name.eq_ignore_ascii_case("palmhook_lua.dll") {
                continue;
            }
            let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let absolute = canonical.to_string_lossy().to_lowercase();
            if seen.insert(absolute.clone()) {
                let id = match source {
                    Some(source) => format!("native/{source}/{}", name.to_lowercase()),
                    None => format!("native/path/{absolute}"),
                };
                packages.push(Package {
                    enabled: !profile.disabled.contains(&id),
                    id,
                    name,
                    kind: Kind::Native,
                    path: canonical,
                });
            }
        }
        // Preserve the ABI's native owner order. The Lua engine sorts its own files.
        let lua_count = packages.iter().take_while(|p| p.kind == Kind::Lua).count();
        packages[..lua_count].sort_by_key(|p| p.name.to_lowercase());
        let mut model_paths = entries(&layout.root.join("models"))?;
        model_paths.sort_by_key(|path| path.to_string_lossy().to_lowercase());
        for path in model_paths {
            if !path.is_dir() || !path.join(MANIFEST).is_file() {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|name| name.to_str()).map(str::to_owned) {
                let id = format!("model/{}", name.to_lowercase());
                packages.push(Package {
                    enabled: profile.enabled_models.contains(&id),
                    id,
                    name,
                    kind: Kind::Model,
                    path,
                });
            }
        }
        Ok(Self {
            layout,
            packages,
            profile,
        })
    }

    /// Also includes temporarily absent packages: a hot reinstall must respect F1.
    pub fn disabled_lua_packages(&self) -> impl Iterator<Item = &str> {
        self.profile
            .disabled
            .iter()
            .filter_map(|id| id.strip_prefix("lua/"))
    }

    /// Serialize with other game instances, merge just this choice, and only
    /// update the displayed state after the atomic replacement succeeds.
    pub fn set_enabled(&mut self, index: usize, enabled: bool) -> Result<()> {
        let package = self
            .packages
            .get_mut(index)
            .context("mod no longer listed")?;
        let root = &self.layout.root;
        fs::create_dir_all(root)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("profile.lock"))?;
        lock.lock()?;
        let mut profile = Profile::read(root)?;
        let (choices, record) = if package.kind == Kind::Model {
            (&mut profile.enabled_models, enabled)
        } else {
            (&mut profile.disabled, !enabled)
        };
        if record {
            choices.insert(package.id.clone());
        } else {
            choices.remove(&package.id);
        }
        let mut temp = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer_pretty(&mut temp, &profile)?;
        temp.write_all(b"\n")?;
        temp.as_file().sync_all()?;
        temp.persist(root.join("profile.json"))?;
        package.enabled = enabled;
        self.profile = profile;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(home: &Path) -> Layout {
        let layout = Layout::at(home, &home.join("bin"));
        let hello = layout.lua.join("hello");
        fs::create_dir_all(&hello).unwrap();
        fs::write(hello.join("mod.json"), "{}").unwrap();
        fs::write(layout.lua.join("map.ZIP"), []).unwrap();
        fs::create_dir(layout.lua.join("unrelated")).unwrap();
        fs::create_dir(&layout.native_dirs[0]).unwrap();
        fs::write(layout.native_dirs[0].join("sample.dll"), []).unwrap();
        layout
    }

    #[test]
    fn stale_menu_selections_merge_and_reach_the_next_launch() {
        let temp = tempfile::tempdir().unwrap();
        let layout = fixture(temp.path());
        let mut first = Catalog::discover(layout.clone()).unwrap();
        let mut second = Catalog::discover(layout.clone()).unwrap();
        assert_eq!(
            first
                .packages
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["hello", "map.ZIP", "sample.dll"]
        );
        first.set_enabled(0, false).unwrap();
        second.set_enabled(2, false).unwrap();
        let mut reloaded = Catalog::discover(layout.clone()).unwrap();
        let manifest = layout.lua.join("hello/mod.json");
        fs::remove_file(&manifest).unwrap();
        let without_hello = Catalog::discover(layout.clone()).unwrap();
        assert_eq!(
            without_hello.disabled_lua_packages().collect::<Vec<_>>(),
            ["hello"]
        );
        fs::write(manifest, "{}").unwrap();
        assert_eq!(
            reloaded
                .packages
                .iter()
                .map(|p| p.enabled)
                .collect::<Vec<_>>(),
            [false, true, false]
        );
        reloaded.set_enabled(0, true).unwrap();
        let reopened = Catalog::discover(layout).unwrap();
        assert!(reopened.packages[0].enabled);
        assert!(!reopened.packages[2].enabled);
    }

    #[test]
    fn failed_save_preserves_the_display_and_existing_profile() {
        let temp = tempfile::tempdir().unwrap();
        let layout = fixture(temp.path());
        let mut catalog = Catalog::discover(layout.clone()).unwrap();
        let profile = layout.root.join("profile.json");
        fs::write(&profile, b"broken").unwrap();
        assert!(catalog.set_enabled(0, false).is_err());
        assert!(catalog.packages[0].enabled);
        assert_eq!(fs::read(profile).unwrap(), b"broken");
    }

    #[test]
    fn shared_companion_and_legacy_lua_runtime_are_not_loaded_twice() {
        let temp = tempfile::tempdir().unwrap();
        let mut layout = fixture(temp.path());
        layout.extra.push(layout.native_dirs[0].join("sample.dll"));
        fs::write(layout.native_dirs[0].join("Palmhook_Lua.dll"), []).unwrap();
        let catalog = Catalog::discover(layout).unwrap();
        assert_eq!(
            catalog
                .packages
                .iter()
                .filter(|p| p.kind == Kind::Native)
                .count(),
            1
        );
    }

    #[test]
    fn existing_palmhook_lua_directory_and_player_packages_coexist() {
        let temp = tempfile::tempdir().unwrap();
        let layout = fixture(temp.path());
        let extra = layout.extra_lua.as_ref().unwrap();
        fs::create_dir_all(extra).unwrap();
        fs::write(extra.join("MAP.zip"), []).unwrap();
        fs::write(extra.join("racing.zip"), []).unwrap();
        let catalog = Catalog::discover(layout.clone()).unwrap();
        assert_eq!(catalog.packages.len(), 4);
        assert_eq!(catalog.packages[1].path, layout.lua.join("map.ZIP"));
        assert_eq!(catalog.packages[2].path, extra.join("racing.zip"));
    }
}
