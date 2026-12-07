//! The local `.env` shared by the launcher and F1. Values are data, with no
//! shell evaluation. Writes preserve other variables, comments and line endings.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

pub const ACTIVE_PATH: &str = "VICTORY_ENV_FILE";

pub fn valid_name(name: &str) -> bool {
    name.strip_prefix("VICTORY_").is_some_and(|tail| {
        !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    })
}

fn assignment(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start_matches('\u{feff}').trim_start();
    let (key, value) = line.strip_prefix("export ").unwrap_or(line).split_once('=')?;
    let key = key.trim();
    valid_name(key).then_some((key, value.trim()))
}

fn value(raw: &str) -> String {
    if let Some(quote @ ('\'' | '"')) = raw.chars().next() {
        let mut chars = raw[1..].chars().peekable();
        let mut value = String::new();
        while let Some(c) = chars.next() {
            if c == quote {
                return value;
            }
            if c == '\\' && quote == '"' && matches!(chars.peek(), Some('\\' | '"')) {
                if let Some(c) = chars.next() { value.push(c); }
            } else {
                value.push(c);
            }
        }
    }
    let comment = raw.match_indices('#').map(|(i, _)| i)
        .find(|&i| i == 0 || raw.as_bytes()[i - 1].is_ascii_whitespace());
    raw[..comment.unwrap_or(raw.len())].trim_end().to_owned()
}

fn text(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

pub fn read(path: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut settings = BTreeMap::new();
    for (key, raw) in text(path)?.lines().filter_map(assignment) {
        let value = value(raw);
        if value.contains('\0') {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("invalid value for {key}")));
        }
        settings.insert(key.to_owned(), value);
    }
    Ok(settings)
}

fn encoded(value: &str) -> String {
    if value.trim() == value && !value.contains('#') && !value.starts_with(['"', '\'']) {
        value.to_owned()
    } else {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Updates the named assignments under a file lock. None removes every
/// assignment for a key, while Some("") stores an explicit empty value.
pub fn edit<'a>(path: &Path, changes: impl IntoIterator<Item = (&'a str, Option<&'a str>)>) -> io::Result<()> {
    let changes: BTreeMap<_, _> = changes.into_iter().collect();
    if changes.is_empty() { return Ok(()); }
    if changes.iter().any(|(key, value)| !valid_name(key) || value.is_some_and(|v| v.contains(['\n', '\r', '\0']))) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a VICTORY_ name and a single-line value"));
    }
    let target;
    let path = if fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) {
        target = path.canonicalize()?;
        target.as_path()
    } else {
        path
    };
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let mut lock_name = path.as_os_str().to_os_string();
    lock_name.push(".lock");
    let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(lock_name)?;
    lock.lock()?;
    let before = text(path)?;
    let newline = if before.contains("\r\n") || (before.is_empty() && cfg!(windows)) { "\r\n" } else { "\n" };
    let body = before.trim_start_matches('\u{feff}');
    let mut after = before[..before.len() - body.len()].to_owned();
    for line in body.split_inclusive('\n') {
        if !assignment(line).is_some_and(|(key, _)| changes.contains_key(key)) {
            after.push_str(line);
        }
    }
    for (key, value) in changes {
        let Some(value) = value else { continue };
        if !after.is_empty() && !after.ends_with(['\n', '\u{feff}']) {
            after.push_str(newline);
        }
        after.push_str(key);
        after.push('=');
        after.push_str(&encoded(value));
        after.push_str(newline);
    }
    if after == before { return Ok(()); }
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    pending.write_all(after.as_bytes())?;
    pending.as_file().sync_all()?;
    pending.persist(path).map(|_| ()).map_err(|error| error.error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_preserve_other_lines_and_round_trip_windows_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        let untouched = "\u{feff}# a comment\r\nOTHER=keep it\r\nVICTORY_GAME_DIR=D:\\Games With Spaces\\GTA\r\n";
        fs::write(&path, format!("{untouched}VICTORY_MODE=old\r\nexport VICTORY_MODE=latest # last\r\n")).unwrap();
        assert_eq!(read(&path).unwrap()["VICTORY_MODE"], "latest");
        let raw = r#"  D:\Games\some #folder "quoted"  "#;
        edit(&path, [("VICTORY_MODE", Some(raw)), ("VICTORY_TEST", Some(""))]).unwrap();
        let current = read(&path).unwrap();
        assert_eq!(current["VICTORY_MODE"], raw);
        assert_eq!(current["VICTORY_TEST"], "");
        assert_eq!(current["VICTORY_GAME_DIR"], r"D:\Games With Spaces\GTA");
        assert!(fs::read_to_string(&path).unwrap().starts_with(untouched));
        edit(&path, [("VICTORY_MODE", None)]).unwrap();
        assert!(!read(&path).unwrap().contains_key("VICTORY_MODE"));
    }
}
