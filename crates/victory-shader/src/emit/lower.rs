//! IR to DXIL, one machine instruction at a time (decision 0003).
//!
//! Every register dword is an `i32` (SCC an `i1`); float operations bitcast
//! their operands. Lane masks exist only as the per-lane booleans of
//! structurisation; branches and guards are built from them. A value the
//! emitter cannot express is `Missing` with a reason, and only fails the
//! program when something with an effect (an export, a branch) needs it.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};

use super::UserData;
use super::bitcode::{Attr, Bin, Cast, Rmw, Tag, Term, V, pred};
use super::container::SigElement;
use super::cost::{self, Rewrite};
use super::shader::{Shader, flags};
use crate::ShaderError;
use crate::gfx10::{Dpp, Fields, NULL, Operand};
use crate::io::{Attribute, Barycentric, Export, Input, Interp, Io, Target};
use crate::ir::{EXEC, Exit, Inst, Program, Reg, Value};
use crate::native::{HwStage, NativeProgram, ResourceType, RootType, StageIo, Usage, UsedResource};
use crate::resource::{Address, CODE, MEMORY, Resources, Role, Site, Source};
use crate::structure::{Atom, Bool, LaneExit, Structured};

#[path = "descriptor_data.rs"]
mod descriptor_data;

/// The ray-tracing node test (`image_bvh_intersect_ray`), a child module so
/// it shares the emitter's state.
#[path = "intersect.rs"]
pub(super) mod intersect;
/// Hardware ray tracing (`VICTORY_HW_RT=1`): the console's traversal loops
/// lifted to DXR 1.1 `RayQuery` (ported from Leslie-d-a/VIctory-NVIDIA-HWRT
/// 570a7f7c; original by dakisback2 85b0b11b).
#[path = "rayquery.rs"]
pub(super) mod rayquery;
mod round16;

/// DexNom PR 62's size handle (AMD compiler crash on RDNA 4).
#[path = "lower/amd.rs"]
pub(super) mod amd;
mod memory;
mod geometry;
pub(super) mod pair;

mod minmax;
mod cube_array;
use cube_array::cube_arrays;
mod trips;
mod setup;
mod helpers;
mod types;

pub use helpers::*;
pub(crate) use types::*;
mod io;
mod userdata;
mod descriptors;
mod operands;
mod valu;
mod lds_ops;
mod control;
mod waves;
mod mesh;
mod predicates;

use super::{
    EarlyDepth, RayQueries, bitcode, builder_bounds, builder_fences, container, early_depth, early_depth_of,
    group_sync, helper_own, lds, loop_limit, memory_near, mesh_link, own_bits, rdna, shader,
    shader_opt, wave, particle_knee, clear_glass_reflection_misses, rdna_float, sampler,
};

// Instructions that read a lane mask (not EXEC implicitly, not a lane's
// bit) as a number.
mod analysis;
pub use analysis::with_program;
pub use analysis::{lds_clamped, lds_clamped_mesh};
pub(super) use analysis::last_resort_wanted;
pub(in crate::emit) use analysis::once_per_thread;
use analysis::{CLAMPED, CLAMPED_MESH, lds_mesh_free};
pub(super) use analysis::{
    LdsOrder, all_lane_blocks, branches_around, lds_init_hoists, lds_order, loop_branches,
    masked_halves, needs_every_lane, set_needs, take_needs, wave_count_as_data, wave_local,
    wide_fallback_skipped,
};
#[cfg(test)]
pub(super) use analysis::wave64_why_reasons;
use analysis::{
    UavOrder, all_lane_blocks_of, every_thread_blocks, lane_constant_masks, lane_uniform,
    lds_analyze, lds_bounds, lds_init_hoist_on, log_wave64_why, meeting_mode, need, uav_order,
};

thread_local! {
    /// See [`take_needs`].
    static NEEDS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    /// See [`with_local_waves`].
    static LOCAL_WAVES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FOLDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_local_waves_any`].
    static LOCAL_ANY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_pair_meetings`].
    static PAIR_MEETINGS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_half_meets`].
    static HALF_MEETS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// A test's choice for [`f16_nearest_on`], for its thread only.
    pub(super) static TEST_F16_NEAREST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// A test's choice for [`filter_3d_on`], for its thread only.
    pub(super) static TEST_FILTER_3D: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// A test's choice for [`uav_order_on`], for its thread only (negative control).
    pub(super) static TEST_UAV_ORDER: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    /// Whether pixel programs translate for the console's sample mask ([`with_pixel_mask`]).
    static PIXEL_MASK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// [`sampled_marks_on`] for a test's thread alone.
    pub(crate) static SAMPLED_MARKS_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// A test's choice for [`host_rdna`], for its thread only.
    pub(super) static TEST_RDNA: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    /// Whether first halves of interpolations are evaluated as the pair
    /// they start ([`with_first_half_pairs`]).
    static FIRST_HALF_PAIRS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// A test's host wave size, for its thread only ([`set_host_max_wave`] is the process's).
    pub(super) static TEST_HOST_WAVE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

impl<'a> Lower<'a> {

    // ---- operands ----

    // ---- lane booleans ----

    // ---- results ----

    // ---- instructions ----
    // ---- instructions ----

}

#[cfg(test)]
mod tests;
