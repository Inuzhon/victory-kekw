//! Wave and LDS analysis helpers moved out of `emit/lower.rs` to stay under the file-size limit.

use std::collections::{HashMap, HashSet};

use super::{
    MASK_ELSEWHERE, NEEDS, Why, has_memory_or_export_side_effect,
    reads_mask_as_data,
};
use crate::gfx10::{Fields, NULL, Operand};
use crate::ir::{EXEC, Exit, Inst, Program, Reg, Value};
use crate::structure::{Atom, Bool, LaneExit, Structured};

thread_local! {
    /// The 16 hex digits of the container being translated on this thread ([`with_program`]).
    static PROGRAM: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// LDS accesses of that container held to its header's size ([`lds_clamped`]).
    pub(super) static CLAMPED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Whether those accesses were in a mesh program ([`lds_clamped_mesh`]).
    pub(super) static CLAMPED_MESH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}


mod wave;
mod uniform;
mod env;
mod lds;
mod uav;

pub(crate) use wave::*;
pub(crate) use uniform::*;
pub use env::*;
pub(crate) use lds::*;
pub(crate) use uav::*;

#[cfg(test)]
mod tests;
