use super::*;

/// Each switch is among the `VICTORY_*` names `build.rs` finds, so its
/// value joins the translation fingerprint and the shader cache's key.
#[test]
fn every_rewrite_has_a_switch_in_the_fingerprint() {
    for (r, name) in SWITCHES {
        assert!(
            env!("VICTORY_SHADER_SWITCHES").split(',').any(|n| n == name),
            "{r:?}: {name}"
        );
    }
    let all = SWITCHES.iter().fold(0, |s, (r, _)| s | *r as u32);
    assert_eq!(all, ALL);
}

#[test]
fn the_multiply_rewrite_requires_explicit_opt_in() {
    assert_eq!(configured(|_| None), ALL & !(Rewrite::LegacyMulSelf as u32));
    assert_eq!(configured(|name| (name == "VICTORY_MUL_SELF").then(|| "1".into())), ALL);
    assert_eq!(configured(|_| Some("0".into())), 0);
    with(Rewrite::Med3Clamp as u32, || {
        assert!(on(Rewrite::Med3Clamp));
        assert!(!on(Rewrite::MinMaxNonzero));
    });
    with(0, || assert!(!on(Rewrite::Med3Clamp)));
    with(ALL, || assert!(on(Rewrite::MinMaxNonzero)));
}
