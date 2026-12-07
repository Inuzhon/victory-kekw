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
