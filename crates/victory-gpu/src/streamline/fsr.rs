//! AMD FSR 3 frame generation (the FidelityFX API's frame generation and its
//! frame interpolation swap chain), for cards DLSS Frame Generation does not
//! run on. Off by default; loaded at run time from a folder of the user's.
//!
//! - `VICTORY_FSR_FRAMEGEN=1`: our swap chain is FidelityFX's frame
//!   interpolation swap chain, and every present is told the depth and motion
//!   vectors of the last upscaling submitted before it (the same inputs DLSS
//!   Frame Generation is given), so that one frame is generated between each
//!   two the title renders. With `VICTORY_FRAMEGEN=1` as well, DLSS Frame
//!   Generation is used where it runs, this where it does not; never both.
//! - `VICTORY_FIDELITYFX_DIR`: the folder of `amd_fidelityfx_loader_dx12.dll`
//!   and `amd_fidelityfx_framegeneration_dx12.dll` (AMD's signed DLLs of the
//!   FidelityFX SDK's `bin`; default: a `fidelityfx` folder beside our exe).
//!
//! Anything missing (the folder, a signature, the swap chain) leaves our plain
//! present as it was, with a warning in the log. Like DLSS Frame Generation,
//! it needs the line of submissions (`VICTORY_THIN=1` or
//! `VICTORY_ASYNC_SUBMIT=1`), and the title's upscaling has to run (its own
//! FidelityFX at the Series S sizes, or DLSS).

use std::ffi::{CStr, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use super::{Library, plan};

pub(crate) mod camera;

mod ffi;
mod live;
mod swapchain;
mod present;
mod context;

pub(crate) use ffi::*;
pub(crate) use live::*;
pub(crate) use swapchain::*;
pub(crate) use present::*;
pub(crate) use context::*;

#[cfg(test)]
mod tests;
