//! Presented frames written to PNG files, to see what reaches the screen:
//! with `VICTORY_CAPTURE=<folder>`, every frame whose number is a power of
//! two (the frames the log reports) is saved as `frame-<n>.png`, at half
//! size. Only in builds with diagnostics.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

mod request;
mod ops;
mod dump;
mod rgba;

pub(crate) use request::*;
pub(crate) use ops::*;
pub(crate) use dump::*;
pub(crate) use rgba::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

pub(crate) mod dlss;
#[cfg(feature = "diagnostics")]
pub(crate) mod material;

#[cfg(test)]
mod tests;
