//! `xg_xs.dll`: the console's texture layout library. Titles ask it which
//! swizzle mode a texture should use, how large it is, where each mip and
//! slice lies, and to copy linear data into tiled memory and back. Served
//! from `victory_formats::texture`.
//!
//! The title imports `XGCreateTextureComputer` and
//! `XGSuggestSwizzleMode` and calls these computer methods: Release (0x08),
//! the layout (0x10), copies into (0x40) and out of (0x48) a subresource,
//! and the 64 KiB tiling (0x50). The other slots log and fail.
//!
//! Also served: the D3D11-style creators and layout functions (1D, 2D, 3D
//! descriptions), the tile shape, the library's initialization, hardware
//! version and exclusive lock, and the deprecated optimal-mode function.
//! Not served (no documented behaviour to follow, or a console format we
//! do not model): descriptor-based computers and validation, buffer
//! layouts, depth-stencil mode validation and choice, DCC, BVH and the
//! DirectStorage shuffle.
#![allow(non_snake_case)]
// Title code passes pointers the real library would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread::ThreadId;

use victory_formats::texture::{
    self, Dimension, Error, Layout, Swizzle, Texture, TextureDesc, layout_swizzle,
};

use super::xasync::{E_INVALIDARG, E_NOTIMPL};
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
const S_FALSE: HRESULT = 1;


#[cfg(test)]
mod tests;mod descs;
mod tiling;
mod exclusive;
mod vtable;

pub(crate) use descs::*;
pub(crate) use tiling::*;
pub(crate) use exclusive::*;
pub(crate) use vtable::*;


