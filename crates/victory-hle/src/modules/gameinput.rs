//! `gameinput.dll`: input devices from the host. Gamepads come from XInput
//! (host slots 0-3) and, while XInput lists none (or, with
//! `VICTORY_DUALSENSE=1`, in the slots it leaves empty), from HID
//! ([`playstation`]: DualShock 4, DualSense, DualSense Edge; [`generic`]:
//! any other HID joystick or gamepad; `stadia`: Google's Stadia controller);
//! while none is
//! connected, the keyboard drives one
//! stand-in gamepad (`FALLBACK_BUTTONS`). The keyboard is a device of its own
//! too. A poll thread turns host state into readings (a new one per change)
//! and runs device callbacks on connect and disconnect.
#![allow(non_snake_case)]
// Title code calls these through the objects, passing pointers the real API
// would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

mod pads;
mod ui;
mod pads2;
mod registration;
mod prompts;
mod hub;
mod report;
mod mouse;
mod types;

pub use pads::*;
pub(crate) use ui::*;
pub(crate) use pads2::*;
pub(crate) use registration::*;
pub use prompts::*;
pub(crate) use hub::*;
pub(crate) use report::*;
pub(crate) use mouse::*;
pub use types::*;

use victory_core::pad::{PadControl, VK_BACK, VK_DOWN, VK_UP, fallback_key};

use super::xasync::{E_INVALIDARG, E_NOTIMPL};
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleExport, HleModule};

// PS5 pads (DualSense, DualSense Edge) read straight from HID, USB or Bluetooth (from AnyXboxX's VIctory copy);
// PS4 pads (DualShock 4) and rumble from FrancescoGelosoEterea/VIscosity (d8db7a0).
#[cfg(any(windows, test))]
mod playstation;

// Any other HID pad (no-name USB pads and the like), after VIscosity (d8db7a0).
#[cfg(any(windows, test))]
mod generic;

// Stadia controllers read straight from HID (Bluetooth or USB).
#[cfg(windows)]
mod stadia;

#[cfg(any(windows, test))]
mod menu_pad;

#[cfg(windows)]
#[path = "mnk.rs"]
pub(super) mod mnk;

/// The pads' readings written to a file, and played back from one, for test
/// runs nobody sits at: `VICTORY_INPUT_RECORD=<file>` writes every change of
/// a pad's reading with the milliseconds since the first poll;
/// `VICTORY_INPUT_REPLAY=<file>` gives the title those readings at those
/// times instead of the pads'. A line is `ms slot -` (no pad) or
/// `ms slot buttons lt rt lx ly rx ry`, all in hex (the floats' bits). In a
/// replayed file a line `wait` holds the readings until the file
/// `<file>.go` exists; the times after it count from that moment.
mod padtape;

#[cfg(windows)]
use crate::mousehook::VehicleSeat;

/// Host input, or a fake in tests.
pub(crate) trait Source: Send {
    fn mouse(&mut self) -> Option<MouseState> { None }
    /// The pad in host slot `slot`, `None` when the slot is empty.
    fn pad(&mut self, slot: usize) -> Option<PadState>;
    /// Extra pad overlay (mouse triggers & radial wheel while captured).
    fn pad_overlay(&mut self) -> PadState {
        PadState::default()
    }
    /// Extended overlay carrying radial-wheel trigger overrides and current vehicle seat.
    fn overlay(&mut self, _pads: &[Option<PadState>; PADS], _keys: &[KeyState]) -> PadOverlay {
        PadOverlay {
            pad: self.pad_overlay(),
            ..Default::default()
        }
    }
    /// Keys held down; none while the title's window lacks focus.
    fn keys(&mut self) -> Vec<KeyState>;
    /// Motor speeds, in GameInput order: low, high, left trigger, right trigger.
    fn rumble(&mut self, slot: usize, speeds: [u16; 4]);
    #[cfg(windows)]
    fn has_trigger_motors(&self, _slot: Option<usize>) -> bool { false }
}

impl MouseLook {
}

impl Device {

}

impl Reading {
}

impl Deref for Ref {
    type Target = Reading;
    fn deref(&self) -> &Reading {
        // SAFETY: we hold a reference, so it is alive.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Ref {
    fn drop(&mut self) {
        reading_release(self.0.as_ptr());
    }
}

impl Registration {

}

// SAFETY: the back pointers are set before the hub is shared and never
// change; what changes sits behind the mutex or is atomic.
unsafe impl Send for Hub {}
// SAFETY: as above.
unsafe impl Sync for Hub {}

impl Hub {

}

impl InputRouting {
}

impl State {

}

static HUB: LazyLock<&'static Hub> = LazyLock::new(|| Hub::start(host()));

impl UiState {

}

#[cfg(any(windows, test))]
mod xinput_route;

/// Host input: XInput pads, the keyboard while our process has focus.
#[cfg(windows)]
mod host;

#[cfg(test)]
mod tests;

/// Sizes and offsets as the GDK 2610 headers lay them out (a C++ probe
/// compiled against them).
#[cfg(test)]
mod abi;

#[cfg(test)]
mod raw;
