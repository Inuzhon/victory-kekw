//! Static LDS alias and hazard analysis for splitting a console `WaveSize(64)` region
//! across two 32-lane host waves when branches keep barriers out of the region.
//!
//! Each `!all` connected region is accepted only when every LDS memory access inside it can
//! be proven hazard-free across lanes and host halves:
//! - read-only regions (zero writes, zero RMW/atomics);
//! - **Refinement A (Disjoint Byte Ranges)**: all accesses resolve to constant byte offsets on a
//!   single group-uniform base with non-wrapping bounds, group-uniform stored data on every write,
//!   zero RMW self-overlap, zero RAW/WAR byte overlap, and zero distinct-write WAW overlap;
//! - **Refinement B (Lane-Private Addresses)**: every writing/RMW cluster resolves to exclusive
//!   per-thread slots across all active group dimensions (`base + linear(tid) + off`) with
//!   proper alignment and non-overlapping footprints across clusters.
//!   Pure write-only regions also require Refinement A or B by default; the legacy write-only
//!   shortcut stays behind the opt-in 32-lane `VICTORY_LDS_WRITE_ONLY_OK=1` switch.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};

mod analyze;
mod addr;
mod regions;
mod symbolic;

pub(crate) use analyze::*;
pub(crate) use regions::*;
pub(crate) use symbolic::*;

use crate::gfx10::{Fields, NULL, Operand};
use crate::io::{Input, Io};
use crate::ir::{Block, EXEC, Inst, PARKED, Program, Reg, Value, idoms, reverse_postorder};
use crate::native::ComputeIo;
use crate::resource::{Address, CODE, MEMORY, Resources, inline};
use crate::structure::{Atom, LaneExit, Structured};

/// Upper bound (1 MiB) on symbolic byte offsets and per-group lane footprints so 32-bit
/// address addition cannot wrap modulo 2^32.
pub(crate) const MAX_OFFSET: u64 = 1 << 20;

/// In [`AddrCtx::counter_bits`]: a bit that is zero.
pub(crate) const ZERO_BIT: u8 = u8::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Read,
    Write,
    Rmw,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum DsClass {
    /// Register-only cross-lane shuffle (`ds_swizzle`, `ds_permute`, `ds_bpermute`), no LDS access.
    Skip,
    /// One LDS access at `(addr + off, width)` in bytes.
    One { kind: Kind, off: u64, width: u64 },
    /// Two LDS accesses from `ds_read2*` / `ds_write2*` / `ds_wrxchg2*`.
    Two {
        kind: Kind,
        off0: u64,
        off1: u64,
        width: u64,
    },
    /// Unhandled or non-addressable DS opcode; forces conservative refusal of the region.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddrExpr {
    offset: u64,
    uniforms: Vec<(Value, u32)>,
    uniform_tz: u32,
    tid: [u64; 3],
    console_lane: u64,
    known_zero: u32,
    max_val: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SymVal {
    Const(u32),
    Linear(AddrExpr),
    /// `v_mbcnt_lo_u32_b32(-1, 0)` holds `min(lane, 32)`; requires pairing with `hi(-1, lo)`.
    MbcntLoZero,
    /// `v_mbcnt_hi_u32_b32(-1, 0)` holds `lane.saturating_sub(32)`; pairs with `lo(-1, hi)`.
    MbcntHiZero,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputKind {
    Tid(usize),
    GroupUniform,
    NonUniform,
}

#[derive(Debug, Clone)]
pub(crate) struct Access {
    kind: Kind,
    width: u64,
    expr: Option<ResolvedAddr>,
    /// For `Kind::Write`, whether every stored data dword is provably group-uniform
    /// so concurrent writes from both host halves to the same uniform address are idempotent.
    uniform_data: bool,
    /// For `Kind::Write`, the stored dword when it is a known constant.
    data_const: Option<u32>,
    /// The address as `counter << shift` (plus the instruction's offset), for a loop
    /// counter of [`AddrCtx::strided_counter`]: `(counter, shift)`.
    strided: Option<(Value, u32)>,
    /// The instruction's own byte offset for this access.
    ds_off: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedAddr {
    uniforms: Vec<(Value, u32)>,
    uniform_tz: u32,
    tid: [u64; 3],
    console_lane: u64,
    off: u64,
}

/// Reason a `!all` LDS region cannot be proven safe for native Wave32 execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Divergent `s_barrier` inside a `!all` region.
    DivergentBarrier,
    /// Unhandled or non-addressable DS opcode inside a `!all` region.
    UnknownDs,
    /// Shared/unproven LDS atomic with no plain `ds_read*` in the `!all` region.
    AtomicWithoutPlainRead,
    /// Mixed plain LDS read (`ds_read*`) and write/atomic in one `!all` region.
    ReadWriteOverlap,
    /// Two plain LDS writes provably overlapping on a shared uniform base in one `!all` region.
    WriteWriteOverlap,
    /// Shared or unproven plain LDS write inside a cyclic `!all` region.
    CyclicSharedWrite,
    /// Write-only `!all` region whose writes are neither provably disjoint with uniform data nor lane-private.
    UnprovenWrite,
}

impl Refusal {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::DivergentBarrier => "a barrier in a lane-branch region",
            Self::UnknownDs => "an unhandled LDS instruction in a lane-branch region",
            Self::AtomicWithoutPlainRead => {
                "an LDS atomic with no plain LDS read in one lane-branch region"
            }
            Self::ReadWriteOverlap => "an LDS read and write in one lane-branch region",
            Self::WriteWriteOverlap => "overlapping LDS writes in one lane-branch region",
            Self::CyclicSharedWrite => "a shared LDS write in a lane-branch loop",
            Self::UnprovenWrite => "unproven LDS writes in one lane-branch region",
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_LDS_WRITE_ONLY_OK: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    static KNOWN_WRITE_ONLY_RETRY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// The write-only shortcut as a last resort ([`with_last_resort`]).
    static LAST_RESORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) struct AddrCtx<'a> {
    p: &'a Program,
    st: &'a Structured,
    all: &'a [bool],
    cs: ComputeIo,
    idom: Vec<usize>,
    uniform_cfg: Vec<bool>,
    def_inst: HashMap<Value, (usize, usize)>,
    def_phi: HashMap<Value, (usize, usize)>,
    waterfall_loads: HashSet<(usize, usize)>,
    scalar: HashMap<(usize, usize), Address>,
    writes_memory: bool,
    reg_inputs: HashMap<Value, InputKind>,
    /// Memoized acyclic `eval_val` results (never populated when a cycle hit occurred).
    eval_memo: RefCell<HashMap<(Value, Option<crate::structure::Bool>), Option<SymVal>>>,
    /// The lanes that run the LDS instruction being looked at (its guard, else its
    /// block's reach): a definition under a guard they all hold is known for them.
    use_lanes: std::cell::Cell<Option<crate::structure::Bool>>,
}

impl<'a> AddrCtx<'a> {

}

#[cfg(test)]
mod tests;
