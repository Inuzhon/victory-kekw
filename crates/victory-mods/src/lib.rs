//! Palmhook-compatible Lua packages and native companions selected by the player.
mod catalog;
pub use catalog::{Catalog, Kind, Layout, Package};

#[cfg(windows)]
pub mod input;
#[cfg(windows)]
mod mcp;
#[cfg(windows)]
mod runtime;
#[cfg(windows)]
pub use runtime::{PoseObserver, Session, active};
