/// One shader's panic is a failed shader; the next job still runs.
#[test]
fn a_shader_panic_does_not_escape_the_precompile_job() {
    let failed: Result<(), String> = super::contain_panic(|| panic!("bad shader"));
    assert_eq!(failed, Err("translation panicked: bad shader".to_owned()));
    assert_eq!(super::contain_panic(|| Ok::<_, String>(7)), Ok(7));
    let unknown: Result<(), String> =
        super::contain_panic(|| std::panic::panic_any(17_u32));
    assert_eq!(unknown, Err("translation panicked: non-string panic".to_owned()));
}

#[test]
fn progress_line_prints_against_the_totals() {
    assert_eq!(
        super::progress_line(25000, (812, 2410, 41, 100), 173.2),
        "25000 shaders in the cache, file 812 of 2410 (33 %, 41 % of bytes), 173 s"
    );
    assert_eq!(
        super::progress_line(1000, (1, 1, 0, 0), 0.0),
        "1000 shaders in the cache, file 1 of 1 (100 %, 0 % of bytes), 0 s"
    );
}

/// Shader dumps are game-derived, so a dump directory in the repo is refused.
#[test]
fn emit_dump_inside_repo_is_refused() {
    // SAFETY: no other test in this binary touches the environment.
    unsafe { std::env::set_var("VICTORY_EMIT_DUMP", env!("CARGO_MANIFEST_DIR")) };
    let missing = std::env::temp_dir().join("victory-translate-no-such-dir");
    let err = super::run(vec![missing], false, false, false, false, Some(1)).unwrap_err();
    // SAFETY: as above; unset so a later test's `run` is not refused.
    unsafe { std::env::remove_var("VICTORY_EMIT_DUMP") };
    assert!(
        matches!(
            err.downcast_ref(),
            Some(victory_core::PolicyError::InsideRepo { .. })
        ),
        "{err}"
    );
}
