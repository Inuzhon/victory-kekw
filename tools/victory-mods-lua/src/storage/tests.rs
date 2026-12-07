use super::*;

fn temp_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("palmhook-storage-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn names_cannot_leave_the_folder() {
    for good in ["spot.json", "a", "best_run-2", "x.y"] {
        assert!(valid_name(good), "{good}");
    }
    for bad in [
        "", ".", "..", "../x", "a/b", "a\\b", "C:x", "a.b.c", ".hidden", "trail.", "sp ace",
        "ü",
    ] {
        assert!(!valid_name(bad), "{bad}");
    }
    assert!(!valid_name(&"a".repeat(MAX_NAME + 1)));
}

#[test]
fn saves_loads_replaces_and_removes() {
    let dir = temp_dir("roundtrip");
    assert_eq!(load(&dir, "spot.json").unwrap(), None);
    save(&dir, "spot.json", b"{\"x\":1}").unwrap();
    assert_eq!(
        load(&dir, "spot.json").unwrap().as_deref(),
        Some(&b"{\"x\":1}"[..])
    );
    save(&dir, "spot.json", b"two").unwrap();
    assert_eq!(
        load(&dir, "spot.json").unwrap().as_deref(),
        Some(&b"two"[..])
    );
    assert!(remove(&dir, "spot.json").unwrap());
    assert!(!remove(&dir, "spot.json").unwrap());
    assert!(save(&dir, "../escape", b"x").is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn limits_hold() {
    let dir = temp_dir("limits");
    assert!(
        save(&dir, "big", &vec![0; MAX_FILE_BYTES + 1])
            .unwrap_err()
            .contains("more than")
    );
    for i in 0..MAX_FILES {
        save(&dir, &format!("f{i}"), b"x").unwrap();
    }
    assert!(
        save(&dir, "one_more", b"x")
            .unwrap_err()
            .contains("at most")
    );
    // Replacing an existing file is still allowed at the limit.
    save(&dir, "f0", b"y").unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_data_folder_sits_beside_the_lua_folder() {
    assert_eq!(
        data_dir(Path::new("mods/lua"), "bench"),
        Path::new("mods/lua-data/bench")
    );
}
