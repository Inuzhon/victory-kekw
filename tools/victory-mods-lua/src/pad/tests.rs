use super::*;

#[test]
fn names_and_numbers_parse() {
    assert_eq!(parse("A"), Some(A));
    assert_eq!(parse("rb + Left"), Some(RB | LEFT));
    assert_eq!(parse("0x204"), Some(RB | LEFT));
    assert_eq!(parse("516"), Some(RB | LEFT));
    assert_eq!(parse("LT+RT"), Some(LT | RT));
    for bad in ["", "Z", "A+", "0", "0x0400", "0x40000"] {
        assert_eq!(parse(bad), None, "{bad}");
    }
    for (name, bit) in NAMES {
        assert_eq!(name_of(bit), Some(name));
        assert_eq!(bit & ALL, bit);
    }
    // The same bits as the mod menu's.
    assert_eq!(
        (UP, RIGHT, LB, RB, A, B, X),
        (1, 8, 0x100, 0x200, 0x1000, 0x2000, 0x4000)
    );
}

#[test]
fn the_device_follows_the_last_input() {
    let mut tracker = Tracker::default();
    let none = |_: u8| false;
    let w = |key: u8| key == b'W';
    let pad = |buttons: u32| Reading {
        buttons,
        sticks: false,
    };
    // Held on the first reading: not a press, and not a switch.
    let first = tracker.update(pad(B), &none);
    assert_eq!(
        (first.device, first.pressed(B), first.down(B)),
        (Device::Keyboard, false, true)
    );
    assert_eq!(tracker.update(pad(0), &none).device, Device::Keyboard);
    // A key held while the pad is picked up does not switch back.
    let frame = tracker.update(pad(A), &w);
    assert_eq!((frame.device, frame.pressed(A)), (Device::Gamepad, true));
    assert!(!tracker.update(pad(A), &w).pressed(A));
    assert_eq!(tracker.update(pad(0), &w).device, Device::Gamepad);
    // Releasing and pressing a key does.
    assert_eq!(tracker.update(pad(0), &none).device, Device::Gamepad);
    assert_eq!(tracker.update(pad(0), &w).device, Device::Keyboard);
    // A stick leaving its dead zone is the pad again; one resting there
    // is not.
    let stick = Reading {
        buttons: 0,
        sticks: true,
    };
    assert_eq!(tracker.update(stick, &w).device, Device::Gamepad);
    assert_eq!(tracker.update(stick, &none).device, Device::Gamepad);
    assert_eq!(tracker.update(stick, &w).device, Device::Keyboard);
    assert_eq!(tracker.update(stick, &w).device, Device::Keyboard);
    // A held button is not a new press.
    tracker.update(pad(RB), &none);
    let frame = tracker.update(pad(RB | LEFT), &none);
    assert!(frame.pressed(RB | LEFT) && frame.pressed(LEFT) && !frame.pressed(RB));
    assert!(frame.down(RB) && !frame.down(0));
}
