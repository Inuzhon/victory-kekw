use super::*;

#[test]
fn approach_checks_heading_across_north_and_rejects_another_floor() {
    let gate = Gate { position: [10.0, -6.0, 3.0], radius: 4.0, heading: 350.0, tolerance: 20.0 };
    assert!(gate.matches([11.0, -5.0, 3.3], 5.0));
    assert!(!gate.matches([11.0, -5.0, 3.3], 170.0));
    assert!(!gate.matches([11.0, -5.0, 5.0], 5.0));
    assert!(!gate.matches([13.0, -3.0, 3.3], 5.0));
}

#[test]
fn profile_uses_exact_keys_and_rejects_invalid_input() {
    let key = "1234567890abcdef1234567890abcdef";
    let text = format!("# porch\n10 -6 3 4 350 20\n{key}\n{}\n", key.to_ascii_uppercase());
    let parsed = Route::parse(&text, false).unwrap();
    assert!(!parsed.enabled);
    assert_eq!(parsed.keys, HashSet::from([key.to_owned()]));
    assert!(Route::parse("10 -6 3 4 350 20\n1234", true).is_err());
    assert!(Route::parse(&format!("10 -6 NaN 4 350 20\n{key}"), true).is_err());
}
