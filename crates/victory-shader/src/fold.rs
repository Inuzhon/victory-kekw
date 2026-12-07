//! Console wave64 compute programs on hosts of 32-lane waves, exactly: each host
//! lane runs two console lanes (`docs/wave64-folded.md`).
//!
//! [`fold`] rewrites a console wave64 compute program into a wave32 program with
//! the same effects, which the exact wave32 path (structurisation and lowering)
//! then translates as it translates any other:
//!
//! - Host lane t of a host wave runs console lanes t and t + 32 of one console
//!   wave. VGPR v of console lane t + 32 is VGPR v + N of host lane t (N: the
//!   program's VGPR count), its twin.
//! - The console's EXEC lives in a spare SGPR pair, E. Each run of vector
//!   instructions runs twice: under EXEC = E.lo (console lanes 0..31) on the
//!   registers as they are, then under EXEC = E.hi (lanes 32..63) on the twins.
//!   The second copy of an instruction with an implicit VCC (a compare, a
//!   carry, `v_cndmask_b32`) is its VOP3 form naming VCC's upper dword; where
//!   no such form exists (DPP, SDWA) VCC's dwords swap places around it.
//! - A lane mask stays a 64-bit value in its register pair: the low dword holds
//!   lanes 0..31 (the first run's ballot), the high dword lanes 32..63 (the
//!   second run's). Scalar code on masks is the console's, split into dwords
//!   where the IR of a wave32 program would take a 64-bit operation for a
//!   number.
//! - Branches stay the console's scalar ones; a test of a 64-bit mask
//!   (`s_cbranch_execz`, `vccz`) tests both dwords.
//! - Lane reads go to the twin that holds the lane (`v_readlane`,
//!   `v_writelane`, `v_readfirstlane`); `v_mbcnt` counts the low dword's bits
//!   for the upper half. DPP, `ds_swizzle` and `v_permlane(x)16` stay within
//!   32-lane halves on the console too.
//! - Thread ids are relabelled: the host group has half the console's threads
//!   (rounded up to whole host waves) in one dimension; host thread h runs
//!   console threads (h / 32) * 64 + h % 32 and that + 32, whose ids the
//!   program's prologue computes into v0..v2 and their twins.
//!
//! One host wave stands for one console wave, so a group barrier, LDS, and the
//! thread-group information are the console's as they are. A program the
//! rewrite does not cover (an operation listed in [`fold`]'s errors) is left to
//! the other forms.

use std::collections::{HashMap, HashSet};

use crate::gfx10::{self, Encoding, Fields, Instruction, NULL, Operand};
use crate::ir::Reg;
use crate::native::{ComputeIo, HwStage, NativeProgram, StageIo};

type Why = &'static str;

const VCC_LO: u8 = 106;
const VCC_HI: u8 = 107;
const EXEC_LO: u8 = 126;
const EXEC_HI: u8 = 127;
/// SCC among the console register codes of [`Side`] (no SGPR has this code).
const SCC: u8 = 253;
/// VGPRs past the twins the rewrite uses itself.
const TEMP_VGPRS: u16 = 2;
const HOST_MAX_REGS: u16 = 255;

mod asm;
mod spare;
mod ops;
mod rewrite;
mod finish;

pub(crate) use asm::*;
pub(crate) use spare::*;
pub(crate) use ops::*;
pub(crate) use rewrite::*;
pub(crate) use finish::*;
