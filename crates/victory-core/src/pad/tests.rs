use super::{DEFAULT_KEYBOARD_BINDINGS, PadControl, current_keyboard_bindings, fallback_key};

#[test]
fn every_control_has_a_key_of_its_own() {
    let mut keys: Vec<u8> = PadControl::ALL.iter().map(|&c| fallback_key(c)).collect();
    keys.sort_unstable();
    keys.dedup();

    assert_eq!(keys.len(), 24);
}

#[test]
fn upgrades_the_previous_generated_layout_but_keeps_custom_bindings() {
    let previous = DEFAULT_KEYBOARD_BINDINGS
        .replace("B = C, Backspace", "B = R, Backspace")
        .replace("X = R, Space", "X = Space")
        .replace("RB = E", "RB = Q")
        .replace("View = M", "View = V")
        .replace("Sensitivity = 0.135", "Sensitivity = 0.291")
        .replace('\n', "\r\n");
    let expected = DEFAULT_KEYBOARD_BINDINGS
        .replace("Sensitivity = 0.135", "Sensitivity = 0.291")
        .replace('\n', "\r\n");
    assert_eq!(current_keyboard_bindings(&previous), expected);
    assert_eq!(current_keyboard_bindings(&expected), expected);

    let custom = previous.replace("Y = F", "Y = G");
    assert_eq!(current_keyboard_bindings(&custom), custom);
}
