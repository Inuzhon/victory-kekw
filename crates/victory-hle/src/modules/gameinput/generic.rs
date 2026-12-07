//! Generic HID pads: any HID joystick or gamepad that XInput does not list
//! and that is not one of the Sony pads [`super::playstation`] reads. The
//! no-name USB pads sold as "PC Controller" or "USB Gamepad" (DragonRise and
//! alike), Logitech's pads in DirectInput mode and Nintendo's Switch Pro
//! Controller over Bluetooth are such pads. Their reports are read through
//! Windows' HID parser, by the usages their descriptors give: X and Y the
//! left stick, Z and Rz (else Rx and Ry) the right one, the hat switch the
//! D-pad, the buttons by number. No standard says which number is which
//! button, so the layout is picked by vendor ([`Layout::for_pad`]; the
//! PlayStation look-alike one was checked on a DragonRise "PC Controller",
//! 0079:0126, the others follow those pads' usual numbering), and
//! `VICTORY_PAD_BUTTONS` sets one of its own; `victory pads` shows the
//! numbers a pad sends. These pads do not rumble (they have no common way
//! to). A scan thread looks for new pads every [`SCAN`]; each pad has a
//! reader thread that keeps its latest state until the pad goes away.
//!
//! After FrancescoGelosoEterea/VIscosity, commit d8db7a0
//! (`gameinput/hid.rs`), GPL-3.0 like this crate: the axes' assignment and
//! the order of `VICTORY_PAD_BUTTONS` are its.

use super::{
    A, B, DOWN, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y,
};

/// The Generic Desktop page: the six axes X (0x30) to Rz (0x35), the hat
/// switch, and the Start, Select and D-pad buttons some pads give.
const GENERIC_DESKTOP: u16 = 0x01;
const USAGE_X: u16 = 0x30;
const AXES: usize = 6;
const USAGE_HAT: u16 = 0x39;
const USAGE_START: u16 = 0x3D;
const USAGE_SELECT: u16 = 0x3E;
const DESKTOP_BUTTONS: [(u16, u32); 6] = [
    (USAGE_START, MENU),
    (USAGE_SELECT, VIEW),
    (0x90, UP),
    (0x91, DOWN),
    (0x92, RIGHT),
    (0x93, LEFT),
];
/// HID's button page: button 1 is usage 1, and so on.
const BUTTON_PAGE: u16 = 0x09;
/// The top-level collections of pads: joystick and gamepad (on the Generic
/// Desktop page). Not the multi-axis controller (0x08), which 3D mice are.
const PAD_USAGES: [u16; 2] = [0x04, 0x05];

/// The connection ids of generic pads have this bit; those of Sony's pads
/// do not.
pub(super) const ID: u64 = 1 << 63;

/// Names of the axes, X to Rz.
const AXIS_NAMES: [&str; AXES] = ["X", "Y", "Z", "Rx", "Ry", "Rz"];

/// What each entry of a [`Layout`] presses: A, B, X, Y, the shoulders, the
/// triggers (as the triggers, fully), View, Menu, the stick clicks, and up,
/// down, left and right for pads that give their D-pad as buttons.
const TARGETS: [u32; 16] = [
    A,
    B,
    X,
    Y,
    LEFT_SHOULDER,
    RIGHT_SHOULDER,
    0,
    0,
    VIEW,
    MENU,
    LEFT_STICK,
    RIGHT_STICK,
    UP,
    DOWN,
    LEFT,
    RIGHT,
];
const LEFT_TRIGGER: usize = 6;
const RIGHT_TRIGGER: usize = 7;

/// A pad's buttons by HID number (1 the first, 0 none), in the order of
/// [`TARGETS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Layout([u16; 16]);

impl Layout {
    /// The PlayStation look-alikes most no-name pads are: 1 triangle
    /// (north), 2 circle (east), 3 cross (south), 4 square (west), 5 L1, 6 R1,
    /// 7 L2, 8 R2, 9 select, 10 start, 11 L3, 12 R3.
    const PLAYSTATION: Layout = Layout([3, 2, 4, 1, 5, 6, 7, 8, 9, 10, 11, 12, 0, 0, 0, 0]);
    /// DirectInput's usual order (Logitech's pads): 1 west, 2 south, 3 east,
    /// 4 north, the rest as above.
    const DIRECTINPUT: Layout = Layout([2, 3, 1, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0, 0, 0, 0]);
    /// Nintendo's Switch Pro Controller: 1 south (B), 2 east (A), 3 west
    /// (Y), 4 north (X), then L, R, ZL, ZR, minus, plus and the sticks; by
    /// position, as the console's pad has its buttons.
    const NINTENDO: Layout = Layout([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0, 0, 0, 0]);

    /// The layout pads of this vendor have.
    fn for_pad(vendor: u16) -> Layout {
        match vendor {
            0x046D => Layout::DIRECTINPUT,
            0x057E => Layout::NINTENDO,
            _ => Layout::PLAYSTATION,
        }
    }

    /// `VICTORY_PAD_BUTTONS`: 12 button numbers, comma-separated, for A, B,
    /// X, Y, LB, RB, LT, RT, View, Menu, LS, RS (0 for none), and 4 more for
    /// up, down, left and right where the pad gives its D-pad as buttons.
    /// `None` for anything else.
    fn parse(text: &str) -> Option<Layout> {
        let numbers = text
            .split(',')
            .map(|n| n.trim().parse::<u16>().ok())
            .collect::<Option<Vec<u16>>>()?;
        if numbers.len() != 12 && numbers.len() != 16 {
            return None;
        }
        let mut layout = [0; 16];
        layout[..numbers.len()].copy_from_slice(&numbers);
        Some(Layout(layout))
    }

    /// As `VICTORY_PAD_BUTTONS` would give it.
    fn text(&self) -> String {
        let end = if self.0[12..].iter().all(|&n| n == 0) {
            12
        } else {
            16
        };
        let numbers: Vec<String> = self.0[..end].iter().map(u16::to_string).collect();
        numbers.join(",")
    }
}

/// A value's logical range, as a pad's descriptor gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Range {
    min: i64,
    max: i64,
    /// Values below zero are possible: the raw bits are sign-extended.
    signed: bool,
    bits: u32,
}

impl Range {
    /// The range of a value `bits` wide, `None` when it is empty. A maximum
    /// below the minimum is an unsigned one whose top bit was taken for the
    /// sign (255 in 8 bits given as -1, which some pads do): it reads as
    /// unsigned.
    fn new(min: i32, max: i32, bits: u16) -> Option<Range> {
        let bits = u32::from(bits).clamp(1, 32);
        let mask = (1i64 << bits) - 1;
        let (mut min, mut max, mut signed) = (i64::from(min), i64::from(max), min < 0);
        if max < min {
            (min, max, signed) = (min & mask, max & mask, false);
        }
        (max > min).then_some(Range {
            min,
            max,
            signed,
            bits,
        })
    }

    /// The value of these raw bits (HID's parser leaves the sign to us).
    fn value(self, raw: u32) -> i64 {
        let raw = i64::from(raw) & ((1i64 << self.bits) - 1);
        if self.signed && raw >> (self.bits - 1) & 1 != 0 {
            raw - (1i64 << self.bits)
        } else {
            raw
        }
    }

    /// -1 to 1 across the range.
    fn stick(self, value: i64) -> f32 {
        let span = (self.max - self.min) as f64;
        ((2.0 * (value - self.min) as f64 / span - 1.0) as f32).clamp(-1.0, 1.0)
    }

    /// 0 to 1 across the range.
    fn trigger(self, value: i64) -> f32 {
        let span = (self.max - self.min) as f64;
        (((value - self.min) as f64 / span) as f32).clamp(0.0, 1.0)
    }
}

/// What a pad's reports hold: the range of each axis it has (X to Rz) and
/// of its hat switch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Shape {
    axes: [Option<Range>; AXES],
    hat: Option<Range>,
}

impl Shape {
    /// "X Y Z Rz, hat".
    fn describe(&self) -> String {
        let mut names: Vec<&str> = AXIS_NAMES
            .iter()
            .zip(self.axes)
            .filter_map(|(name, range)| range.map(|_| *name))
            .collect();
        if self.hat.is_some() {
            names.push("hat");
        }
        if names.is_empty() {
            "no axes".to_owned()
        } else {
            names.join(" ")
        }
    }
}

/// What a pad's reports said last: the raw value of each axis and of the
/// hat, `None` until a report had it; the buttons held, by number; the
/// Generic Desktop buttons held (Start, Select, the D-pad), by usage.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Raw {
    axes: [Option<i64>; AXES],
    hat: Option<i64>,
    buttons: Vec<u16>,
    desktop: Vec<u16>,
}

/// A hat switch's value as the D-pad: its first value up, then clockwise in
/// eighths (in quarters for a four-way hat); anything outside its range
/// (the null state of a pad at rest) is the centre.
fn hat(range: Range, value: i64) -> u32 {
    if value < range.min || value > range.max {
        return 0;
    }
    let step = value - range.min;
    let eighths = if range.max - range.min + 1 == 4 {
        step * 2
    } else {
        step
    };
    match eighths {
        0 => UP,
        1 => UP | RIGHT,
        2 => RIGHT,
        3 => RIGHT | DOWN,
        4 => DOWN,
        5 => DOWN | LEFT,
        6 => LEFT,
        7 => LEFT | UP,
        _ => 0,
    }
}

/// The axes a pad holds at their centre at rest: all it has but Rx and Ry
/// where they are the triggers (beside Z and Rz, in [`state`]).
fn centred(shape: &Shape) -> [bool; AXES] {
    let triggers = shape.axes[2].is_some() && shape.axes[5].is_some();
    std::array::from_fn(|i| shape.axes[i].is_some() && !(triggers && (i == 3 || i == 4)))
}

/// Whether an axis that should rest at its centre is far from it in the
/// first report that has it: a throttle, a pedal or a slider (a flight
/// stick's, a wheel's) rather than a pad's stick. Such an axis is not read
/// for that connection, so it cannot hold a stick or a trigger down.
pub(super) fn off_centre(shape: &Shape, axis: usize, value: i64) -> bool {
    centred(shape)[axis] && shape.axes[axis].is_some_and(|r| r.stick(value).abs() > 0.5)
}

/// The console pad a generic pad's last reports make. X and Y are the left
/// stick. Z and Rz are the right one where the pad has both, and then Rx and
/// Ry, if it has them, the triggers; else Rx and Ry are the right stick, and
/// Z, if there, both triggers on one axis (as DirectInput gives an Xbox
/// pad's: the left one above the centre, the right one below). Down is
/// positive on the pad, up is here. The hat and the D-pad buttons are the
/// D-pad; the trigger buttons press the triggers fully.
pub(super) fn state(shape: &Shape, raw: &Raw, layout: &Layout) -> PadState {
    let has = |i: usize| shape.axes[i].is_some();
    let stick = |i: usize| Some(shape.axes[i]?.stick(raw.axes[i]?));
    let trigger = |i: usize| Some(shape.axes[i]?.trigger(raw.axes[i]?));
    let (right, (left_trigger, right_trigger)) = if has(2) && has(5) {
        let triggers = (trigger(3).unwrap_or(0.0), trigger(4).unwrap_or(0.0));
        ((stick(2), stick(5)), triggers)
    } else {
        let z = stick(2).unwrap_or(0.0);
        ((stick(3), stick(4)), (z.max(0.0), (-z).max(0.0)))
    };
    let held = |n: u16| n != 0 && raw.buttons.contains(&n);
    let mut buttons = shape.hat.zip(raw.hat).map_or(0, |(range, v)| hat(range, v));
    for (&n, bit) in layout.0.iter().zip(TARGETS) {
        if held(n) {
            buttons |= bit;
        }
    }
    for (usage, bit) in DESKTOP_BUTTONS {
        if raw.desktop.contains(&usage) {
            buttons |= bit;
        }
    }
    let pressed = |n: u16| if held(n) { 1.0 } else { 0.0 };
    PadState {
        buttons,
        left_trigger: left_trigger.max(pressed(layout.0[LEFT_TRIGGER])),
        right_trigger: right_trigger.max(pressed(layout.0[RIGHT_TRIGGER])),
        left_x: stick(0).unwrap_or(0.0),
        left_y: -stick(1).unwrap_or(0.0),
        right_x: right.0.unwrap_or(0.0),
        right_y: -right.1.unwrap_or(0.0),
    }
}

/// `VICTORY_GENERIC_PADS=0` reads no generic pad.
pub(super) fn enabled() -> bool {
    std::env::var_os("VICTORY_GENERIC_PADS").is_none_or(|v| v != "0")
}

/// The layout for a pad of this vendor: `VICTORY_PAD_BUTTONS`'s when set
/// (and readable), else the vendor's.
fn layout(vendor: u16) -> Layout {
    let set = std::env::var("VICTORY_PAD_BUTTONS")
        .ok()
        .filter(|t| !t.trim().is_empty());
    match set.as_deref().map(|t| (t, Layout::parse(t))) {
        Some((_, Some(layout))) => layout,
        Some((text, None)) => {
            tracing::warn!(
                text,
                "VICTORY_PAD_BUTTONS: not 12 or 16 button numbers; the pad's own layout is used"
            );
            Layout::for_pad(vendor)
        }
        None => Layout::for_pad(vendor),
    }
}

/// The console pad's buttons and triggers held, by name ("A LB LT").
fn names(pad: &PadState) -> String {
    const NAMES: [(u32, &str); 14] = [
        (A, "A"),
        (B, "B"),
        (X, "X"),
        (Y, "Y"),
        (LEFT_SHOULDER, "LB"),
        (RIGHT_SHOULDER, "RB"),
        (VIEW, "View"),
        (MENU, "Menu"),
        (LEFT_STICK, "LS"),
        (RIGHT_STICK, "RS"),
        (UP, "Up"),
        (DOWN, "Down"),
        (LEFT, "Left"),
        (RIGHT, "Right"),
    ];
    let mut held: Vec<String> = NAMES
        .iter()
        .filter(|(bit, _)| pad.buttons & bit != 0)
        .map(|(_, name)| (*name).to_owned())
        .collect();
    for (name, value) in [("LT", pad.left_trigger), ("RT", pad.right_trigger)] {
        if value > 0.05 {
            held.push(format!("{name} {value:.2}"));
        }
    }
    if held.is_empty() {
        "-".to_owned()
    } else {
        held.join(" ")
    }
}

/// One line of `victory pads` for a pad's last reports: the buttons held by
/// number, the axes and hat, and what the console pad gets.
fn line(shape: &Shape, raw: &Raw, pad: &PadState) -> String {
    let mut parts = vec![format!("buttons {:?}", raw.buttons)];
    for ((name, range), value) in AXIS_NAMES.iter().zip(shape.axes).zip(raw.axes) {
        if let (Some(range), Some(value)) = (range, value) {
            parts.push(format!("{name} {:+.2}", range.stick(value)));
        }
    }
    if let (Some(_), Some(value)) = (shape.hat, raw.hat) {
        parts.push(format!("hat {value}"));
    }
    if !raw.desktop.is_empty() {
        parts.push(format!("desktop {:02X?}", raw.desktop));
    }
    format!(
        "{}  ->  {}  (sticks L {:+.2} {:+.2} R {:+.2} {:+.2})",
        parts.join(", "),
        names(pad),
        pad.left_x,
        pad.left_y,
        pad.right_x,
        pad.right_y
    )
}

#[cfg(windows)]
pub(super) use host::{monitor, pads};

#[cfg(windows)]
mod host;

#[cfg(test)]
mod tests;
