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
mod tests;
