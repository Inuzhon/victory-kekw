//! A Lua mod's own small files: `vi.save(name, text)` and `vi.load(name)`.
//!
//! Each mod gets one folder, `lua-data/<mod id>` beside the Lua mods folder (with the default layout,
//! `mods/lua-data/<id>`). It is outside the mod's own folder, so saving never triggers a hot reload, and
//! outside the DLL folder the host scans. A mod can reach nothing else: names are plain file names of
//! letters, digits, `-`, `_` and one `.`, so no path separator, drive or `..` can appear. Each file is
//! at most [`MAX_FILE_BYTES`], a mod keeps at most [`MAX_FILES`] files, and a write goes to a temporary
//! file first and then replaces the old one, so a crash mid-write never leaves half a file.

use std::path::{Path, PathBuf};

/// Largest file a mod may save.
pub(crate) const MAX_FILE_BYTES: usize = 1 << 20;
/// Most files one mod may keep.
pub(crate) const MAX_FILES: usize = 32;
/// Longest file name.
const MAX_NAME: usize = 64;

/// The data folder of the mod `id` for the Lua mods folder `lua_dir`.
pub(crate) fn data_dir(lua_dir: &Path, id: &str) -> PathBuf {
    let parent = lua_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    parent.join("lua-data").join(id)
}

/// Whether `name` is a file name a mod may use.
pub(crate) fn valid_name(name: &str) -> bool {
    let ok_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if name.is_empty() || name.len() > MAX_NAME || name.starts_with('.') || name.ends_with('.') {
        return false;
    }
    let mut parts = name.split('.');
    let stem = parts.next().unwrap_or("");
    let ext = parts.next();
    parts.next().is_none()
        && !stem.is_empty()
        && stem.chars().all(ok_char)
        && ext.is_none_or(|e| !e.is_empty() && e.chars().all(ok_char))
}

fn check(name: &str) -> Result<(), String> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(format!(
            "{name:?} is not a file name a mod may use: letters, digits, '-', '_' and one '.', at most {MAX_NAME} characters"
        ))
    }
}

/// Saves `bytes` as `name` in `dir`, replacing an older file of that name.
pub(crate) fn save(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    check(name)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "{} bytes is more than a saved file may hold ({MAX_FILE_BYTES})",
            bytes.len()
        ));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot make the mod's data folder: {e}"))?;
    let path = dir.join(name);
    if !path.exists() {
        let files = std::fs::read_dir(dir)
            .map_err(|e| format!("cannot read the mod's data folder: {e}"))?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_str().is_some_and(valid_name))
            .count();
        if files >= MAX_FILES {
            return Err(format!("a mod may keep at most {MAX_FILES} files"));
        }
    }
    let temp = dir.join(format!(".{name}.saving"));
    std::fs::write(&temp, bytes).map_err(|e| format!("cannot write {name}: {e}"))?;
    std::fs::rename(&temp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!("cannot write {name}: {e}")
    })
}

/// The bytes saved as `name` in `dir`, or `None` when there is no such file.
pub(crate) fn load(dir: &Path, name: &str) -> Result<Option<Vec<u8>>, String> {
    check(name)?;
    match std::fs::read(dir.join(name)) {
        Ok(bytes) if bytes.len() <= MAX_FILE_BYTES => Ok(Some(bytes)),
        Ok(_) => Err(format!(
            "{name} is larger than a saved file may be ({MAX_FILE_BYTES} bytes)"
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {name}: {e}")),
    }
}

/// Removes `name` from `dir`. Whether there was such a file.
pub(crate) fn remove(dir: &Path, name: &str) -> Result<bool, String> {
    check(name)?;
    match std::fs::remove_file(dir.join(name)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot remove {name}: {e}")),
    }
}

#[cfg(test)]
mod tests {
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
}
