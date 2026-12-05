//! Controllers: XInput button bits and their names, one reading of every
//! connected pad per tick, and which device the player used last.
//!
//! The bits are XInput's `wButtons` bits, the same as the mod menu's, plus
//! two of our own above them for the triggers. Readings OR the pads in all
//! four slots together, like the mod menu.

use std::time::Instant;

pub(crate) const UP: u32 = 0x0001;
pub(crate) const DOWN: u32 = 0x0002;
pub(crate) const LEFT: u32 = 0x0004;
pub(crate) const RIGHT: u32 = 0x0008;
pub(crate) const START: u32 = 0x0010;
pub(crate) const BACK: u32 = 0x0020;
pub(crate) const LS: u32 = 0x0040;
pub(crate) const RS: u32 = 0x0080;
pub(crate) const LB: u32 = 0x0100;
pub(crate) const RB: u32 = 0x0200;
pub(crate) const A: u32 = 0x1000;
pub(crate) const B: u32 = 0x2000;
pub(crate) const X: u32 = 0x4000;
pub(crate) const Y: u32 = 0x8000;
/// A trigger pulled past [`TRIGGER_THRESHOLD`]; not an XInput bit.
pub(crate) const LT: u32 = 0x1_0000;
pub(crate) const RT: u32 = 0x2_0000;

/// Every bit a reading can hold.
pub(crate) const ALL: u32 = 0x3_F3FF;
/// The bits the runtime can keep from the title: the real buttons.
pub(crate) const CAPTURABLE: u32 = 0xF3FF;
/// What a menu reads while open: up, down, select and back.
pub(crate) const MENU: u32 = UP | DOWN | A | B;
/// The default Lua menu toggle, clear of the mod menu's RB + X and
/// RB + D-pad right.
pub(crate) const DEFAULT_MENU_COMBO: u32 = RB | LEFT;

/// Names, in the order `vi.pad` documents them.
pub(crate) const NAMES: [(&str, u32); 16] = [
    ("UP", UP),
    ("DOWN", DOWN),
    ("LEFT", LEFT),
    ("RIGHT", RIGHT),
    ("START", START),
    ("BACK", BACK),
    ("LS", LS),
    ("RS", RS),
    ("LB", LB),
    ("RB", RB),
    ("A", A),
    ("B", B),
    ("X", X),
    ("Y", Y),
    ("LT", LT),
    ("RT", RT),
];

/// The name of one button bit.
pub(crate) fn name_of(bit: u32) -> Option<&'static str> {
    NAMES
        .iter()
        .find(|(_, value)| *value == bit)
        .map(|(name, _)| *name)
}

/// Buttons from text: names joined by `+` (`"RB+LEFT"`, any case) or a
/// number (`"0x204"`, `"516"`). `None` for anything else, or nothing.
pub(crate) fn parse(text: &str) -> Option<u32> {
    let text = text.trim();
    let number = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse::<u32>().ok(),
    };
    let bits = match number {
        Some(bits) => bits,
        None => text.split('+').try_fold(0, |bits, part| {
            let part = part.trim();
            NAMES
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(part))
                .map(|(_, bit)| bits | bit)
        })?,
    };
    (bits != 0 && bits & !ALL == 0).then_some(bits)
}

/// One reading of the pads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Reading {
    /// Buttons held on any pad, with [`LT`] and [`RT`].
    pub buttons: u32,
    /// A stick is pushed past its dead zone.
    pub sticks: bool,
}

/// The device whose prompts a mod should show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Device {
    #[default]
    Keyboard,
    Gamepad,
}

impl Device {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Keyboard => "keyboard",
            Self::Gamepad => "gamepad",
        }
    }
}

/// What the mods see of the pads on one tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Frame {
    pub now: u32,
    pub before: u32,
    pub device: Device,
}

impl Frame {
    /// Every bit of `bits` held now.
    pub(crate) fn down(&self, bits: u32) -> bool {
        bits != 0 && self.now & bits == bits
    }

    /// Every bit of `bits` held now, and not all of them on the last tick.
    pub(crate) fn pressed(&self, bits: u32) -> bool {
        self.down(bits) && self.before & bits != bits
    }
}

type Keys = [u64; 4];

/// Keyboard keys and mouse buttons held, one bit per virtual key.
fn held_keys(keys: &dyn Fn(u8) -> bool) -> Keys {
    let mut held = [0; 4];
    for key in 1..=254_u8 {
        if keys(key) {
            held[usize::from(key / 64)] |= 1 << (key % 64);
        }
    }
    held
}

/// Turns readings into frames and follows the device in use: the pad after
/// a button press or a stick leaving its dead zone, the keyboard after any
/// key or mouse button goes down. The keyboard is only scanned while the
/// pad is the device, to notice a switch back.
#[derive(Default)]
pub(crate) struct Tracker {
    /// No reading yet: buttons held on the first one are not presses.
    started: bool,
    now: u32,
    sticks: bool,
    device: Device,
    keys: Keys,
}

impl Tracker {
    pub(crate) fn update(&mut self, reading: Reading, keys: &dyn Fn(u8) -> bool) -> Frame {
        let before = self.now;
        self.now = reading.buttons & ALL;
        let before = if std::mem::replace(&mut self.started, true) {
            before
        } else {
            self.now
        };
        let moved = reading.sticks && !self.sticks;
        self.sticks = reading.sticks;
        if self.device == Device::Gamepad {
            let held = held_keys(keys);
            if held.iter().zip(self.keys).any(|(now, was)| now & !was != 0) {
                self.device = Device::Keyboard;
            }
            self.keys = held;
        }
        if self.now & !before != 0 || moved {
            if self.device == Device::Keyboard {
                // Keys held now are not a switch back.
                self.keys = held_keys(keys);
            }
            self.device = Device::Gamepad;
        }
        Frame {
            now: self.now,
            before,
            device: self.device,
        }
    }
}

/// Reads the four XInput slots. A slot without a pad is asked again only
/// after a second.
#[derive(Default)]
pub(crate) struct Reader {
    empty_until: [Option<Instant>; 4],
}

#[cfg(windows)]
mod xinput {
    use std::time::Duration;

    /// XInput's own thresholds.
    pub const TRIGGER_THRESHOLD: u8 = 30;
    pub const LEFT_DEADZONE: i32 = 7849;
    pub const RIGHT_DEADZONE: i32 = 8689;
    /// Asking XInput about an empty slot is slow; look again this often.
    pub const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);

    #[repr(C)]
    #[derive(Default)]
    pub struct Gamepad {
        pub buttons: u16,
        pub left_trigger: u8,
        pub right_trigger: u8,
        pub thumb_lx: i16,
        pub thumb_ly: i16,
        pub thumb_rx: i16,
        pub thumb_ry: i16,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct State {
        pub packet: u32,
        pub gamepad: Gamepad,
    }

    #[link(name = "xinput1_4", kind = "raw-dylib")]
    unsafe extern "system" {
        pub fn XInputGetState(user_index: u32, state: *mut State) -> u32;
    }
}

impl Reader {
    #[cfg(windows)]
    pub(crate) fn read(&mut self) -> Reading {
        let now = Instant::now();
        let mut reading = Reading::default();
        for (slot, empty_until) in self.empty_until.iter_mut().enumerate() {
            if empty_until.is_some_and(|until| now < until) {
                continue;
            }
            let mut state = xinput::State::default();
            // SAFETY: a slot index below 4 and room for the state.
            if unsafe { xinput::XInputGetState(slot as u32, &mut state) } != 0 {
                *empty_until = Some(now + xinput::EMPTY_SLOT_RECHECK);
                continue;
            }
            *empty_until = None;
            reading = reading.merge(&state.gamepad);
        }
        reading
    }

    #[cfg(not(windows))]
    #[allow(clippy::unused_self)]
    pub(crate) fn read(&mut self) -> Reading {
        let _ = &self.empty_until;
        Reading::default()
    }
}

impl Reading {
    #[cfg(windows)]
    fn merge(mut self, pad: &xinput::Gamepad) -> Self {
        use xinput::{LEFT_DEADZONE, RIGHT_DEADZONE, TRIGGER_THRESHOLD};
        self.buttons |= u32::from(pad.buttons) & CAPTURABLE;
        if pad.left_trigger > TRIGGER_THRESHOLD {
            self.buttons |= LT;
        }
        if pad.right_trigger > TRIGGER_THRESHOLD {
            self.buttons |= RT;
        }
        let past =
            |x: i16, y: i16, zone: i32| i32::from(x).abs() > zone || i32::from(y).abs() > zone;
        self.sticks |= past(pad.thumb_lx, pad.thumb_ly, LEFT_DEADZONE)
            || past(pad.thumb_rx, pad.thumb_ry, RIGHT_DEADZONE);
        self
    }
}

#[cfg(test)]
mod tests {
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
}
