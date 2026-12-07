use super::*;

#[test]
fn title_resistance_and_gameinput_vibration_can_drive_separate_sides() {
    let rumble = Triggers::rumble(0, u16::MAX);
    assert_eq!(rumble.right, [0x26, 0xff, 3, 0xff, 0xff, 0xff, 0x3f, 0, 0, 80, 0]);
    let resistance = title_effect(8, &[0, 8, 1, 8]).unwrap();
    assert_eq!(&resistance[..3], &[0x21, 0xff, 3]);
    assert_eq!(resistance[3] & 7, 0);
    assert_eq!(resistance[6] >> 3, 7);
    let mixed = Triggers { left: resistance, right: UNSET }.or(rumble);
    assert_eq!(mixed, Triggers { left: resistance, right: rumble.right });
    assert_eq!(mixed.transition(rumble), Triggers { left: OFF, right: rumble.right });
    assert_eq!(mixed.transition(Triggers::default()), Triggers { left: OFF, right: OFF });
    let released = mixed.updated(Triggers { left: OFF, right: UNSET });
    assert_eq!(released, rumble);
    assert_eq!(mixed.updated(Triggers::default()), mixed);
}

#[test]
fn a_break_uses_two_zones_and_one_strength() {
    assert_eq!(
        title_effect(4, &[4, 7, 8]),
        Some([0x25, 0x90, 0, 7, 0, 0, 0, 0, 0, 0, 0]),
    );
    assert_eq!(title_effect(4, &[9, 0, 8]).unwrap()[1..4], [0x80, 1, 7]);
    assert_eq!(title_effect(4, &[0, 1, 0]), Some(OFF));
}
