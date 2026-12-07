//! NVIDIA DLSS Super Resolution and DLSS Frame Generation through NVIDIA
//! Streamline, loaded at run time from a folder of the user's; both off by
//! default.
//!
//! - `VICTORY_DLSS=1`: the title's FidelityFX upscaling (its `ffxDispatch`,
//!   served by `victory_hle::modules::fidelityfx`) is done by DLSS instead,
//!   from the same colour, depth, motion vectors, exposure and reactive mask
//!   into the same output, at the same place of the title's command list.
//!   `VICTORY_DLSS_MODE` (dlaa, quality, balanced, performance,
//!   ultraperformance) is the render scale the app patches the title's
//!   renderer to; the DLSS mode follows the sizes the title then passes.
//!   `VICTORY_DLSS_PRESET` (default, j, k, l, m) picks the model.
//! - `VICTORY_FRAMEGEN=1`: DLSS Frame Generation (2x) on our present. The
//!   device's direct queue and the swap chain are made through Streamline's
//!   proxies; every present tags the depth and motion vectors of the last
//!   upscaling submitted before it, with constants made from it, and sends
//!   the latency markers Frame Generation needs (Reflex on while it is).
//!   Needs the line of submissions (`VICTORY_THIN=1` or
//!   `VICTORY_ASYNC_SUBMIT=1`).
//! - `VICTORY_STREAMLINE_DIR`: the folder of `sl.interposer.dll`, its plugins
//!   and NGX's DLLs (default [`DEFAULT_DIR`]).
//!
//! Anything missing (the folder, a signature, a feature on this GPU, the
//! device hand-over) leaves the title's own upscaling and our plain present
//! as they were, with a warning in the log.
//!
//! Streamline is used with manual hooking: nothing of D3D12 or DXGI is
//! hooked globally; only the objects handed to `slUpgradeInterface` are
//! proxies (the device that makes the direct queue, the factory that makes
//! the swap chain, and what they make).

#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub(crate) mod abi;
pub mod plan;
mod probe;
pub use probe::verified_check;
pub use probe::fg::{framegen_check, combined_check};

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

mod init;
mod library;
mod frames;
mod movie;
mod state;
mod types;

pub use init::*;
pub use frames::*;
pub use movie::*;
pub use movie::{bink_movie_closed, bink_movie_opened, note_bink_movie};
pub use state::*;
pub use types::*;

pub use plan::Mode;

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use crate::object::Object;

impl Asked {

}

// SAFETY: pointers to title objects that live until the list has run (the
// title's part, as on the console); nothing else is shared.
unsafe impl Send for Upscale {}


pub(crate) mod fg_rect;
pub(crate) mod fsr;

// SAFETY: a module handle.
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Proxies {}
// SAFETY: as above.
unsafe impl Sync for Proxies {}

impl NoDlss {
}

impl NoDlssFg {
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for FgSnapshot {}
unsafe impl Sync for FgSnapshot {}

impl Source {
}

impl Source {
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Source {}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Copied {}

// SAFETY: as above.
unsafe impl Send for HudlessTextures {}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod card_tests;

#[cfg(test)]
mod failing_tests;

#[cfg(test)]
mod rearm_tests;

#[cfg(test)]
mod framegen_tests;
