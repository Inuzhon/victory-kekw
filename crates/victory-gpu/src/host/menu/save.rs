use super::super::*;
use super::*;

impl Menu {
/// Writes the changed values over those in the settings file.
pub(super) fn save(&mut self) -> bool {
    if let Some(path) = env_path(victory_core::envfile::ACTIVE_PATH) {
        let changes = ITEMS.iter().enumerate().filter(|(i, _)| self.values[*i] != self.started[*i])
            .map(|(i, item)| (item.var, Some(self.values[i].as_str())));
        let result = victory_core::envfile::edit(&path, changes);
        return self.report_save(&path, result);
    }
    let Some(path) = settings_file() else {
        self.note = "NO FOLDER FOR THE SETTINGS FILE".to_owned();
        return false;
    };
    self.save_to(&path)
}

pub(super) fn write_settings(&self, path: &Path) -> io::Result<()> {
    // Preserve an existing symlink to the settings file when replacing its contents.
    let target;
    let path = if std::fs::symlink_metadata(path).is_ok_and(|entry| entry.is_symlink()) {
        target = std::fs::canonicalize(path)?;
        target.as_path()
    } else {
        path
    };
    let previous = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let mut kept: Vec<(String, String)> = previous
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())))
        .filter(|(k, _)| k.starts_with("VICTORY_"))
        .collect();
    for (i, item) in ITEMS.iter().enumerate() {
        if self.values[i] == self.started[i] {
            continue;
        }
        kept.retain(|(k, _)| k != item.var);
        // A launcher's choice back to NOT SET: no line. An empty one would override the
        // launcher's own option (`VICTORY_MENU_CONSOLE=` reads as Series X).
        let value = &self.values[i];
        if value.is_empty() && item.var.starts_with("VICTORY_MENU_") && index_of(item, value).is_none() {
            continue;
        }
        kept.push((item.var.to_owned(), value.clone()));
    }
    let mut text = String::from("# Saved by the F1 menu; applied over the play settings at every start (an empty value: unset).\r\n");
    for (k, v) in &kept {
        text.push_str(&format!("{k}={v}\r\n"));
    }
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    // Publish only after the complete settings file has been written.
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    pending.write_all(text.as_bytes())?;
    pending.as_file().sync_all()?;
    pending.persist(path).map(|_| ()).map_err(|error| error.error)
}

pub(super) fn save_to(&mut self, path: &Path) -> bool {
    self.report_save(path, self.write_settings(path))
}

pub(super) fn report_save(&mut self, path: &Path, result: io::Result<()>) -> bool {
    match result {
        Ok(()) => {
            tracing::info!(path = %path.display(), "settings menu: saved");
            self.started = self.values.clone();
            self.note = if std::env::var_os("VICTORY_MENU_FILE").is_some() {
                "SAVED. APPLIES AT THE NEXT START"
            } else {
                // Started some other way (a script, another launcher): the file `victory play`
                // reads at every start, which this start did not.
                "SAVED. APPLIES WHEN VICTORY.EXE STARTS THE GAME"
            }
            .to_owned();
            true
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "settings menu: not saved");
            self.note = "COULD NOT SAVE THE SETTINGS FILE".to_owned();
            false
        }
    }
}

/// Starts the launcher again in a new console, a few seconds on, and ends this run.
/// `then` says what that start does before the game ([`Then::switch`]).
pub(super) fn restart(&mut self, then: Then) {
    self.restart_as(then, false);
}

/// [`Menu::restart`]; `own_command`: without the launcher's line (a start of victory.exe by
/// hand), with the command this process was started with (a save import, which must not
/// leave the game running; the settings' restarts keep asking for the launcher).
pub(super) fn restart_as(&mut self, then: Then, own_command: bool) {
    let quoted = |s: &std::ffi::OsStr| format!("'{}'", s.to_string_lossy().replace('\'', "''"));
    let (play, args) = match std::env::var_os("VICTORY_MENU_PLAY") {
        // By its variable, not its text: PowerShell also reads typographic quotes as quotes,
        // and a launcher's path with one broke the quoted command (#563).
        Some(_) => ("$env:VICTORY_MENU_PLAY".to_owned(), get("VICTORY_MENU_ARGS")),
        None => {
            let Some(exe) = std::env::current_exe().ok().filter(|_| own_command) else {
                self.note = "SAVED. START THE LAUNCHER AGAIN YOURSELF".to_owned();
                return;
            };
            let args: Vec<String> = std::env::args_os().skip(1).map(|a| quoted(&a)).collect();
            (quoted(exe.as_os_str()), args.join(" "))
        }
    };
    let cwd = std::env::var_os("VICTORY_MENU_CWD").filter(|p| !p.is_empty());
    // What that start does first is asked by a variable both launchers read (victory.exe's
    // preload is `--preload`, the script's `-Preload`: the script's flag given to victory.exe
    // was refused, and the window closed before it could be read, 2026-11-27). A launcher that
    // fails keeps its window until Enter.
    let command = format!(
        "Start-Sleep 3; {}& {play} {args}; if ($LASTEXITCODE) {{ Read-Host 'The start failed (see above). Press Enter to close this window' }}",
        then.switch()
    );
    let shell = format!(
        "powershell.exe -NoProfile -ExecutionPolicy Bypass -Command \"{}\"",
        command.replace('"', "\\\"")
    );
    match new_console(&shell, cwd.as_deref()) {
        Ok(()) => {
            tracing::info!(command, ?then, "settings menu: restarting");
            crate::run_trace::finish();
            // Ended at once: std::process::exit runs the DLLs' unloading, which with
            // Streamline loaded did not come back (a windowless leftover process).
            // SAFETY: this process, with nothing of its own left to save.
            unsafe {
                use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
                TerminateProcess(GetCurrentProcess(), 0);
            }
            std::process::exit(0);
        }
        Err(e) => {
            tracing::warn!(error = %e, "settings menu: restart failed");
            self.note = "SAVED, BUT THE RESTART FAILED".to_owned();
        }
    }
}

/// The warm-up start ([`warmup_seconds`]): once the game has drawn whole
/// scenes for that long, this exe is marked as warmed up
/// (`VICTORY_WARMUP_MARK`) and the game starts again. The time counts
/// from the first frame of [`SCENE_DRAWS`] draws or more, not from the
/// start: a player who waited on the title screen ("press A", about ten
/// draws a frame) was restarted after 20 seconds and still had the 14 fps
/// first run after it (2026-11-27).
pub(super) fn warmup(&mut self) {
    static BEGAN: OnceLock<std::time::Instant> = OnceLock::new();
    static DONE: AtomicBool = AtomicBool::new(false);
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(seconds) = warmup_seconds() else { return };
    if DONE.load(Ordering::Relaxed) {
        return;
    }
    let ever = crate::list::draws_ever();
    let this_frame = ever.saturating_sub(LAST.swap(ever, Ordering::Relaxed));
    if BEGAN.get().is_none() && this_frame < SCENE_DRAWS {
        return;
    }
    if BEGAN.get_or_init(std::time::Instant::now).elapsed() < Duration::from_secs(seconds) {
        return;
    }
    DONE.store(true, Ordering::Relaxed);
    let mark = std::path::PathBuf::from(get("VICTORY_WARMUP_MARK"));
    let marked = mark.as_os_str().is_empty() || mark_written(&mark);
    if marked {
        tracing::info!(seconds, mark = %mark.display(), "first start of this victory.exe: warmed up; the game starts again");
        self.restart(Then::Play);
    } else {
        // The launcher arms a warm-up whenever no mark exists: one the
        // host could not write would have the game come back here for
        // ever, so this start goes on at its slow pace instead.
        tracing::warn!(mark = %mark.display(), "first start: the warmed mark could not be written; the game goes on, no restart");
        self.note = "WARMED UP, BUT THE MARK WOULD NOT WRITE: THIS RUN GOES ON".to_owned();
    }
}

/// Reads which saves `Saves` holds, keeping the one picked if it is still there.
pub(super) fn read_imports(&mut self) {
    let picked = self.imports.get(self.import_at).cloned();
    self.imports = crate::save_share::share().map(|s| crate::save_share::exports(&s)).unwrap_or_default();
    self.import_at = picked.and_then(|p| self.imports.iter().position(|n| *n == p)).unwrap_or(0);
}

/// Writes the game's save into a new zip in `Saves`.
pub(super) fn export_save(&mut self) {
    let (Some(data), Some(share)) = (crate::save_share::data(), crate::save_share::share()) else {
        self.note = "SAVE FOLDERS NOT KNOWN IN THIS START".to_owned();
        return;
    };
    let name = format!("save {}", crate::save_share::stamp());
    match crate::save_share::export(&data, &share, &name) {
        Ok(to) => {
            tracing::info!(to = %to.display(), "settings menu: save exported");
            self.note = format!("Exported to Saves: {name}.zip");
            self.read_imports();
        }
        Err(e) => {
            tracing::warn!(error = %e, share = %share.display(), "settings menu: save not exported");
            self.note = if e.kind() == std::io::ErrorKind::NotFound {
                "NOTHING TO EXPORT: THE GAME HAS NOT SAVED YET"
            } else {
                "EXPORT FAILED. THE SAVES FOLDER CANNOT BE WRITTEN"
            }
            .to_owned();
        }
    }
}

/// Stages the save picked to be put in place at the next start, and starts the game again.
pub(super) fn import_save(&mut self) {
    let (Some(data), Some(share)) = (crate::save_share::data(), crate::save_share::share()) else {
        self.note = "SAVE FOLDERS NOT KNOWN IN THIS START".to_owned();
        return;
    };
    let Some(name) = self.imports.get(self.import_at).cloned() else {
        self.note = "NO SAVE TO IMPORT: PUT ONE IN SAVES FIRST".to_owned();
        return;
    };
    if let Err(e) = crate::save_share::stage(&data, &share, &name) {
        tracing::warn!(error = %e, name, "settings menu: save import not staged");
        self.note = if e.kind() == std::io::ErrorKind::NotFound {
            "IMPORT FAILED: NO SAVE IN THAT ZIP"
        } else {
            "IMPORT FAILED: THAT ZIP IS DAMAGED OR NOT A SAVE"
        }
        .to_owned();
        return;
    }
    tracing::info!(name, "settings menu: save import staged; put in place at the next start");
    // At once, before an autosave of this run (the staged save replaces the live one at
    // the start, so the import itself is safe either way). Back here only if it failed.
    self.note.clear();
    self.restart_as(Then::Play, true);
    if !self.note.is_empty() {
        self.note = "IMPORTED, BUT THE RESTART FAILED: CLOSE THE GAME NOW".to_owned();
    }
}

/// Removes the settings file: the launcher's own settings at the next start.
pub(super) fn reset(&mut self) {
    if let Some(environment) = env_path(victory_core::envfile::ACTIVE_PATH)
        && let Err(error) = victory_core::envfile::edit(&environment, ITEMS.iter().map(|item| (item.var, None))) {
        tracing::warn!(path = %environment.display(), %error, "settings menu: .env reset failed");
        self.note = "COULD NOT RESET .ENV".to_owned();
        return;
    }
    if let Some(path) = settings_file() {
        self.reset_at(&path);
    } else {
        self.note = "NO FOLDER FOR THE SETTINGS FILE".to_owned();
    }
}

pub(super) fn reset_at(&mut self, path: &Path) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), %error, "settings menu: reset failed");
        self.note = "COULD NOT RESET THE SETTINGS FILE".to_owned();
        return;
    }
    self.note = "RESET. PLAY DEFAULTS AT THE NEXT START".to_owned();
}

/// Changes a setting and saves it at once: many players changed settings and closed the
/// menu without the save lines, and lost them. The save lines stay (and restart, preload).
pub(super) fn change_and_save(&mut self, i: usize, step: isize) {
    let applied = self.change(i, step);
    if self.save() && applied {
        self.note = "SAVED. ON NOW".to_owned();
    }
}
}
