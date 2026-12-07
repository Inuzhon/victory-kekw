use super::*;

#[test]
fn companion_abi_copies_a_complete_reading_with_host_shortcuts_removed() {
    register_reader(|| {
        let mut frame = VictoryInputV1 { pad_buttons: 0x30004, pad_sticks: 1, ..Default::default() };
        for key in [0x01, 0x41, 0x70, 0x77, 0x78, 0xfe] { frame.set_key(key); }
        frame
    });
    let mut frame = VictoryInputV1::default();
    // SAFETY: null is explicitly supported, and the second pointer is writable.
    unsafe {
        assert_eq!(read_input(std::ptr::null_mut()), 0);
        assert_eq!(read_input(&mut frame), 1);
    }
    for key in RESERVED { assert!(!frame.key_down(key)); }
    for key in [0x01, 0x41, 0xfe] { assert!(frame.key_down(key)); }
    assert_eq!((frame.pad_buttons, frame.pad_sticks), (0x30004, 1));
}

#[test]
fn capture_preserves_host_shortcuts_and_resolves_modifier_families() {
    for vk in RESERVED {
        assert!(!captured_with(vk, |_| true));
    }
    assert!(captured_with(0xa3, |vk| vk == 0x11));
    assert!(captured_with(0xa0, |vk| vk == 0xa0));
    assert!(!captured_with(0xa1, |vk| vk == 0xa0));
    for vk in [1, 2, 4, 5, 6, 0x0d, 0x1b, 0x26, 0xfe] {
        assert!(captured_with(vk, |captured| captured == vk));
    }
}
