use super::*;

/// Held by the tests that set where [`settings_file`] points: they run in one process.
static SETTINGS_FILE_ENV: Mutex<()> = Mutex::new(());

fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
    SETTINGS_FILE_ENV.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn every_row_has_a_category_and_explains_what_it_does() {
    let mut menu = blank_menu();
    for row in 0..ITEMS.len() + ACTIONS.len() {
        menu.at = row;
        assert!(Category::ALL.contains(&menu.category()));
        assert!(!menu.about(true)[0].is_empty(), "{row}");
    }
    for category in Category::ALL {
        assert!(!menu.category_rows(category).is_empty(), "{category:?}");
        assert_eq!(category.step(1).step(-1), category);
    }
}

fn settings_test_menu() -> Menu {
    let mut menu = empty_menu();
    menu.values[0] = "1".into();
    menu
}

#[test]
fn failed_settings_replace_keeps_the_previous_file() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("victory-settings.txt");
    let original = b"VICTORY_EXTRA_SWITCH=keep\r\n";
    std::fs::write(&file, original).unwrap();
    // Allow ordinary writes. Deny deletion or replacement while this handle is open.
    let shared = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&file)
        .unwrap();

    let mut menu = settings_test_menu();
    assert!(!menu.save_to(&file));
    assert_eq!(menu.note, "COULD NOT SAVE THE SETTINGS FILE");
    assert_ne!(menu.started[0], menu.values[0]);
    assert_eq!(std::fs::read(&file).unwrap(), original);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    drop(shared);
    assert!(menu.save_to(&file));
    assert_eq!(menu.started, menu.values);
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("VICTORY_EXTRA_SWITCH=keep\r\n"));
    assert!(saved.contains(&format!("{}=1\r\n", ITEMS[0].var)));
}

#[test]
fn failed_settings_read_keeps_the_previous_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("victory-settings.txt");
    let original = [0xff];
    std::fs::write(&file, original).unwrap();

    let mut menu = settings_test_menu();
    assert!(!menu.save_to(&file));
    assert_eq!(std::fs::read(&file).unwrap(), original);
}

#[test]
fn reset_settings_reports_errors_and_accepts_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("victory-settings.txt");
    let mut menu = settings_test_menu();

    menu.reset_at(&file);
    assert_eq!(menu.note, "RESET. PLAY DEFAULTS AT THE NEXT START");

    std::fs::write(&file, b"VICTORY_TEST=1\r\n").unwrap();
    menu.reset_at(&file);
    assert_eq!(menu.note, "RESET. PLAY DEFAULTS AT THE NEXT START");
    assert!(!file.exists());

    std::fs::create_dir(&file).unwrap();
    menu.reset_at(&file);
    assert_eq!(menu.note, "COULD NOT RESET THE SETTINGS FILE");
    assert!(file.is_dir());
}

#[test]
fn gray_shadow_lift_is_live_and_saved_as_a_percentage() {
    struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            for (key, value) in &self.0 {
                // SAFETY: restore the two variables changed by this Windows-only test.
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }
    // Declared before `_restore`: the variables are put back while it is still held.
    let _env = SETTINGS_FILE_ENV.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = Restore(["VICTORY_MENU_FILE", "VICTORY_SHADOW_LIFT"].map(|key| (key, std::env::var_os(key))).into());
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("victory-settings.txt");
    // SAFETY: the focused test runs serially; Windows serializes environment access.
    unsafe {
        std::env::set_var("VICTORY_MENU_FILE", &file);
        std::env::remove_var("VICTORY_SHADOW_LIFT");
    }
    let row = ITEMS.iter().position(|i| i.var == "VICTORY_SHADOW_LIFT").unwrap();
    let values: Vec<String> = ITEMS.iter().map(|i| get(i.var)).collect();
    let mut menu = Menu { started: values.clone(), launched: values.clone(), values, at: row, ..blank_menu() };
    assert_eq!(shown_value(&ITEMS[row], ""), "0% (OFF)");
    assert!(live(&ITEMS[row]));
    for percent in 1..=10 {
        menu.change_and_save(row, 1);
        // The same value reader feeds every newly recorded composition.
        assert!((crate::compose::shadow_lift() - percent as f32 * 0.03).abs() < 0.000001);
        assert_eq!(menu.note, "SAVED. ON NOW");
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(saved.lines().any(|line| line == format!("VICTORY_SHADOW_LIFT={}", menu.values[row])));
    }
    let selected = menu.setting_row(row);
    assert_eq!((selected.value.as_str(), selected.state), ("100% (MAX)", "Live"));
    menu.change_and_save(row, 1);
    assert_eq!(crate::compose::shadow_lift(), 0.0);
    assert!(std::fs::read_to_string(&file).unwrap().contains("VICTORY_SHADOW_LIFT=0\r\n"));
    menu.change_and_save(row, -1);
    assert_eq!(crate::compose::shadow_lift(), 0.3);
}

/// A mark that lands ends the warm-up; one that cannot (here, beside a
/// file of the same name) does not: the launcher arms a new warm-up
/// whenever no mark exists, and a restart without one would come back
/// here for ever.
#[test]
fn a_mark_that_cannot_be_written_does_not_end_the_warm_up() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("a file");
    std::fs::write(&blocked, b"not a folder").unwrap();
    assert!(mark_written(&dir.path().join("warmed").join("mark")));
    assert!(!mark_written(&blocked.join("mark")));
}

#[test]
fn preload_restart_preserves_paths_and_working_directory() {
    // A successful menu restart exits its process. Only the child takes that path.
    const RESULT: &str = "VICTORY_TEST_PRELOAD_RESTART_RESULT";
    if std::env::var_os(RESULT).is_some() {
        let mut menu = Menu::new();
        menu.restart(Then::Preload);
        panic!("restart returned: {}", menu.note);
    }

    let tmp = tempfile::tempdir().unwrap();
    let original = tmp.path().join("Launcher 雪");
    let game_dir = tmp.path().join("Game directory");
    std::fs::create_dir(&original).unwrap();
    std::fs::create_dir(&game_dir).unwrap();
    let play = original.join("Player’s launcher.ps1");
    let title = game_dir.join("Player’s game.exe");
    let result = tmp.path().join("result.txt");
    std::fs::write(original.join("launcher.txt"), "").unwrap();
    std::fs::write(
        &play,
        r#"param([string]$Exe)
[IO.File]::WriteAllLines($env:VICTORY_TEST_PRELOAD_RESTART_RESULT, [string[]]@(
$Exe, $env:VICTORY_PRELOAD, (Test-Path -LiteralPath '.\launcher.txt')
))
"#,
    )
    .unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(std::thread::current().name().unwrap())
        .current_dir(game_dir)
        .env(RESULT, &result)
        .env("VICTORY_MENU_PLAY", play)
        .env("VICTORY_MENU_EXE", &title)
        .env("VICTORY_MENU_ARGS", "-Exe $env:VICTORY_MENU_EXE")
        .env("VICTORY_MENU_CWD", original)
        .env_remove("VICTORY_PRELOAD")
        .status()
        .unwrap();
    assert!(status.success(), "menu process exited with {status}");
    let began = std::time::Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&result)
            && text.ends_with('\n')
        {
            assert_eq!(
                text.lines().collect::<Vec<_>>(),
                [title.to_str().unwrap(), "1", "True"]
            );
            break;
        }
        assert!(
            began.elapsed() < std::time::Duration::from_secs(30),
            "the restarted launcher did not report"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}


#[test]
fn a_change_is_saved_at_once_however_the_game_was_started() {
    let _guard = test_env_lock();
    let home = std::env::temp_dir().join(format!("victory-menu-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    // SAFETY: the other tests that set these take the same lock (`test_env_lock`).
    unsafe {
        std::env::remove_var("VICTORY_MENU_FILE");
        std::env::set_var("VICTORY_HOME", &home);
    }
    let mut menu = empty_menu();
    let dlss = ITEMS.iter().position(|i| i.var == "VICTORY_MENU_DLSS").expect("in the menu");
    menu.change_and_save(dlss, 1);
    let text = std::fs::read_to_string(home.join("victory-settings.txt")).expect("saved without a save line");
    assert!(text.contains("VICTORY_MENU_DLSS=quality"), "{text}");
    assert_eq!(menu.note, "SAVED. APPLIES WHEN VICTORY.EXE STARTS THE GAME");
    // A later start may have no NVIDIA files. An unrelated F1 edit must merge with
    // the settings on disk, even if that launcher showed DLSS as off.
    menu.values[dlss] = "off".to_owned();
    let fps = ITEMS.iter().position(|i| i.var == "VICTORY_MENU_FPS").expect("in the menu");
    menu.values[fps] = "120".to_owned();
    menu.started = menu.values.clone();
    menu.change_and_save(fps, 1);
    let text = std::fs::read_to_string(home.join("victory-settings.txt")).unwrap();
    assert!(text.lines().any(|line| line == "VICTORY_MENU_DLSS=quality"));
    assert!(text.lines().any(|line| line == "VICTORY_MENU_FPS=60"));

    // A value set by hand, picked again after a save, is written again as it was.
    let ambient = ITEMS.iter().position(|i| i.var == "VICTORY_AMBIENT").expect("in the menu");
    menu.values[ambient] = "constant:0.25".to_owned();
    menu.launched = menu.values.clone();
    menu.started = menu.values.clone();
    menu.change_and_save(ambient, 1);
    menu.change_and_save(ambient, -1);
    let text = std::fs::read_to_string(home.join("victory-settings.txt")).unwrap();
    assert!(text.lines().any(|line| line == "VICTORY_AMBIENT=constant:0.25"), "{text}");
    // A launcher's choice back to NOT SET leaves no line of its own.
    let console = ITEMS.iter().position(|i| i.var == CONSOLE).expect("in the menu");
    menu.values[console].clear();
    menu.launched = menu.values.clone();
    menu.started = menu.values.clone();
    menu.change_and_save(console, 1);
    menu.change_and_save(console, -1);
    let text = std::fs::read_to_string(home.join("victory-settings.txt")).unwrap();
    assert!(!text.contains(CONSOLE), "{text}");

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn launch_options_show_when_a_saved_edit_needs_restart() {
    let mut menu = blank_menu();
    let dlss = item(DLSS);
    menu.at = dlss;
    assert_eq!(menu.about(false), ABOUT_NO_DLSS);
    assert_eq!(menu.about(true), about_item(DLSS));
    assert_eq!(menu.setting_row(dlss).state, "On restart");
    menu.change(dlss, 1);
    assert_eq!(menu.setting_row(dlss).state, "Restart required");
    menu.started = menu.values.clone();
    assert_eq!(menu.setting_row(dlss).state, "Restart required");
    menu.change(dlss, -1);
    assert_eq!(menu.setting_row(dlss).state, "On restart");

    let fg = item(FRAMEGEN);
    menu.at = fg;
    menu.change(fg, 1);
    assert_eq!(menu.values[fg], "2");
    assert_eq!(menu.about(true), ABOUT_FRAMEGEN_RESTART);
    menu.change(fg, -1);
    assert_eq!(menu.about(true), about_item(FRAMEGEN));
}

#[test]
fn the_picture_line_is_the_consoles() {
    let mut menu = blank_menu();
    let (console, x, s, dlss) = (item(CONSOLE), item(X_RES), item(S_RES), item(DLSS));
    let shown = |menu: &Menu, row: usize| menu.view().rows.iter().any(|r| r.label == ITEMS[row].label);
    menu.at = console;
    "series-x".clone_into(&mut menu.values[console]);
    assert!(shown(&menu, x) && !shown(&menu, s));
    // down from the console: the Series X line, never the hidden one
    assert_eq!(menu.step(1), x);
    assert!(!menu.rows().contains(&s));
    "series-s".clone_into(&mut menu.values[console]);
    assert!(shown(&menu, s) && !shown(&menu, x));
    assert_eq!(menu.step(1), s);
    assert_eq!(menu.step(-1), console - 1);
    // the size and DLSS's mode follow each other on Series S
    "quality".clone_into(&mut menu.values[dlss]);
    "720".clone_into(&mut menu.values[s]);
    menu.change(s, 1);
    assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("626", "balanced"));
    menu.change(s, 1);
    assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("540", "performance"));
    menu.change(s, 1);
    assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("360", "ultraperformance"));
    menu.change(dlss, -3);
    assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "quality"));
    // DLSS off is 720, and 720 leaves it off; another size turns DLSS on at its mode
    menu.change(dlss, -1);
    assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "off"));
    menu.change(s, -1);
    assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("360", "ultraperformance"));
    // no DLAA on Series S: no 1080, and the DLSS line goes past DLAA both ways
    assert!(ITEMS[s].values.iter().all(|(v, _)| *v != "1080"));
    menu.change(dlss, 1);
    assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "off"));
    menu.change(dlss, -1);
    assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("360", "ultraperformance"));
    // Series X keeps DLAA; picked there, it is 720 at quality once the console is Series S
    "series-x".clone_into(&mut menu.values[console]);
    menu.change(dlss, 1);
    assert_eq!(menu.values[dlss], "dlaa");
    menu.change(console, 1);
    assert_eq!(menu.values[console], "series-s");
    assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "quality"));
    "off".clone_into(&mut menu.values[dlss]);
    "626".clone_into(&mut menu.values[s]);
    menu.change(s, -1);
    assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "off"));
    menu.change(s, 2);
    assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("540", "performance"));
    menu.at = s;
    assert_eq!(menu.about(true), ABOUT_S_RES);
}

#[test]
fn key_bindings_are_shown_and_written() {
    let text = "# keys\r\nSensitivity = 0.135\r\nRT = Mouse1\r\nY = F # car\r\nY = G\r\n";
    let edited = binds::edited(text, "Y", "E");
    assert_eq!(edited, "# keys\r\nSensitivity = 0.135\r\nRT = Mouse1\r\nY = E\r\n");
    assert!(binds::edited("A = Shift\n", "LB", "Tab").ends_with("LB = Tab\n"));
    let b = binds::Binds::of(&edited);
    assert_eq!((b.value("rt").as_str(), b.value("Y").as_str(), b.value("LB").as_str()), ("MOUSE1", "E", ""));
    assert_eq!((binds::name(b'W'), binds::name(1), binds::name(0xA2)), ("W".to_owned(), "Mouse1".to_owned(), "0xA2".to_owned()));
    let mut menu = Menu { binds: Some(b), at: item(BINDS), ..blank_menu() };
    for at in 0..=binds::ROWS.len() {
        menu.binds.as_mut().expect("shown").at = at;
        let view = menu.view();
        let selected = view.rows.iter().find(|r| r.selected).unwrap();
        assert_eq!(view.category, Category::Controls);
        assert_eq!(selected.label, binds::ROWS.get(at).map_or(BINDS_BACK, |&(_, label)| label));
    }
}

/// A wait for a key ends when another program comes in front, before any key is asked
/// for: what is typed there is not bound, and the wait does not go on once we are back.
#[test]
fn a_wait_for_a_key_ends_when_the_window_is_not_in_front() {
    let pressed = |vk: usize| {
        let mut down = [false; 256];
        down[vk] = true;
        down
    };
    let mut b = binds::Binds::of("Y = F\n");
    // not waiting: nothing, in front or not, and no key is asked for
    assert_eq!(b.heard_from(false, || panic!("keys asked for with no wait")), binds::Heard::Nothing);
    // waiting and in front: Esc and F1 are not bound, the first other key is
    b.waiting = Some([false; 256]);
    assert_eq!(b.heard_from(true, || [false; 256]), binds::Heard::Nothing);
    assert_eq!(b.heard_from(true, || pressed(0x1B)), binds::Heard::Nothing);
    assert!(b.waiting.is_some());
    assert_eq!(b.heard_from(true, || pressed(usize::from(b'E'))), binds::Heard::Key(b'E'));
    assert!(b.waiting.is_none());
    // waiting, and another program in front: over, with no key asked for
    b.waiting = Some([false; 256]);
    assert_eq!(b.heard_from(false, || panic!("keys asked for while not in front")), binds::Heard::Lost);
    assert!(b.waiting.is_none(), "the wait went on");
    // back in front: a key pressed now is not bound
    assert_eq!(b.heard_from(true, || panic!("keys asked for after the wait ended")), binds::Heard::Nothing);
    assert_eq!(b.value("Y"), "F");
}

#[test]
fn values_cycle_both_ways() {
    let mut menu = blank_menu();
    menu.started = menu.values.clone();
    let n = ITEMS[0].values.len();
    for _ in 0..n {
        menu.change(0, 1);
    }
    assert_eq!(menu.values[0], ITEMS[0].values[0].0);
    menu.change(0, -1);
    assert_eq!(menu.values[0], ITEMS[0].values[n - 1].0);
}

#[test]
fn a_value_set_by_hand_stays_in_the_cycle_both_ways() {
    let mut menu = empty_menu();
    let ambient = ITEMS.iter().position(|i| i.var == "VICTORY_AMBIENT").expect("in the menu");
    let listed = ITEMS[ambient].values;
    for own in ["1.5", "constant:0.25"] {
        own.clone_into(&mut menu.values[ambient]);
        menu.launched = menu.values.clone();
        for step in [1, -1] {
            let mut seen = Vec::new();
            for _ in 0..=listed.len() {
                menu.change(ambient, step);
                seen.push(menu.values[ambient].clone());
            }
            let mut round: Vec<&str> = listed.iter().map(|(v, _)| *v).collect();
            if step < 0 {
                round.reverse();
            }
            round.push(own);
            assert_eq!(seen, round, "step {step}");
        }
    }
}

#[test]
fn vehicle_auto_center_zero_is_normalized_to_off() {
    let item = ITEMS.iter().find(|i| i.var == "VICTORY_VEHICLE_AUTO_CENTER").expect("in the menu");
    assert_eq!(shown_value(item, ""), "OFF");
    assert_eq!(shown_value(item, "1"), "ON");
    // SAFETY: isolated env var check inside menu unit tests.
    let prev = std::env::var_os("VICTORY_VEHICLE_AUTO_CENTER");
    unsafe { std::env::set_var("VICTORY_VEHICLE_AUTO_CENTER", "0") };
    let menu = Menu::new();
    let idx = ITEMS.iter().position(|i| i.var == "VICTORY_VEHICLE_AUTO_CENTER").unwrap();
    assert_eq!(menu.values[idx], "");
    assert_eq!(menu.started[idx], "");
    assert_eq!(shown_value(item, &menu.values[idx]), "OFF");
    unsafe {
        match prev {
            Some(v) => std::env::set_var("VICTORY_VEHICLE_AUTO_CENTER", v),
            None => std::env::remove_var("VICTORY_VEHICLE_AUTO_CENTER"),
        }
    }
}

#[test]
fn save_picker_preserves_names_and_scrolls_to_the_selected_save() {
    let name = "Jason's boat ~ 100% [é].zip";
    let mut menu = Menu { imports: vec![name.into()], picking: true, at: ITEMS.len() + IMPORT, ..blank_menu() };
    assert_eq!(menu.view().rows[0].label, name);
    menu.imports = (0..50).map(|i| format!("save {i}.zip")).collect();
    for at in [0, 25, 49, 50] {
        menu.import_at = at;
        let view = menu.view();
        assert_eq!(view.rows.len(), ROWS);
        let picked = if at == 50 { PICK_BACK.to_owned() } else { format!("save {at}.zip") };
        assert_eq!(view.rows.iter().find(|r| r.selected).unwrap().label, picked);
    }
    menu.imports.clear();
    menu.import_at = 0;
    assert_eq!(menu.view().empty, PICK_NONE);
    assert_eq!(menu.view().rows[0].label, PICK_BACK);
}

#[test]
fn a_restart_asks_its_start_for_what_it_was_picked_for() {
    assert_eq!(Then::Play.switch(), "");
    assert_eq!(Then::Preload.switch(), "$env:VICTORY_PRELOAD='1'; ");
    assert_eq!(Then::ClearShaders.switch(), "$env:VICTORY_CLEAR_SHADERS='1'; ");
}

fn item(var: &str) -> usize {
    ITEMS.iter().position(|i| i.var == var).unwrap()
}

pub(super) fn blank_menu() -> Menu {
    let mut menu = empty_menu();
    menu.values = ITEMS.iter().map(|i| i.values[0].0.to_owned()).collect();
    menu.started = menu.values.clone();
    menu.launched = menu.values.clone();
    menu
}

fn empty_menu() -> Menu {
    let values = vec![String::new(); ITEMS.len()];
    Menu {
        started: values.clone(), launched: values.clone(), values, at: item(WINDOW_MODE),
        note: String::new(), changed: false, overlay: Overlay::default(), fps_overlay: Overlay::default(),
        fps_text: String::new(), imports: Vec::new(), import_at: 0, picking: false, binds: None, mods: None, environment: None,
        window: 0, backbuffer: (1920, 1080), last_cursor: None, hud: [None; 3],
    }
}

fn hit_row(menu: &Menu, row: usize, step: isize) -> Option<Hit> {
    let slot = menu.visible_rows().1.iter().position(|&i| i == row).unwrap();
    let geometry = Geometry::new(menu.backbuffer).unwrap();
    menu.hit_test(geometry.row_at(slot, step))
}

fn with_temp_settings_file<F: FnOnce(&std::path::Path)>(f: F) {
    let _guard = test_env_lock();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("victory-settings.txt");
    let prev_file = std::env::var_os("VICTORY_MENU_FILE");
    let prev_home = std::env::var_os("VICTORY_HOME");
    // SAFETY: serialized via `test_env_lock()`.
    unsafe {
        std::env::set_var("VICTORY_MENU_FILE", &file);
        std::env::remove_var("VICTORY_HOME");
    }
    f(&file);
    // SAFETY: serialized via `test_env_lock()`.
    unsafe {
        match prev_file {
            Some(v) => std::env::set_var("VICTORY_MENU_FILE", v),
            None => std::env::remove_var("VICTORY_MENU_FILE"),
        }
        match prev_home {
            Some(v) => std::env::set_var("VICTORY_HOME", v),
            None => std::env::remove_var("VICTORY_HOME"),
        }
    }
}

#[test]
fn client_to_backbuffer_maps_and_rejects_out_of_bounds() {
    assert_eq!(client_to_backbuffer(0, 0, 1280, 720, 1920, 1080), Some((0, 0)));
    assert_eq!(client_to_backbuffer(640, 360, 1280, 720, 1920, 1080), Some((960, 540)));
    assert_eq!(client_to_backbuffer(1279, 719, 1280, 720, 1920, 1080), Some((1918, 1078)));
    assert_eq!(client_to_backbuffer(-1, 10, 1280, 720, 1920, 1080), None);
    assert_eq!(client_to_backbuffer(1280, 10, 1280, 720, 1920, 1080), None);
    assert_eq!(client_to_backbuffer(10, 720, 1280, 720, 1920, 1080), None);
    assert_eq!(client_to_backbuffer(0, 0, 0, 720, 1920, 1080), None);
    assert_eq!(client_to_backbuffer(0, 0, 1280, 720, 0, 1080), None);
}

#[test]
fn categories_and_scroll_use_the_same_geometry_for_drawing_and_hit_testing() {
    let mut menu = blank_menu();
    for size in [(1920, 1080), (3440, 1440), (960, 540), (360, 640)] {
        menu.backbuffer = size;
        let geometry = Geometry::new(size).unwrap();
        assert_eq!(menu.hit_test((0, 0)), None);
        assert_eq!(menu.hit_test(geometry.category_at(Category::Picture)), Some(Hit::Category(Category::Picture)));
        menu.handle_left_click(menu.hit_test(geometry.category_at(Category::Display)));
        assert_eq!(menu.category(), Category::Display);
        let (console, x, s) = (item(CONSOLE), item(X_RES), item(S_RES));
        menu.values[console] = "series-x".into();
        assert_eq!(hit_row(&menu, x, -1), Some(Hit::Row(x, -1)));
        assert!(!menu.rows().contains(&s));
        menu.values[console] = "series-s".into();
        assert_eq!(hit_row(&menu, s, 1), Some(Hit::Row(s, 1)));
        assert!(!menu.rows().contains(&x));

        menu.select_category(Category::Performance);
        menu.at = *menu.rows().last().unwrap();
        assert!(menu.visible_rows().0 > 0);
        assert_eq!(hit_row(&menu, menu.at, 0), Some(Hit::Row(menu.at, 0)));
    }
}

#[test]
fn hover_updates_selection_only_when_cursor_moves() {
    let mut menu = blank_menu();
    let geometry = Geometry::new(menu.backbuffer).unwrap();
    let rows = menu.rows();
    let pos = geometry.row_at(1, 0);
    menu.handle_hover(Some(pos));
    assert_eq!(menu.at, rows[1]);
    assert!(menu.changed);

    menu.changed = false;
    menu.at = menu.step(1);
    menu.handle_hover(Some(pos));
    assert_eq!(menu.at, rows[2]);
    assert!(!menu.changed);
}

#[test]
fn click_on_label_selects_and_only_the_arrows_change_the_value() {
    with_temp_settings_file(|file| {
        let mut menu = blank_menu();
        menu.select_category(Category::Picture);
        let dlss = item(DLSS);
        menu.handle_left_click(hit_row(&menu, dlss, 0));
        assert_eq!(menu.at, dlss);
        assert_eq!(menu.values[dlss], "quality");
        assert!(!file.exists());
        menu.handle_left_click(hit_row(&menu, dlss, -1));
        assert_eq!(menu.values[dlss], "off");
        menu.handle_left_click(hit_row(&menu, dlss, 1));
        assert_eq!(menu.values[dlss], "quality");

        menu.select_category(Category::Performance);
        let last = item("VICTORY_ASYNC_SUBMIT");
        menu.at = last;
        menu.handle_left_click(hit_row(&menu, last, -1));
        assert_eq!(menu.values[last], "1");
        menu.handle_left_click(hit_row(&menu, last, 1));
        assert_eq!(menu.values[last], "");
        assert!(file.exists());
    });
}

#[test]
fn clicks_keep_the_existing_save_and_restart_actions() {
    with_temp_settings_file(|file| {
        let mut menu = blank_menu();
        menu.select_category(Category::Maintenance);
        menu.values[item(DLSS)] = "off".to_owned();
        menu.handle_left_click(hit_row(&menu, ITEMS.len() + SAVE_NEXT, 0));
        assert!(std::fs::read_to_string(file).unwrap().contains("VICTORY_MENU_DLSS=off"));

        menu.handle_left_click(hit_row(&menu, ITEMS.len() + RESET, 0));
        assert!(!file.exists());
        assert_eq!(menu.note, "RESET. PLAY DEFAULTS AT THE NEXT START");

        let preload = hit_row(&menu, ITEMS.len() + PRELOAD, 0);
        menu.handle_left_click(preload);
        assert_eq!(menu.note, CONFIRM_PRELOAD);
        // Confirmation for one row does not transfer to a different action.
        menu.handle_left_click(hit_row(&menu, ITEMS.len() + CLEAR, 0));
        assert_eq!(menu.note, CONFIRM_CLEAR);
        assert!(!file.exists());
        menu.handle_left_click(preload);
        menu.handle_left_click(preload);
        assert_eq!(menu.note, "SAVED. START THE LAUNCHER AGAIN YOURSELF");

        menu.select_category(Category::Saves);
        menu.handle_left_click(hit_row(&menu, ITEMS.len() + EXPORT, 0));
        assert_eq!(menu.note, "SAVE FOLDERS NOT KNOWN IN THIS START");
        menu.handle_left_click(hit_row(&menu, ITEMS.len() + IMPORT, 0));
        assert!(menu.picking);
    });
}

#[test]
fn picking_mode_confirms_the_same_save_or_goes_back() {
    let mut menu = blank_menu();
    menu.picking = true;
    menu.imports = vec!["save-a.zip".into(), "save-b.zip".into()];
    let first = hit_row(&menu, 0, 0);
    let second = hit_row(&menu, 1, 0);
    menu.handle_left_click(first);
    assert_eq!(menu.note, CONFIRM_IMPORT);
    menu.handle_left_click(second);
    assert_eq!(menu.import_at, 1);
    assert_eq!(menu.note, CONFIRM_IMPORT);
    menu.handle_left_click(second);
    assert_ne!(menu.note, CONFIRM_IMPORT);
    menu.handle_left_click(hit_row(&menu, 2, 0));
    assert!(!menu.picking);

    menu.picking = true;
    menu.imports.clear();
    menu.import_at = 0;
    menu.handle_left_click(hit_row(&menu, 0, 0));
    assert!(!menu.picking);
}

#[test]
fn right_click_exits_picking_or_closes_menu() {
    let _guard = test_env_lock();
    let mut menu = blank_menu();
    crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
    menu.picking = true;
    menu.note = CONFIRM_IMPORT.to_owned();
    menu.changed = false;

    menu.handle_right_click();
    assert!(!menu.picking);
    assert!(menu.note.is_empty());
    assert!(menu.changed);
    assert!(Menu::open());

    menu.note = "SAVED".to_owned();
    menu.changed = false;
    menu.handle_right_click();
    assert!(!Menu::open());
    assert!(menu.note.is_empty());
    assert!(menu.changed);
}

#[test]
fn wheel_scroll_steps_selection_and_drains_notches() {
    let _guard = test_env_lock();
    crate::SETTINGS_MENU_WHEEL.store(0, Ordering::Relaxed);
    crate::SETTINGS_MENU_OPEN.store(false, Ordering::Relaxed);
    crate::push_settings_menu_wheel(120);
    assert_eq!(crate::take_settings_menu_wheel_notches(), 0);

    crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
    crate::push_settings_menu_wheel(60);
    assert_eq!(crate::take_settings_menu_wheel_notches(), 0);
    crate::push_settings_menu_wheel(120);
    assert_eq!(crate::take_settings_menu_wheel_notches(), 1);
    crate::push_settings_menu_wheel(60);
    assert_eq!(crate::take_settings_menu_wheel_notches(), 1);
    crate::push_settings_menu_wheel(-240);
    assert_eq!(crate::take_settings_menu_wheel_notches(), -2);
    crate::SETTINGS_MENU_OPEN.store(false, Ordering::Relaxed);

    let mut menu = blank_menu();
    menu.select_category(Category::Maintenance);
    let rows = menu.rows();
    menu.note = CONFIRM_PRELOAD.to_owned();
    menu.scroll(-2);
    assert_eq!(menu.at, rows[2]);
    assert!(menu.note.is_empty());
    assert!(menu.changed);
    menu.scroll(1);
    assert_eq!(menu.at, rows[1]);

    menu.picking = true;
    menu.imports = vec!["a.zip".to_owned(), "b.zip".to_owned()];
    menu.import_at = 0;
    menu.scroll(1);
    assert_eq!(menu.import_at, 2);
    menu.scroll(-1);
    assert_eq!(menu.import_at, 0);
}

/// A key that could not be written to `bindings.ini` is not shown as the line's key, and
/// is not written later with another line's; one that was written is shown.
#[test]
fn a_binding_is_shown_only_once_its_file_took_it() {
    use std::sync::atomic::Ordering::Relaxed;
    let dir = std::env::temp_dir().join(format!("victory-menu-binds-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("bindings.ini");
    std::fs::write(&file, "Y = F\nSensitivity = 0.135\n").unwrap();
    let mut b = binds::Binds::read(file.clone()).expect("reads");
    let count = crate::MNK_BINDINGS_CHANGED.load(Relaxed);
    // the folder is gone: nothing can be written
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!b.set("Y", "E"));
    assert_eq!(b.value("Y"), "F", "a key that was not saved is shown");
    assert_eq!(b.sensitivity(1), None);
    assert_eq!(b.value(binds::SENSITIVITY), "0.135");
    assert_eq!(crate::MNK_BINDINGS_CHANGED.load(Relaxed), count, "the game was told to read the file again");
    // the folder is back: this line is written, without the ones that failed
    std::fs::create_dir_all(&dir).unwrap();
    assert!(b.set("LB", "Tab"));
    assert_eq!((b.value("LB").as_str(), b.value("Y").as_str()), ("TAB", "F"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "Y = F\nSensitivity = 0.135\nLB = Tab\n");
    assert_eq!(crate::MNK_BINDINGS_CHANGED.load(Relaxed), count + 1);
    let _ = std::fs::remove_dir_all(&dir);
}
