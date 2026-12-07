use super::*;

#[test]
fn parses_lines() {
    let t = parse("# a comment\nVICTORY_A=1\n  VICTORY_B = two words \n\nOTHER=3\nVICTORY_=4\nnoequals\nVICTORY_A=5\nVICTORY_C=\n");
    assert_eq!(
        t,
        vec![("VICTORY_A".into(), "5".into()), ("VICTORY_B".into(), "two words".into()), ("VICTORY_C".into(), "".into())]
    );
    assert_eq!(describe(&t), "VICTORY_A=5 VICTORY_B=two words VICTORY_C=");
    assert_eq!(describe(&[]), "defaults");
}

#[test]
fn table_overrides_then_environment() {
    // Names no other test uses.
    ACTIVE.store(true, Relaxed);
    *lock(&TABLE) = vec![("VICTORY_HOT_TEST_X".into(), "7".into())];
    assert_eq!(over("VICTORY_HOT_TEST_X").as_deref(), Some("7"));
    assert_eq!(var("VICTORY_HOT_TEST_X").as_deref(), Some("7"));
    assert_eq!(var("VICTORY_HOT_TEST_NONE"), None);
    *lock(&TABLE) = Vec::new();
    assert_eq!(over("VICTORY_HOT_TEST_X"), None);
    ACTIVE.store(false, Relaxed);
    assert_eq!(over("VICTORY_HOT_TEST_X"), None);
}

#[test]
fn reload_follows_file_changes() {
    let path = std::env::temp_dir().join(format!("victory-hot-ab-test-{}.txt", std::process::id()));
    std::fs::write(&path, "VICTORY_HOT_TEST_Y=1\n").unwrap();
    let now = Instant::now();
    let mut r = Run {
        path: path.clone(),
        seen: None,
        checked: now,
        frame: 3,
        segment: 0,
        settings: String::new(),
        began: now,
        logged: now,
        frames: vec![1.0],
    };
    assert!(r.reload(now));
    assert_eq!((r.segment, r.settings.as_str()), (1, "VICTORY_HOT_TEST_Y=1"));
    assert!(r.frames.is_empty());
    assert!(!r.reload(now));
    std::fs::write(&path, "VICTORY_HOT_TEST_Y=2\n").unwrap();
    let t = std::fs::metadata(&path).unwrap().modified().unwrap() + Duration::from_secs(2);
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(t).unwrap();
    assert!(r.reload(now));
    assert_eq!((r.segment, r.settings.as_str()), (2, "VICTORY_HOT_TEST_Y=2"));
    *lock(&TABLE) = Vec::new();
    let _ = std::fs::remove_file(&path);
}

#[test]
fn summary_median_and_p90() {
    assert_eq!(summary(&[]), (0.0, 0.0));
    let v: Vec<f32> = (1..=10).map(|n| n as f32).collect();
    assert_eq!(summary(&v), (6.0, 9.0));
}
