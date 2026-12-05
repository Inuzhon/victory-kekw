//! An optional VIctory input snapshot. Legacy Palmhook hosts use the native readers.
use std::{cell::Cell, sync::RwLock};

use crate::pad;

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct VictoryInputV1 {
    pub keys: [u64; 4],
    pub pad_buttons: u32,
    pub pad_sticks: u32,
}

const _: () = assert!(size_of::<VictoryInputV1>() == 40 && align_of::<VictoryInputV1>() == 8);

pub type ReadInput = unsafe extern "C" fn(*mut VictoryInputV1) -> i32;
static READER: RwLock<Option<ReadInput>> = RwLock::new(None);
#[cfg(test)]
pub(crate) static TEST_BINDING: std::sync::Mutex<()> = std::sync::Mutex::new(());
thread_local! {
    static FRAME: Cell<Option<VictoryInputV1>> = const { Cell::new(None) };
}

/// Registers the host reader for all future ticks. A null reader restores local input.
///
/// # Safety
/// The function must remain callable until all active ticks complete and the binding is cleared.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_lua_bind_input_v1(reader: Option<ReadInput>) -> i32 {
    *READER.write().unwrap_or_else(|e| e.into_inner()) = reader;
    1
}

pub(crate) fn refresh() {
    let reader = *READER.read().unwrap_or_else(|e| e.into_inner());
    FRAME.set(reader.map(|read| {
        let mut frame = VictoryInputV1::default();
        // SAFETY: the host supplies a live reader; the result buffer has the negotiated layout.
        if unsafe { read(&mut frame) } == 1 {
            frame
        } else {
            VictoryInputV1::default()
        }
    }));
}

pub(crate) fn key(vk: u8) -> Option<bool> {
    FRAME
        .get()
        .map(|frame| frame.keys[usize::from(vk / 64)] & (1_u64 << (vk % 64)) != 0)
}

pub(crate) fn pad() -> Option<pad::Reading> {
    FRAME.get().map(|frame| pad::Reading {
        buttons: frame.pad_buttons & pad::ALL,
        sticks: frame.pad_sticks != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn one_host_snapshot_serves_keys_and_pad_and_failures_are_neutral() {
        let _exclusive = TEST_BINDING.lock().unwrap();
        static CALLS: AtomicU32 = AtomicU32::new(0);
        unsafe extern "C" fn read(out: *mut VictoryInputV1) -> i32 {
            if CALLS.fetch_add(1, Ordering::Relaxed) != 0 {
                return 0;
            }
            // SAFETY: refresh supplies a live writable output.
            unsafe {
                (*out).keys[1] = 1 << (b'W' - 64);
                (*out).pad_buttons = pad::A | pad::LT;
                (*out).pad_sticks = 1;
            }
            1
        }
        // SAFETY: read lives for the process, and refresh is synchronous.
        unsafe { victory_lua_bind_input_v1(Some(read)) };
        refresh();
        assert_eq!(key(b'W'), Some(true));
        assert_eq!(key(b'A'), Some(false));
        assert_eq!(
            pad(),
            Some(pad::Reading {
                buttons: pad::A | pad::LT,
                sticks: true
            })
        );
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
        refresh();
        assert_eq!(key(b'W'), Some(false));
        assert_eq!(pad(), Some(pad::Reading::default()));
        unsafe { victory_lua_bind_input_v1(None) };
        refresh();
        assert_eq!(key(b'W'), None);
        assert_eq!(pad(), None);
    }
}
