use super::*;

#[test]
fn clearing_the_shader_cache_leaves_the_translated_title() {
    let cache = std::env::temp_dir().join(format!("victory-clear-shaders-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache);
    for (file, bytes) in [("shaders/00/a.bin", 3), ("shaders/01/b.bin", 4), ("pipelines/known-pipelines.bin", 5), ("images/title.dll", 7)] {
        let path = cache.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0u8; bytes]).unwrap();
    }
    assert_eq!(clear_shaders_in(&cache).unwrap(), 12);
    assert!(!cache.join("shaders").exists());
    assert!(!cache.join("pipelines").exists());
    assert!(cache.join("images/title.dll").is_file());
    // Again, with nothing left to clear.
    assert_eq!(clear_shaders_in(&cache).unwrap(), 0);
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn shaders_of_another_translator_are_deleted_once() {
    let cache = std::env::temp_dir().join(format!("victory-stale-shaders-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache);
    let put = |file: &str, bytes: usize| {
        let path = cache.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0u8; bytes]).unwrap();
    };
    // A cache from before the mark: translated shaders and compiled host
    // pipeline artifacts are deleted; the title's pipeline book and
    // translated image stay so `preload` can rebuild host pipelines.
    put("shaders/00/a.bin", 4);
    put("pipelines/host-pipelines.bin", 6);
    put("pipelines/host-pipelines.next", 2);
    put("pipelines/host-pipelines.lock", 0);
    put("pipelines/host-pipelines.tmp-1", 3);
    put("pipelines/adapters/gpu0/host-pipelines.bin", 8);
    put("pipelines/warm-done.txt", 5);
    put("pipelines/warm-bad.txt", 1);
    let book = [
        "pipelines/known-pipelines.bin",
        "pipelines/known-shaders.bin",
        "pipelines/early-pipelines.txt",
        "pipelines/slow-pipelines.txt",
        "pipelines/static-samplers.txt",
    ];
    for file in book {
        put(file, 9);
    }
    put("images/title.dll", 7);
    assert_eq!(clear_stale_in(&cache, "new 1").unwrap(), Some(29));
    assert!(!cache.join("shaders").exists());
    for gone in [
        "pipelines/host-pipelines.bin",
        "pipelines/host-pipelines.next",
        "pipelines/host-pipelines.lock",
        "pipelines/host-pipelines.tmp-1",
        "pipelines/adapters",
        "pipelines/warm-done.txt",
        "pipelines/warm-bad.txt",
    ] {
        assert!(!cache.join(gone).exists(), "{gone} should be deleted");
    }
    for kept in book {
        assert!(cache.join(kept).is_file(), "{kept} should be kept");
    }
    assert!(cache.join("images/title.dll").is_file());
    // The same translator: what it made is kept.
    put("shaders/00/b.bin", 4);
    put("pipelines/adapters/gpu0/host-pipelines.bin", 8);
    assert_eq!(clear_stale_in(&cache, "new 1").unwrap(), None);
    assert!(cache.join("shaders/00/b.bin").is_file());
    assert!(cache.join("pipelines/adapters/gpu0/host-pipelines.bin").is_file());
    // Another one: deleted again, the pipeline book still kept, and the mark names it.
    assert_eq!(clear_stale_in(&cache, "newer 1").unwrap(), Some(12));
    for kept in book {
        assert!(cache.join(kept).is_file(), "{kept} should survive a second translator change");
    }
    assert_eq!(std::fs::read_to_string(cache.join(TRANSLATOR_MARK)).unwrap(), "newer 1");
    // Only the pipeline book present (no stale artifacts): nothing deleted, mark written.
    let _ = std::fs::remove_file(cache.join(TRANSLATOR_MARK));
    assert_eq!(clear_stale_in(&cache, "newest 1").unwrap(), None);
    assert_eq!(std::fs::read_to_string(cache.join(TRANSLATOR_MARK)).unwrap(), "newest 1");
    for kept in book {
        assert!(cache.join(kept).is_file());
    }
    // No cache yet: nothing to delete, the mark is written.
    let _ = std::fs::remove_dir_all(&cache);
    assert_eq!(clear_stale_in(&cache, "new 1").unwrap(), None);
    assert!(cache.join(TRANSLATOR_MARK).is_file());
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn an_unsuccessful_preload_is_retried_on_the_next_start() {
    use std::os::windows::process::ExitStatusExt;
    use std::process::ExitStatus;

    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("launcher");
    std::fs::write(&program, b"test launcher").unwrap();
    let mark = warmup_mark(dir.path(), &program).unwrap();
    assert!(!mark.exists());

    finish_preload(Err(std::io::ErrorKind::NotFound.into()), Some(&mark), 0.0);
    assert_eq!(warmup_mark(dir.path(), &program).as_deref(), Some(mark.as_path()));

    finish_preload(Ok(ExitStatus::from_raw(1)), Some(&mark), 0.0);
    assert_eq!(warmup_mark(dir.path(), &program).as_deref(), Some(mark.as_path()));

    finish_preload(Ok(ExitStatus::from_raw(0)), Some(&mark), 0.0);
    assert!(mark.is_file());
    assert!(warmup_mark(dir.path(), &program).is_none());
}

/// The default bindings are written where there is no file, and a file that is there is
/// kept as it is, whatever it holds: also an empty one, and a folder of that name.
#[test]
fn the_default_bindings_are_never_written_over_a_file_that_is_there() {
    let home = std::env::temp_dir().join(format!("victory-default-bindings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let file = home.join("bindings.ini");
    default_bindings(&file).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), MNK_BINDINGS);
    for own in ["Y = E\nSensitivity = 0.3\n", ""] {
        std::fs::write(&file, own).unwrap();
        default_bindings(&file).expect("a file already there is not an error");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), own);
    }
    // no folder to write in: an error, and nothing made
    let nowhere = home.join("gone").join("bindings.ini");
    assert!(default_bindings(&nowhere).is_err());
    assert!(!nowhere.exists());
    let _ = std::fs::remove_dir_all(&home);
}

fn options() -> Play {
    Play {
        exe: None,
        env_file: None,
        series_s: false,
        res: "1440".to_owned(),
        dlss: "quality".to_owned(),
        framegen: None,
        framegen_ready: false,
        no_framegen_ready: false,
        fg_type: "auto".to_owned(),
        fps: 1000,
        defaults: Vec::new(),
        more: Vec::new(),
        preload: false,
    }
}

#[test]
fn play_keeps_face_relocation_and_copies_back_small_shader_results() {
    let (defaults, _) = settings(&options(), &[], Some(Path::new("x")));
    assert_eq!(defaults["VICTORY_LEAVE_OUT"], "731a39171b568298");
    assert_eq!(defaults["VICTORY_WC_NO_BACK_MIN_KB"], "1024");
    assert!(!defaults.contains_key("VICTORY_WC_NO_BACK_MIN_BYTES"));

    let mut explicit = options();
    explicit.more.push("VICTORY_WC_NO_BACK_MIN_BYTES=131072".to_owned());
    let (overridden, _) = settings(&explicit, &[], Some(Path::new("x")));
    assert_eq!(overridden["VICTORY_WC_NO_BACK_MIN_BYTES"], "131072");
}

/// The clearing takes every `VICTORY_...` variable however it is
/// cased, and leaves the kept paths: Windows reads the names without
/// case, so `victory_framegen` would answer a `VICTORY_FRAMEGEN`
/// lookup and survive the settings.
#[test]
fn a_differently_cased_victory_leftover_is_cleared_too() {
    let names = [
        "victory_framegen",
        "Victory_Fps",
        "VICTORY_GAME_DIR",
        "OTHER_VICTORY",
        "victory_lowercase",
    ];
    let gone = leftovers(names.into_iter().map(String::from));
    assert_eq!(
        gone,
        ["victory_framegen", "Victory_Fps", "victory_lowercase"]
    );
}

#[test]
fn restart_arguments_keep_the_title_path_out_of_powershell_source() {
    let launcher = Path::new(r"C:\Player’s files\victory.exe");
    let title = Path::new(r"D:\Jeux 雪\Player's game.exe");
    let mut settings = BTreeMap::new();
    for (ready, disabled) in [(false, false), (true, false), (true, true)] {
        let o = Play {
            exe: Some(title.to_path_buf()),
            framegen_ready: ready,
            no_framegen_ready: disabled,
            ..options()
        };
        set_restart(&mut settings, launcher, title, &o);
        assert_eq!(Path::new(&settings["VICTORY_MENU_PLAY"]), launcher);
        assert_eq!(Path::new(&settings["VICTORY_MENU_EXE"]), title);
        assert_eq!(
            Path::new(&settings["VICTORY_MENU_CWD"]),
            std::env::current_dir().unwrap()
        );
        let args = &settings["VICTORY_MENU_ARGS"];
        assert!(args.starts_with("play $env:VICTORY_MENU_EXE "));
        assert_eq!(
            args.split_whitespace().any(|arg| arg == "--framegen-ready"),
            ready && !disabled
        );
    }
}

#[test]
fn a_restart_keeps_the_options_of_the_command_line() {
    use clap::Parser;
    #[derive(clap::Parser)]
    struct Line {
        #[command(flatten)]
        play: Play,
    }
    let first = [
        "x", "title.exe", "--series-s", "--dlss", "performance", "--framegen", "2", "--fg-type", "dlss", "--set", "VICTORY_MFG_UNLOCKER=1", "--set",
        "VICTORY_X=a b's", "--preload",
    ];
    let o = Line::try_parse_from(first).unwrap().play;
    let args = restart_args(&o);
    assert_eq!(
        args,
        r"play $env:VICTORY_MENU_EXE --series-s --res '1440' --dlss 'performance' --framegen 2 --fg-type 'dlss' --fps 1000 --set 'VICTORY_MFG_UNLOCKER=1' --set 'VICTORY_X=a b''s'"
    );
    // Read back as PowerShell reads it: the same options again, and no preload.
    let mut words: Vec<String> = Vec::new();
    let (mut word, mut open, mut chars) = (String::new(), false, args.chars().peekable());
    while let Some(c) = chars.next() {
        match c {
            '\'' if open && chars.peek() == Some(&'\'') => {
                word.push('\'');
                chars.next();
            }
            '\'' => open = !open,
            ' ' if !open => words.push(std::mem::take(&mut word)),
            _ => word.push(c),
        }
    }
    words.push(word);
    assert_eq!(words[1], "$env:VICTORY_MENU_EXE");
    let again = Line::try_parse_from(std::iter::once("x".to_owned()).chain(words.into_iter().skip(1))).unwrap().play;
    assert_eq!(restart_args(&again), args);
    assert!(o.preload && !again.preload);
    let plain = Line::try_parse_from(["x"]).unwrap().play;
    assert_eq!(
        restart_args(&plain),
        r"play --res '1440' --dlss 'quality' --fg-type 'auto' --fps 1000"
    );
    let ready = Line::try_parse_from(["x", "--framegen-ready"]).unwrap().play;
    assert_eq!(restart_args(&ready).split_whitespace().filter(|arg| *arg == "--framegen-ready").count(), 1);
}

#[test]
fn the_verbatim_prefix_goes_and_a_share_keeps_its_server() {
    let plain = |p: &str| without_verbatim_prefix(Path::new(p));
    assert_eq!(
        plain(r"\\?\C:\Games\GTA6\game_scarlett_master.exe"),
        Path::new(r"C:\Games\GTA6\game_scarlett_master.exe")
    );
    // What `canonicalize` gives a title on a network share or mapped drive: still a share.
    assert_eq!(
        plain(r"\\?\UNC\nas\games\GTA6\game_scarlett_master.exe"),
        Path::new(r"\\nas\games\GTA6\game_scarlett_master.exe")
    );
    assert_eq!(
        plain(r"D:\dump\game_scarlett_master.exe"),
        Path::new(r"D:\dump\game_scarlett_master.exe")
    );
}

#[test]
fn play_keeps_the_storage_paths_when_resetting_switches() {
    for name in ["VICTORY_HOME", "VICTORY_Home", "VICTORY_CACHE_DIR", "VICTORY_DATA_DIR"] {
        assert!(!stale_switch(name), "{name}");
    }
    assert!(stale_switch("VICTORY_PRELOAD"));
    assert!(!stale_switch("VICTORY_TRACE"));
    assert!(!stale_switch("VICTORY_MCP"));
    assert!(!stale_switch("victory_mcp_instance"));
    assert!(stale_switch("VICTORY_LOG_FILE"));
}

#[test]
fn a_plain_start_is_the_launchers() {
    let dir = Path::new(r"C:\nvidia");
    let (s, series_s) = settings(&options(), &[], Some(dir));
    assert!(!series_s);
    for (k, v) in SETTINGS {
        assert_eq!(s.get(*k).map(String::as_str), Some(*v), "{k}");
    }
    let get = |k: &str| s.get(k).map(String::as_str);
    assert_eq!(get("VICTORY_NATIVE_1440P"), Some("1"));
    assert_eq!((get("VICTORY_DLSS"), get("VICTORY_DLSS_MODE")), (Some("1"), Some("quality")));
    assert_eq!(get("VICTORY_STREAMLINE_DIR"), Some(r"C:\nvidia"));
    // frame generation off and not made ready: no swap chain of Streamline's, no memory held back
    assert!(!s.contains_key("VICTORY_FRAMEGEN") && !s.contains_key("VICTORY_FRAMEGEN_X"));
    assert!(!s.contains_key("VICTORY_FSR_FRAMEGEN") && !s.contains_key("VICTORY_TEXTURE_ROOM_PERCENT"));
    // ready, off, with a little memory held back for it, when asked
    let mut o = options();
    o.framegen_ready = true;
    let (s, _) = settings(&o, &[], Some(dir));
    let get = |k: &str| s.get(k).map(String::as_str);
    assert_eq!((get("VICTORY_FRAMEGEN"), get("VICTORY_FRAMEGEN_X")), (Some("1"), Some("0")));
    assert_eq!(get("VICTORY_TEXTURE_ROOM_PERCENT"), Some("86"));
    assert_eq!(get("VICTORY_FRAMEGEN_ROOM_RESERVE"), Some("1"));
    assert_eq!(get("VICTORY_FRAME_INTERVAL_US"), Some("1000"));
    assert_eq!((get("VICTORY_MENU_DLSS"), get("VICTORY_MENU_FRAMEGEN")), (Some("quality"), Some("0")));
    assert_eq!((get("VICTORY_MENU_CONSOLE"), get("VICTORY_MENU_FPS")), (Some("series-x"), Some("1000")));
}

#[test]
fn a_book_without_made_pipelines_is_preloaded() {
    let dir = std::env::temp_dir().join(format!("victory-needs-pipelines-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("adapters/gpu0")).unwrap();
    // No book: nothing to make.
    assert!(!needs_pipelines(&dir));
    std::fs::write(dir.join("known-pipelines.bin"), [1u8; 8]).unwrap();
    assert!(needs_pipelines(&dir));
    std::fs::write(dir.join("adapters/gpu0/host-pipelines.bin"), [1u8; 8]).unwrap();
    assert!(!needs_pipelines(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn without_nvidias_files_there_is_no_dlss() {
    let (s, _) = settings(&options(), &[], None);
    let get = |k: &str| s.get(k).map(String::as_str);
    assert!(!s.contains_key("VICTORY_DLSS") && !s.contains_key("VICTORY_FRAMEGEN"));
    assert_eq!(get("VICTORY_MENU_DLSS"), Some("off"));
    // nor FSR 3 frame generation, off and not made ready
    assert!(!s.contains_key("VICTORY_FSR_FRAMEGEN") && !s.contains_key("VICTORY_FRAMEGEN_X"));
    assert!(!s.contains_key("VICTORY_TEXTURE_ROOM_PERCENT"));
    assert_eq!(get("VICTORY_MENU_FG_TYPE"), Some("auto"));
    // nor when asked: made ready without DLSS, the title's own FidelityFX check stopped the
    // game (#331, #459)
    let mut o = options();
    o.framegen_ready = true;
    let (s, _) = settings(&o, &[], None);
    assert!(!s.contains_key("VICTORY_FSR_FRAMEGEN") && !s.contains_key("VICTORY_FRAMEGEN_X"));
}

#[test]
fn saved_dlss_is_shown_even_when_the_download_failed() {
    let mut o = options();
    o.dlss = "off".into();
    let menu = parse_menu("VICTORY_MENU_DLSS=quality\r\nVICTORY_MENU_DLSS=balanced\r\n");
    let (missing, _) = settings(&o, &menu, None);
    assert_eq!(missing["VICTORY_MENU_DLSS"], "balanced");
    assert!(!missing.contains_key("VICTORY_DLSS"));
    assert!(!missing.contains_key("VICTORY_DLSS_MODE"));
    let (installed, _) = settings(&o, &menu, Some(Path::new("sdk")));
    assert_eq!(installed["VICTORY_DLSS_MODE"], "balanced");
    assert_eq!(installed["VICTORY_DLSS"], "1");
}

#[test]
fn experimental_fsr4_uses_pc_upscaling_without_streamline() {
    let mut options = options();
    options.fg_type = "fsr4".to_owned();
    options.framegen = Some(2);
    let (settings, _) = settings(&options, &[], None);
    assert_eq!(settings["VICTORY_PC_FSR"], "1");
    assert_eq!(settings["VICTORY_FSR_FRAMEGEN"], "4");
    assert_eq!(settings["VICTORY_DLSS_MODE"], "quality");
    assert_eq!(settings["VICTORY_MENU_FRAMEGEN"], "2");
    assert!(!settings.contains_key("VICTORY_DLSS"));
    assert!(!settings.contains_key("VICTORY_FRAMEGEN"));
}

#[test]
fn what_dlss_off_turns_off_is_said() {
    let note = |o: &Play, menu: &str, dir: Option<&Path>| settings(o, &parse_menu(menu), dir).0.remove(NO_DLSS_NOTE);
    let mut o = options();
    assert_eq!(note(&o, "", None), None);
    (o.series_s, o.framegen, o.dlss) = (true, Some(2), "performance".to_owned());
    let said = note(&o, "", None).unwrap();
    assert!(said.contains("FRAME GEN OFF") && said.contains("SERIES S PICTURE"), "{said}");
    assert_eq!(note(&o, "", Some(Path::new("x"))), None);
    // DLSS off chosen, at the game's own 720: only frame generation is lost
    let said = note(&o, "VICTORY_MENU_DLSS=off\r\nVICTORY_MENU_S_RES=720\r\n", Some(Path::new("x"))).unwrap();
    assert!(said.contains("FRAME GEN OFF") && !said.contains("SERIES S PICTURE"), "{said}");
}

#[test]
fn fsr_chosen_leaves_dlss_frame_generation_unasked() {
    let mut o = options();
    o.framegen = Some(3);
    let menu = parse_menu("VICTORY_MENU_FG_TYPE=fsr\r\n");
    let (s, _) = settings(&o, &menu, Some(Path::new("x")));
    let get = |k: &str| s.get(k).map(String::as_str);
    assert_eq!((get("VICTORY_DLSS"), get("VICTORY_FRAMEGEN")), (Some("1"), None));
    assert_eq!((get("VICTORY_FSR_FRAMEGEN"), get("VICTORY_FRAMEGEN_X")), (Some("1"), Some("3")));
    assert_eq!((get("VICTORY_MENU_FG_TYPE"), get("VICTORY_MENU_FRAMEGEN")), (Some("fsr"), Some("3")));
    // dlss: no FSR 3
    o.fg_type = "dlss".to_owned();
    let (s, _) = settings(&o, &[], Some(Path::new("x")));
    assert_eq!((s.get("VICTORY_FRAMEGEN").map(String::as_str), s.get("VICTORY_FSR_FRAMEGEN")), (Some("1"), None));
}

#[test]
fn dlaa_does_not_enable_fsr_frame_generation() {
    // DLAA runs at native resolution (scale 1.0), not upscaling; FSR 3 frame generation
    // crashes without DLSS upscaling (0x80000003 at +0x2219650, #663).
    let mut o = options();
    o.dlss = "dlaa".to_owned();
    o.framegen = Some(3);
    let (s, _) = settings(&o, &[], Some(Path::new("x")));
    let get = |k: &str| s.get(k).map(String::as_str);
    assert_eq!(get("VICTORY_DLSS"), Some("1"));
    assert_eq!(get("VICTORY_DLSS_MODE"), Some("dlaa"));
    // FSR 3 must not be set: DLAA is not upscaling
    assert!(!s.contains_key("VICTORY_FSR_FRAMEGEN"));
    // DLSS frame generation itself is fine with DLAA
    assert_eq!(get("VICTORY_FRAMEGEN"), Some("1"));
}

#[test]
fn what_the_menu_saved_goes_over_the_options() {
    let menu = parse_menu(
        "# Saved by the F1 menu\r\nVICTORY_MENU_FRAMEGEN=6\r\nVICTORY_MENU_CONSOLE=series-s\r\n\
         VICTORY_MENU_DLSS=performance\r\nVICTORY_MENU_FPS=60\r\nVICTORY_BVH_BUILDER=\r\n\
         VICTORY_AMBIENT=0.5\r\nVICTORY_EARLY_DEPTH=\r\nnot a setting=1\r\n",
    );
    let (s, series_s) = settings(&options(), &menu, Some(Path::new("x")));
    let get = |k: &str| s.get(k).map(String::as_str);
    assert!(series_s);
    // the Series S profile has no picture size of its own
    assert_eq!(get("VICTORY_NATIVE_1440P"), None);
    assert_eq!((get("VICTORY_DLSS_MODE"), get("VICTORY_FRAMEGEN_X")), (Some("performance"), Some("6")));
    assert_eq!(get("VICTORY_TEXTURE_ROOM_PERCENT"), Some("80"));
    assert_eq!(get("VICTORY_FRAME_INTERVAL_US"), Some("16667"));
    // a switch with a value is set, an empty one unset; the menu's own choices are not switches
    assert_eq!((get("VICTORY_AMBIENT"), get("VICTORY_EARLY_DEPTH")), (Some("0.5"), None));
    assert_eq!(get("VICTORY_BVH_BUILDER"), None);
    assert_eq!(get("VICTORY_MENU_FRAMEGEN"), Some("6"));
}

#[test]
fn dotenv_overrides_the_old_profile_and_launcher_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let env = dir.path().join(".env");
    victory_core::envfile::edit(&env, [
        ("VICTORY_MENU_CONSOLE", Some("series-x")),
        ("VICTORY_MENU_RES", Some("1080to1440")),
        ("VICTORY_FULLSCREEN", Some("stretch")),
        ("VICTORY_WC_NO_BACK", Some("0")),
    ]).unwrap();
    let mut menu = parse_menu("VICTORY_MENU_CONSOLE=series-s\nVICTORY_WC_NO_BACK=1\n");
    menu.extend(victory_core::envfile::read(&env).unwrap());
    let mut options = options();
    options.series_s = true;
    options.defaults.push("VICTORY_WC_NO_BACK=1".into());
    let (resolved, series_s) = settings(&options, &menu, Some(Path::new("x")));
    assert!(!series_s);
    assert_eq!(resolved["VICTORY_RENDER_1080P"], "1");
    assert_eq!(resolved["VICTORY_FULLSCREEN"], "stretch");
    assert_eq!(resolved["VICTORY_WC_NO_BACK"], "0");
    assert!(restart_args(&options).contains("--set-default 'VICTORY_WC_NO_BACK=1'"));
    options.more.push("VICTORY_WC_NO_BACK=1".into());
    assert_eq!(settings(&options, &menu, None).0["VICTORY_WC_NO_BACK"], "1");
}

#[test]
fn the_series_s_picture_sets_the_scene() {
    let get = |s: &BTreeMap<String, String>, k: &str| s.get(k).cloned();
    let s_menu = |more: &str| parse_menu(&format!("VICTORY_MENU_CONSOLE=series-s\r\n{more}"));
    // not saved yet: the DLSS mode's size, and the mode as it was
    let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_DLSS=balanced\r\n"), Some(Path::new("x")));
    assert_eq!(get(&s, "VICTORY_MENU_S_RES").as_deref(), Some("626"));
    assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("balanced"));
    let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_DLSS=ultraperformance\r\n"), Some(Path::new("x")));
    assert_eq!(get(&s, "VICTORY_MENU_S_RES").as_deref(), Some("360"));
    assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("ultraperformance"));
    // 540 with DLSS: its performance mode, whatever the DLSS line held
    let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_DLSS=quality\r\nVICTORY_MENU_S_RES=540\r\n"), Some(Path::new("x")));
    assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("performance"));
    assert_eq!(get(&s, "VICTORY_MENU_DLSS").as_deref(), Some("performance"));
    assert_eq!(get(&s, "VICTORY_FSR_PATH"), None);
    // 360 with DLSS: ultra performance
    let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_DLSS=quality
VICTORY_MENU_S_RES=360
"), Some(Path::new("x")));
    assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("ultraperformance"));
    assert_eq!(get(&s, "VICTORY_MENU_S_RES").as_deref(), Some("360"));
    // no DLAA on Series S (its game stops at that scene size): 720 at quality, from the
    // DLSS line, a 1080 saved before, or --dlss dlaa
    for more in ["VICTORY_MENU_DLSS=dlaa\r\n", "VICTORY_MENU_DLSS=dlaa\r\nVICTORY_MENU_S_RES=1080\r\n"] {
        let (s, _) = settings(&options(), &s_menu(more), Some(Path::new("x")));
        assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("quality"), "{more}");
        assert_eq!((get(&s, "VICTORY_MENU_S_RES").as_deref(), get(&s, "VICTORY_MENU_DLSS").as_deref()), (Some("720"), Some("quality")));
    }
    let mut o = options();
    (o.series_s, o.dlss) = (true, "dlaa".to_owned());
    let (s, series_s) = settings(&o, &[], Some(Path::new("x")));
    assert!(series_s);
    assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("quality"));
    // Series X keeps it
    let (s, _) = settings(&options(), &parse_menu("VICTORY_MENU_DLSS=dlaa\r\n"), Some(Path::new("x")));
    assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("dlaa"));
    // without DLSS (off, or no NVIDIA files): the game's 720, never the title's FidelityFX path
    for (more, dir) in [("VICTORY_MENU_DLSS=off\r\nVICTORY_MENU_S_RES=540\r\n", Some(Path::new("x"))), ("VICTORY_MENU_S_RES=540\r\n", None)] {
        let (s, _) = settings(&options(), &s_menu(more), dir);
        assert_eq!((get(&s, "VICTORY_DLSS"), get(&s, "VICTORY_FSR_PATH"), get(&s, "VICTORY_DLSS_MODE")), (None, None, None));
        assert_eq!(get(&s, "VICTORY_MENU_S_RES").as_deref(), Some("720"));
    }
    // 720 without DLSS: the game as it is
    let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_DLSS=off\r\nVICTORY_MENU_S_RES=720\r\n"), None);
    assert_eq!((get(&s, "VICTORY_FSR_PATH"), get(&s, "VICTORY_DLSS_MODE")), (None, None));
    // Series X: the Series S size changes nothing
    let (s, series_s) = settings(&options(), &parse_menu("VICTORY_MENU_S_RES=540\r\n"), Some(Path::new("x")));
    assert!(!series_s);
    assert_eq!((get(&s, "VICTORY_DLSS_MODE").as_deref(), get(&s, "VICTORY_FSR_PATH")), (Some("quality"), None));
}

#[test]
fn options_and_set_are_applied() {
    let mut o = options();
    (o.res, o.dlss, o.framegen, o.fps) = ("1080to1440".to_owned(), "off".to_owned(), Some(4), 30);
    o.more = vec!["VICTORY_AMBIENT=0".to_owned(), "VICTORY_NEW = 2".to_owned()];
    let (s, _) = settings(&o, &[], Some(Path::new("x")));
    let get = |k: &str| s.get(k).map(String::as_str);
    assert_eq!((get("VICTORY_RENDER_1080P"), get("VICTORY_NATIVE_1440P")), (Some("1"), None));
    // no DLSS, so no frame generation either
    assert_eq!((get("VICTORY_DLSS"), get("VICTORY_FRAMEGEN")), (None, None));
    assert_eq!(get("VICTORY_FRAME_INTERVAL_US"), Some("33333"));
    assert_eq!((get("VICTORY_AMBIENT"), get("VICTORY_NEW")), (Some("0"), Some("2")));
}

#[test]
fn an_explicit_texture_room_limit_is_not_marked_as_a_frame_generation_reserve() {
    let mut o = options();
    o.more = vec!["VICTORY_TEXTURE_ROOM_PERCENT=92".to_owned()];
    let (s, _) = settings(&o, &[], Some(Path::new(r"C:\nvidia")));
    assert_eq!(s.get("VICTORY_TEXTURE_ROOM_PERCENT").map(String::as_str), Some("92"));
    assert!(!s.contains_key("VICTORY_FRAMEGEN_ROOM_RESERVE"));
}

/// AMD's files are offered only to cards without DLSS Frame Generation (or FSR 3 chosen).
#[test]
fn cards_with_dlss_frame_generation() {
    use victory_hle::streamline::dlss_framegen_card as fg;
    assert!(fg("NVIDIA GeForce RTX 5070") && fg("NVIDIA GeForce RTX 4070 SUPER") && fg("NVIDIA GeForce RTX 5090 Laptop GPU"));
    assert!(!fg("NVIDIA GeForce RTX 3080 Ti") && !fg("NVIDIA GeForce RTX 2060") && !fg("NVIDIA GeForce GTX 1080"));
    assert!(!fg("AMD Radeon RX 7900 XTX") && !fg("Intel(R) Arc(TM) A770 Graphics") && !fg(""));
    // Workstation cards: the name says the generation, not the number (#312).
    assert!(fg("NVIDIA RTX PRO 4000 Blackwell SFF Edition") && fg("NVIDIA RTX PRO 6000 Blackwell Workstation Edition"));
    assert!(fg("NVIDIA RTX 2000 Ada Generation") && fg("NVIDIA RTX 6000 Ada Generation") && fg("NVIDIA RTX 3500 Ada Generation Laptop GPU"));
    assert!(!fg("Quadro RTX 5000") && !fg("NVIDIA Quadro RTX 4000") && !fg("NVIDIA RTX A4500") && !fg("NVIDIA RTX A500 Laptop GPU"));
}

#[test]
fn rtx_generations_from_names() {
    use victory_hle::streamline::rtx_generation as rg;
    assert_eq!(rg("NVIDIA GeForce RTX 3070"), Some((30, false)));
    assert_eq!(rg("NVIDIA GeForce RTX 5090 Laptop GPU"), Some((50, false)));
    assert_eq!(rg("NVIDIA RTX PRO 4000 Blackwell SFF Edition"), Some((50, true)));
    assert_eq!(rg("NVIDIA RTX 2000E Ada Generation"), Some((40, true)));
    assert_eq!(rg("NVIDIA RTX A2000 12GB"), Some((30, true)));
    assert_eq!(rg("Quadro RTX 8000"), Some((20, true)));
    assert_eq!((rg("NVIDIA GeForce GTX 1080"), rg("AMD Radeon RX 7900 XTX"), rg("")), (None, None, None));
}

/// With Microsoft's runtime in place and still below 6.6, Windows 10 is told its floor for
/// that runtime, not only the driver.
#[test]
fn the_runtime_in_place_advice_names_windows_10s_floor() {
    // Windows 10: its version is as likely as the driver (#1035).
    let ten = runtime_in_place_advice(Some(17763));
    assert!(ten.contains("build 17763") && ten.contains("1909") && ten.contains("18363.1350"), "{ten}");
    assert!(ten.contains("update Windows") && ten.contains("graphics driver"), "{ten}");
    // Windows 11, or the build unknown: the driver, as before.
    for build in [Some(22631), None] {
        let other = runtime_in_place_advice(build);
        assert!(other.contains("so it is the graphics driver") && !other.contains("1909"), "{other}");
    }
}

/// MFG Unlocker is offered only to RTX 20 and 30 cards.
#[test]
fn cards_offered_mfg_unlocker() {
    assert!(older_rtx("NVIDIA GeForce RTX 3080 Ti") && older_rtx("NVIDIA GeForce RTX 2060 SUPER") && older_rtx("NVIDIA GeForce RTX 3050 Laptop GPU"));
    assert!(!older_rtx("NVIDIA GeForce RTX 5070") && !older_rtx("NVIDIA GeForce RTX 4090") && !older_rtx("NVIDIA GeForce GTX 1080"));
    assert!(!older_rtx("NVIDIA RTX A2000") && !older_rtx("AMD Radeon RX 7900 XTX") && !older_rtx(""));
    assert!(!older_rtx("NVIDIA RTX 2000 Ada Generation") && !older_rtx("NVIDIA RTX 3500 Ada Generation Laptop GPU"));
    assert!(!older_rtx("NVIDIA RTX PRO 2000 Blackwell") && !older_rtx("Quadro RTX 5000"));
    // A mark in the name (#1028).
    assert!(older_rtx("NVIDIA GeForce RTX\u{2122} 3080") && !older_rtx("NVIDIA GeForce RTX\u{2122} 5080"));
    // Ada workstation cards numbered 2000 and 3000 have DLSS Frame Generation of their own.
    assert!(!older_rtx("NVIDIA RTX 2000 Ada Generation") && !older_rtx("NVIDIA RTX 3000 Ada Generation Laptop GPU"));
}

/// `victory shader-model`'s answer is read as the model and the card asked, so that a
/// refusal names the card it measured (#1035); an answer without a card line still reads.
#[test]
fn the_shader_model_answer_names_its_card() {
    let answer = "card NVIDIA GeForce RTX 5070 Ti\r\nruntime C:\\WINDOWS\\SYSTEM32\\D3D12Core.dll\r\n6.8\r\n";
    assert_eq!(read_shader_model(answer), Some(((6, 8), Some("NVIDIA GeForce RTX 5070 Ti".to_owned()))));
    let older = "runtime C:\\Games\\D3D12\\D3D12Core.dll\r\n6.5\r\n";
    assert_eq!(read_shader_model(older), Some(((6, 5), None)));
    // no model: no answer, whatever else was printed
    let none = "card Intel(R) UHD Graphics 630\r\nruntime C:\\WINDOWS\\SYSTEM32\\D3D12Core.dll\r\nnone\r\n";
    assert_eq!(read_shader_model(none), None);
    assert_eq!(read_shader_model(""), None);
}

/// MFG Unlocker on is loaded only in a start with DLSS frame generation on or ready, the one
/// thing it unlocks: not with it off, as in #955's run, nor with FSR 3 picked.
#[test]
fn mfg_unlocker_is_loaded_only_with_dlss_frame_generation() {
    let dir = Path::new(r"C:\nvidia");
    let on = parse_menu("VICTORY_MFG_UNLOCKER=1\r\n");
    let loaded = |o: &Play, menu: &[(String, String)]| mfg_loaded(&settings(o, menu, Some(dir)).0);
    let mut o = options();
    // frame generation off and not made ready, the default
    assert!(!loaded(&o, &on));
    o.framegen = Some(2);
    assert!(loaded(&o, &on));
    assert!(!loaded(&o, &parse_menu("VICTORY_MFG_UNLOCKER=1\r\nVICTORY_MENU_FG_TYPE=fsr\r\n")));
    // the option off: never asked, or turned off in the menu
    assert!(!loaded(&o, &[]));
    assert!(!loaded(&o, &parse_menu("VICTORY_MFG_UNLOCKER=1\r\nVICTORY_MFG_UNLOCKER=\r\n")));
    // ready but off: the F1 menu switches it on while playing, so the mod is there for it
    o.framegen = None;
    o.framegen_ready = true;
    assert!(loaded(&o, &on));
    // without NVIDIA's files there is no DLSS, nor its frame generation
    assert!(!mfg_loaded(&settings(&o, &on, None).0));
}

/// Settings read again after `prepare` clears the others survive it.
#[test]
fn paths_and_the_named_card_are_kept() {
    for k in [
        "VICTORY_HOME",
        "VICTORY_ADAPTER",
        "VICTORY_CACHE_DIR",
        "VICTORY_DATA_DIR",
        "VICTORY_WHEEL_SCROLL_INVERT",
        "VICTORY_MAP_DRAG_SENS",
        "VICTORY_MAP_DRAG_INVERT",
        "VICTORY_MENU_MOUSE",
        "VICTORY_VEHICLE_AUTO_CENTER",
    ] {
        assert!(KEPT.contains(&k), "{k}");
    }
}

#[test]
fn controller_menu_mode_survives_startup_cleanup() {
    for key in ["VICTORY_MENU_PAD", "VICTORY_DUALSENSE", "VICTORY_DS_TRIGGERS",
        "VICTORY_DS_LIGHTBAR", "VICTORY_PROMPTS"] {
        assert!(!stale_switch(key), "{key}");
    }
    assert!(!KEPT.contains(&"VICTORY_MENU_ARGS"));
}

#[test]
fn stamps_are_dates() {
    assert_eq!(stamp(0), "19700101-000000");
    assert_eq!(stamp(1_795_753_200), "20261127-042000");
    assert_eq!(stamp(951_782_400), "20000229-000000");
}

/// The page files' most, as Windows keeps them; a size Windows manages is none.
#[test]
fn page_files_as_windows_keeps_them() {
    let files = |f: &[&str]| f.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(page_files_most_mb(&[]), Some(0), "no page file");
    assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys 16384 32768"])), Some(32768));
    assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys 1024 2048", r"D:\page files\pagefile.sys 4096 8192"])), Some(10240));
    // Managed by Windows: on every drive, for a drive, or "System managed size".
    assert_eq!(page_files_most_mb(&files(&[r"?:\pagefile.sys"])), None);
    assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys"])), None);
    assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys 0 0"])), None);
    assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys 1024 2048", r"D:\pagefile.sys 0 0"])), None);
    // Not read: no warning.
    assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys some 2048"])), None);
}

/// The warning before a start: RAM and page file under 52 GB, a size Windows manages never.
#[test]
fn memory_warned_under_52_gb() {
    const GB: u64 = 1 << 30;
    let files = |f: &[&str]| f.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let warning = memory_warning(32 * GB, &files(&[r"C:\pagefile.sys 4096 8192"])).expect("40 GB in all");
    assert!(warning.contains("at most 40 GB") && warning.contains("32 GB of RAM and a page file of at most 8 GB"), "{warning}");
    assert!(warning.contains("at least 20480 MB"), "{warning}");
    assert!(memory_warning(16 * GB, &[]).expect("16 GB in all").contains("no page file"));
    assert_eq!(memory_warning(32 * GB, &files(&[r"C:\pagefile.sys 16384 20480"])), None, "52 GB");
    assert_eq!(memory_warning(64 * GB, &[]), None);
    assert_eq!(memory_warning(16 * GB, &files(&[r"?:\pagefile.sys"])), None);
}
