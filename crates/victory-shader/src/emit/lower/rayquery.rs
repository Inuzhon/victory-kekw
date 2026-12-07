//! Hardware DXR 1.1 `RayQuery` lifting for GFX10 BVH traversal loops
//! (`VICTORY_HW_RT=1`).
//!
//! Console ray-tracing compute shaders expand HLSL `RayQuery::TraceRayInline` /
//! `Proceed` into explicit BVH traversal loops built around
//! `image_bvh64_intersect_ray` (Template A: per-lane stack traversal) or
//! `image_bvh_intersect_ray` (Template B: wave-shared TLAS + per-lane BLAS).
//!
//! When `VICTORY_HW_RT=1` is active, this module recognizes those traversal
//! loops before lowering, extracts each query's TLAS table binding, ray
//! parameters (`Origin`, `Direction`, `TMin`, `TMax`), `InstanceMask`,
//! `RAY_FLAG_*`, optional inlined non-opaque candidate callback subgraph, and
//! all candidate/committed attribute loads, and replaces the software traversal
//! loop with native SM 6.6 DXIL `RayQuery` instructions executed on the host
//! GPU's RT cores.
//!
//! Any query whose pattern cannot be verified completely (every live-out value
//! and every post-loop BVH memory load accounted for) is left untouched so it
//! safely falls back to the software `intersect.rs` lowering.
//!
//! Ported from Leslie-d-a/VIctory-NVIDIA-HWRT 570a7f7c (hwrt branch 7fdb87fa);
//! original by dakisback2/VIctory-Nvidia-Linux 85b0b11b (GPL-3.0). Adapted to
//! this tree's lowering; their tests (which read the title's shader cache) are
//! left out, ours are synthetic (`rayquery_tests.rs`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

mod analyze;
mod tlas;
mod hit;
mod liveness;
mod addressing;
mod misc;
mod types;
mod state;
mod lower_impl;

pub(crate) use analyze::*;
pub(crate) use tlas::*;
pub(crate) use hit::*;
pub(crate) use liveness::*;
pub(crate) use addressing::*;
pub(crate) use misc::*;
pub(crate) use types::*;

use super::super::shader::{SLOT_TLAS_BASE, SLOT_TLAS_MAX, rq_op};
use super::{Fields, Inst, Lower, Operand, Parts, Reg, Site};
use crate::ir::{EXEC, Program, Value};
use crate::native::{HwStage, RootType};
use crate::structure::{Atom, Bool, LaneExit};

/// DXR `RAY_FLAG_*` bit definitions (matches HLSL / D3D12).
pub(super) mod ray_flag {
    pub const NONE: u32 = 0x00;
    pub const FORCE_OPAQUE: u32 = 0x01;
    pub const FORCE_NON_OPAQUE: u32 = 0x02;
    pub const ACCEPT_FIRST_HIT_AND_END_SEARCH: u32 = 0x04;
    pub const CULL_BACK_FACING_TRIANGLES: u32 = 0x10;
    pub const CULL_FRONT_FACING_TRIANGLES: u32 = 0x20;
    pub const CULL_OPAQUE: u32 = 0x40;
    pub const CULL_NON_OPAQUE: u32 = 0x80;
}

impl Plan {

}

// ---------------------------------------------------------------------------
// SSA & IR Analysis Helpers
// ---------------------------------------------------------------------------

impl<'a> IrIndex<'a> {

}

// ---------------------------------------------------------------------------
// Main Analysis Entry Point
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Step 4: TLAS Source Tracing
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Step 5: Leaf / Instance Fetch Block
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Step 6: Instance Block (`kind == 6`): Mask & Cull/Opacity Flags
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Step 7: Triangle Hit Block & Optional Non-Opaque Candidate Callback
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Step 8: Live-Out & User Accumulator Classification
// ---------------------------------------------------------------------------

impl ObsState {

}

// ---------------------------------------------------------------------------
// Step 9: Attribute Load Recognition (Candidate & Committed)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Step 10: Dead Pre-Loop Setup Elimination
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// DXIL `RayQuery` Emission inside `Lower`
// ---------------------------------------------------------------------------

impl<'a> Lower<'a> {

}

