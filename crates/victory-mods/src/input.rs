//! The Lua companion and the GameInput poller share a physical, pre-capture reading.
use std::sync::OnceLock;

/// Version 1 of the companion's input ABI. Keys use Windows VK bit numbers.
/// Buttons use XInput bits plus LT and RT at bits 16 and 17.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VictoryInputV1 {
    pub keys: [u64; 4],
    pub pad_buttons: u32,
    /// One if any physical stick is outside its dead zone.
    pub pad_sticks: u32,
}

const _: () = assert!(size_of::<VictoryInputV1>() == 40);

impl VictoryInputV1 {
    pub fn key_down(&self, vk: u8) -> bool {
        self.keys[usize::from(vk / 64)] & (1_u64 << (vk % 64)) != 0
    }

    pub fn set_key(&mut self, vk: u8) {
        self.keys[usize::from(vk / 64)] |= 1_u64 << (vk % 64);
    }
}

static READER: OnceLock<fn() -> VictoryInputV1> = OnceLock::new();

/// GameInput owns focus, physical device selection, and the latest coherent reading.
pub fn register_reader(read: fn() -> VictoryInputV1) {
    let _ = READER.set(read);
}

/// Returns one for a complete reading, including a neutral reading without focus.
///
/// # Safety
/// A non-null `out` must point to writable, aligned space for one `VictoryInputV1`.
pub unsafe extern "C" fn read_input(out: *mut VictoryInputV1) -> i32 {
    if out.is_null() {
        return 0;
    }
    let mut reading = READER.get().map_or_else(VictoryInputV1::default, |read| read());
    for key in RESERVED {
        reading.keys[usize::from(key / 64)] &= !(1_u64 << (key % 64));
    }
    // SAFETY: the caller provided a valid output pointer as required above.
    unsafe { out.write(reading) };
    1
}

// F1 owns settings, F8 camera centering, and F9 mouse capture.
const RESERVED: [u8; 3] = [0x70, 0x77, 0x78];

fn captured_with(vk: u8, captured: impl Fn(u8) -> bool) -> bool {
    if RESERVED.contains(&vk) {
        return false;
    }
    let family = match vk {
        0xa0 | 0xa1 => Some(0x10),
        0xa2 | 0xa3 => Some(0x11),
        0xa4 | 0xa5 => Some(0x12),
        _ => None,
    };
    captured(vk) || family.is_some_and(captured)
}

pub fn key_captured(vk: u8) -> bool {
    crate::active() && captured_with(vk, palmhook_host::capture::key)
}

pub fn captured_pad_buttons() -> u16 {
    if crate::active() {
        palmhook_host::capture::pad_buttons()
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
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
}
