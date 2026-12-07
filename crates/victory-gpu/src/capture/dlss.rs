//! Paired linear RGBA16F colours on the DLSS list, immediately before and
//! after evaluation. Set `VICTORY_DLSS_CAPTURE` to an existing folder and
//! create `dlss.request` there after reaching the scene. The next 48 DLSS
//! evaluations are selected, with at most two bursts per process.
//! `VICTORY_DLSS_CAPTURE_DEPTH=1` adds the DLSS input's D32S8 depth plane
//! to the same colour pair. It does not depend on a title G-buffer pass.
//! `VICTORY_DLSS_CAPTURE_GBUFFER=1` also saves the first two matching skin
//! render targets at the title's intermediate whole-texture copies.
//! `VICTORY_DLSS_CAPTURE_GBUFFER_DEPTH=1` adds their depth plane after the
//! first depth consumer's existing transition to shader read.
//! `VICTORY_DLSS_CAPTURE_GBUFFER_PRE_RESOLVE=1` adds the bound RT1 contents
//! immediately before the first normal-unpacking dispatch.
//! With `VICTORY_DLSS_CAPTURE_GBUFFER_BEFORE_FIXUP=1`, that RT1 snapshot
//! is taken before the earlier stencil-gated G-buffer fixup instead.
//! `VICTORY_DLSS_CAPTURE_GBUFFER_CBV=1` logs the guest table CBVs of the
//! selected mesh/pixel pipeline during these bursts, without a GPU readback.
//! With that trace on, `VICTORY_DLSS_CAPTURE_GBUFFER_EARLY_RT1=1` also
//! captures RT1 at the close of a list with three matching draws.
//! `VICTORY_DLSS_CAPTURE_GBUFFER_THIRD_DRAW=1` brackets the third native
//! mesh ExecuteIndirect with RT0 and RT1 snapshots in the same window.
//! `VICTORY_DLSS_CAPTURE_THIRD_REGION=x0,y0,x1,y1` instead selects just
//! those four RGBA8 slices, with exclusive right and bottom coordinates.
//! The request starts at the next title Present;
//! `VICTORY_DLSS_CAPTURE_THIRD_FRAMES` defaults to 600, within the copy budget.
//! `VICTORY_DLSS_CAPTURE_THIRD_ORDINAL=1|2|3` chooses which native call to
//! bracket in a region. The default is 3.
//! `VICTORY_DLSS_CAPTURE_THIRD_SLOT_HISTORY=1` also saves the bound view
//! heap's ID and a bounded journal of title texture-slot changes.
//! Use `VICTORY_DLSS_CAPTURE_THIRD_SLOT_HISTORY=only` to open a bounded
//! journal at the next title Present without any DLSS or G-buffer readbacks.
//! `VICTORY_DIAG_EARLY_SKIN_DEPTH_ALWAYS=1` uses the depth-ALWAYS PSO for
//! that captured call when it normally uses GREATER_EQUAL.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
    DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
    DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
    DXGI_FORMAT_R16G16B16A16_FLOAT,
};

use crate::host::HostList;
use crate::object::This;
use crate::resource::HostTexture;

pub(crate) mod slots;

mod selection;
mod cbv;
mod samples;
mod output;

pub(crate) use selection::*;
pub(crate) use cbv::*;
pub(crate) use samples::*;
pub(crate) use output::*;

#[cfg(test)]
mod tests;
