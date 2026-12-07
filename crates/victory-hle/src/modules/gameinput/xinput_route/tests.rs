use super::XInputRoute;

#[test]
fn native_mnk_keeps_xinput_in_gameplay_with_bindings_loaded() {
    assert_eq!(XInputRoute::for_poll(false, true, true), XInputRoute::Gameplay);
}

#[test]
fn legacy_mnk_keeps_xinput_for_the_menu_only() {
    assert_eq!(XInputRoute::for_poll(false, false, true), XInputRoute::MenuOnly);
}

#[test]
fn dualsense_only_leaves_xinput_off() {
    assert_eq!(XInputRoute::for_poll(true, true, true), XInputRoute::Off);
}

#[test]
fn no_mnk_bindings_leaves_xinput_in_gameplay() {
    assert_eq!(XInputRoute::for_poll(false, false, false), XInputRoute::Gameplay);
}
