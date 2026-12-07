//! Search and edit the same local .env that `victory play` opens at startup.

use super::layout::{Category, Page, ROWS, Row};
use std::{collections::BTreeMap, io, path::PathBuf};
use victory_core::envfile;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_RETURN, VK_RIGHT, VK_UP,
};

const KNOWN: &str = include_str!(concat!(env!("OUT_DIR"), "/environment.txt"));
const FIRST_VARIABLE: usize = 2;

enum Field {
    Filter,
    Name,
    Value(String),
}

struct Editor {
    field: Field,
    chars: Vec<char>,
    caret: usize,
    selected: bool,
    high_surrogate: Option<u16>,
}

impl Editor {
    fn new(field: Field, text: &str) -> Self {
        let chars: Vec<_> = text.chars().collect();
        Self { field, caret: chars.len(), chars, selected: !text.is_empty(), high_surrogate: None }
    }

    fn replace(&mut self, text: impl Iterator<Item = char>) {
        if self.selected {
            self.chars.clear();
            self.caret = 0;
            self.selected = false;
        }
        let mut inserted = 0;
        drop(self.chars.splice(self.caret..self.caret, text.inspect(|_| inserted += 1)));
        self.caret += inserted;
    }

    fn delete(&mut self, previous: bool) {
        if self.selected {
            self.replace(std::iter::empty());
        } else if previous && self.caret > 0 {
            self.caret -= 1;
            self.chars.remove(self.caret);
        } else if !previous && self.caret < self.chars.len() {
            self.chars.remove(self.caret);
        }
    }

    fn move_caret(&mut self, key: u16) {
        self.caret = match key {
            VK_HOME => 0,
            VK_END => self.chars.len(),
            VK_LEFT if self.selected => 0,
            VK_RIGHT if self.selected => self.chars.len(),
            VK_LEFT => self.caret.saturating_sub(1),
            VK_RIGHT => (self.caret + 1).min(self.chars.len()),
            _ => self.caret,
        };
        self.selected = false;
    }

    fn character(&mut self, unit: u16) {
        match unit {
            1 => self.selected = true, // Ctrl+A
            8 => self.delete(true),
            22 => {
                if let Some(text) = clipboard_text().filter(|s| !s.contains(['\n', '\r', '\0'])) {
                    self.replace(text.chars());
                }
            }
            0xd800..=0xdbff => self.high_surrogate = Some(unit),
            0xdc00..=0xdfff => {
                if let Some(high) = self.high_surrogate.take()
                    && let Some(Ok(c)) = char::decode_utf16([high, unit]).next() {
                    self.replace(std::iter::once(c));
                }
            }
            32.. => {
                self.high_surrogate = None;
                if let Some(c) = char::from_u32(u32::from(unit)) {
                    self.replace(std::iter::once(c));
                }
            }
            _ => {}
        }
    }

    fn preview(&self) -> String {
        let first = self.caret.saturating_sub(49);
        let end = (first + 72).min(self.chars.len());
        let mut line = if first == 0 { String::new() } else { "…".into() };
        line.extend(self.chars[first..self.caret].iter());
        line.push('│');
        line.extend(self.chars[self.caret..end].iter());
        if end != self.chars.len() { line.push('…'); }
        line
    }
}

pub(super) struct Environment {
    path: PathBuf,
    saved: BTreeMap<String, String>,
    active: BTreeMap<String, String>,
    names: Vec<String>,
    filter: String,
    pub at: usize,
    editor: Option<Editor>,
    note: String,
}

impl Environment {
    pub(super) fn open(path: PathBuf) -> io::Result<Self> {
        let saved = envfile::read(&path)?;
        let active = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(key, _)| envfile::valid_name(key))
            .collect();
        let mut this = Self {
            path, saved, active, names: Vec::new(), filter: String::new(), at: 0,
            editor: None, note: String::new(),
        };
        this.filter_names();
        Ok(this)
    }

    fn filter_names(&mut self) {
        let mut all: Vec<_> = KNOWN.lines().chain(self.active.keys().map(String::as_str))
            .chain(self.saved.keys().map(String::as_str))
            .filter(|name| name.contains(&self.filter)).collect();
        all.sort_unstable();
        all.dedup();
        self.names = all.into_iter().map(str::to_owned).collect();
    }

    fn name(&self, row: usize) -> Option<&str> {
        self.names.get(row.checked_sub(FIRST_VARIABLE)?).map(String::as_str)
    }

    pub(super) fn visible(&self) -> (usize, Vec<usize>, usize) {
        let total = self.names.len() + FIRST_VARIABLE;
        let first = self.at.saturating_sub(ROWS / 2).min(total.saturating_sub(ROWS));
        (first, (first..(first + ROWS).min(total)).collect(), total)
    }

    pub(super) fn editing(&self) -> bool { self.editor.is_some() }

    pub(super) fn step(&mut self, amount: isize) {
        if !self.editing() {
            self.at = (self.at as isize + amount).rem_euclid((self.names.len() + FIRST_VARIABLE) as isize) as usize;
        }
    }

    fn current(&self, key: &str) -> Option<&str> {
        self.saved.get(key).or_else(|| self.active.get(key)).map(String::as_str)
    }

    pub(super) fn select(&mut self) {
        self.note.clear();
        let editor = match self.at {
            0 => Editor::new(Field::Filter, &self.filter),
            1 => Editor::new(Field::Name, "VICTORY_"),
            row => {
                let Some(key) = self.name(row) else { return };
                Editor::new(Field::Value(key.to_owned()), self.current(key).unwrap_or_default())
            }
        };
        self.editor = Some(editor);
    }

    fn write(&mut self, name: &str, value: Option<&str>) -> bool {
        match envfile::edit(&self.path, [(name, value)]) {
            Ok(()) => {
                match value {
                    Some(value) => { self.saved.insert(name.to_owned(), value.to_owned()); }
                    None => { self.saved.remove(name); }
                }
                self.note = "Saved to .env. Applies at the next start.".into();
                if !name.contains(&self.filter) { self.filter.clear(); }
                self.filter_names();
                self.at = self.names.iter().position(|key| key == name).map_or(0, |row| row + FIRST_VARIABLE);
                true
            }
            Err(error) => {
                tracing::warn!(key = name, %error, path = %self.path.display(), "could not save .env setting");
                self.note = format!("Could not save .env: {error}");
                false
            }
        }
    }

    fn commit(&mut self) {
        let Some(editor) = self.editor.take() else { return };
        let text: String = editor.chars.iter().collect();
        match &editor.field {
            Field::Filter => {
                self.filter = text.trim().to_ascii_uppercase();
                self.filter_names();
                self.at = if self.names.is_empty() { 0 } else { FIRST_VARIABLE };
            }
            Field::Name => {
                let name = text.trim().to_ascii_uppercase();
                if envfile::valid_name(&name) {
                    self.editor = Some(Editor::new(Field::Value(name.clone()), self.current(&name).unwrap_or_default()));
                } else {
                    self.note = "Use a VICTORY_ name with letters, digits or underscores.".into();
                    self.editor = Some(editor);
                }
            }
            Field::Value(name) => {
                if !self.write(name, Some(&text)) {
                    self.editor = Some(editor);
                }
            }
        }
    }

    pub(super) fn key(&mut self, key: u16) {
        if let Some(editor) = &mut self.editor {
            match key {
                VK_ESCAPE => self.editor = None,
                VK_RETURN => self.commit(),
                VK_LEFT | VK_RIGHT | VK_HOME | VK_END => editor.move_caret(key),
                VK_DELETE => editor.delete(false),
                _ => {}
            }
            return;
        }
        match key {
            VK_UP => self.step(-1),
            VK_DOWN => self.step(1),
            VK_RETURN => self.select(),
            VK_DELETE => {
                if let Some(name) = self.name(self.at).filter(|name| self.saved.contains_key(*name)).map(str::to_owned) {
                    self.write(&name, None);
                }
            }
            _ => {}
        }
    }

    pub(super) fn character(&mut self, unit: u16) {
        if let Some(editor) = &mut self.editor { editor.character(unit); }
    }

    pub(super) fn view(&self) -> Page<'_> {
        let (first, visible, total) = self.visible();
        let rows = visible.into_iter().map(|row| {
            let selected = row == self.at;
            match row {
                0 => {
                    let mut row = Row::action("Find a variable".into(), selected);
                    row.value.clone_from(&self.filter);
                    row
                }
                1 => Row::action("Add a variable".into(), selected),
                _ => {
                    let name = self.name(row).unwrap_or_default();
                    let mut row = Row::action(name.into(), selected);
                    row.value = match self.current(name) {
                        Some("") => "Empty".into(),
                        Some(value) => value.into(),
                        None => "Unset".into(),
                    };
                    row
                }
            }
        }).collect();
        let (about, help) = if let Some(editor) = &self.editor {
            let prompt = match &editor.field {
                Field::Filter => "Find a variable",
                Field::Name => "Variable name",
                Field::Value(name) => name,
            };
            (format!("{prompt}\n{}", editor.preview()),
                "Enter  Confirm      Esc  Cancel      Ctrl+A  Select all      Ctrl+V  Paste")
        } else {
            let about = self.name(self.at).map_or_else(
                || format!("{}.  {} matching variables", self.path.display(), self.names.len()),
                |name| format!("{name}\n{}",
                    if self.saved.contains_key(name) { "Saved in .env" }
                    else if self.active.contains_key(name) { "Set in this session" }
                    else { "Uses the launch default" }),
            );
            (about, "Q / E  Section      ↑ / ↓  Select      Enter  Edit      Delete  Remove .env override      F1  Close")
        };
        Page { category: Category::Environment, title: "", rows, first, total,
            about, note: &self.note, empty: "", back: false, help }
    }
}

fn clipboard_text() -> Option<String> {
    use std::{ptr, slice};
    use windows_sys::Win32::System::{
        DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard},
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
    };
    const CF_UNICODETEXT: u32 = 13;
    // SAFETY: the clipboard and its memory stay locked until we have copied the UTF-16 text.
    unsafe {
        if OpenClipboard(ptr::null_mut()) == 0 { return None; }
        let handle = GetClipboardData(CF_UNICODETEXT);
        let text = if handle.is_null() {
            None
        } else {
            let pointer = GlobalLock(handle).cast::<u16>();
            let count = GlobalSize(handle) / size_of::<u16>();
            if pointer.is_null() {
                None
            } else {
                let wide = slice::from_raw_parts(pointer, count);
                let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
                let text = String::from_utf16(&wide[..end]).ok();
                GlobalUnlock(handle);
                text
            }
        };
        CloseClipboard();
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_catalog_entry_can_be_found_edited_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        let mut page = Environment::open(path.clone()).unwrap();
        assert!(page.names.iter().any(|name| name == "VICTORY_DATA_DIR"));
        page.key(VK_RETURN);
        for unit in "VICTORY_FULLSCREEN".encode_utf16() { page.character(unit); }
        page.key(VK_RETURN);
        assert_eq!(page.names.first().map(String::as_str), Some("VICTORY_FULLSCREEN"));
        assert!(page.names.iter().all(|name| name.contains("VICTORY_FULLSCREEN")));
        page.key(VK_RETURN);
        for unit in "stretch".encode_utf16() { page.character(unit); }
        page.key(VK_RETURN);
        assert_eq!(envfile::read(&path).unwrap()["VICTORY_FULLSCREEN"], "stretch");
        page.key(VK_DELETE);
        assert!(!envfile::read(&path).unwrap().contains_key("VICTORY_FULLSCREEN"));
    }
}
