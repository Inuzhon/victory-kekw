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
    shader_opt, wave,
};

type Why = &'static str;

/// How an interpolation evaluates an input channel.
#[derive(Debug, Clone, Copy)]
enum Eval {
    /// Loaded with this DXIL interpolation mode (1: constant, P0).
    Mode(u8),
    /// From the vertex values of a constant element: P0 when `p0`, plus
    /// i (P1 - P0), plus j (P2 - P0), weights as floats.
    Weights {
        p0: bool,
        i: Option<V>,
        j: Option<V>,
    },
}

#[derive(Debug, Clone, Copy)]
enum Val {
    I32(V),
    Bit(V),
    Missing(Why),
}

pub(crate) struct Lowered {
    pub dxil: Vec<u8>,
    /// Bit n: immediate sampler n is a comparison sampler.
    pub cmp_samplers: u64,
    pub root_cbvs: Vec<u8>,
    pub root_srvs: Vec<u8>,
    pub root_uavs: Vec<u8>,
    pub user_data: Vec<UserData>,
    pub samplers: Vec<[u32; 4]>,
    /// See [`super::HostShader::tlas_srvs`].
    pub tlas_srvs: Vec<(u8, u8, u32)>,
    /// Ray queries lifted to `RayQuery`, of the traversal loops found
    /// ([`rayquery::Plan::counts`]), and why the first one left was not.
    pub ray_queries: super::RayQueries,
    /// The wave size the shader requires of the host, if any.
    pub wave_size: Option<u32>,
    /// Heap handles made with a non-uniform index.
    #[cfg(test)]
    pub nonuniform_handles: u32,
    /// Whether the program uses wave operations.
    #[cfg(test)]
    pub wave_ops: bool,
    /// Whether the program declares D3D12's early depth-stencil test.
    #[cfg(test)]
    pub early_depth: bool,
    /// Group barriers emitted (a wait for every thread of the group).
    #[cfg(test)]
    pub group_barriers: u32,
    /// Per-wave meets emitted, one wait block each.
    #[cfg(test)]
    pub half_meets: u32,
    /// IR blocks where a group barrier was emitted in place of a meet.
    #[cfg(test)]
    pub group_sync_blocks: Vec<usize>,
    /// Comparisons and selects in the emitted module, for tests of guarded
    /// accesses.
    #[cfg(test)]
    pub cmp_preds: Vec<u8>,
    #[cfg(test)]
    pub selects: usize,
}

pub(crate) struct Parts<'a> {
    pub native: &'a NativeProgram,
    pub p: &'a Program,
    pub st: &'a Structured,
    pub io: &'a Io,
    pub res: &'a Resources,
    pub inputs: Vec<SigElement>,
    pub outputs: Vec<SigElement>,
    pub prims: Vec<SigElement>,
    /// Mesh: what the group id arrives multiplied by.
    pub mesh_stride: u32,
}

enum Stop {
    /// A phi whose incoming value has no DXIL form was read: redo with it missing.
    Retry(Value, Why),
    Fail(ShaderError),
}

pub(crate) fn lower(parts: &Parts) -> Result<Lowered, ShaderError> {
    lower_counted(parts, counted_in_threads(parts))
}

/// `VICTORY_NAN_SCRUB=1` (off by default): see `Lower::scrub_nan`. Ported
/// from rorodev6's victory-nvidia-megafork.
pub(crate) fn nan_scrub() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NAN_SCRUB").is_some_and(|v| v == "1"))
}

/// Whether dword-or-wider `buffer_load_*`/`buffer_store_*` clear the two low
/// bits of their byte address, as the console does in DWORD alignment mode
/// (RDNA2 ISA 8.1.7). `VICTORY_VMEM_ALIGN4=0`: off. A console that runs
/// with UNALIGNED mode (SH_MEM_CONFIG) reads a dword at any byte, so the
/// switch tells the two apart. Part of the translation: the shader cache
/// keys on it.
pub(crate) fn vmem_align4() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VMEM_ALIGN4").is_none_or(|v| v != "0"))
}

/// Whether the title dispatches the program by a count of threads whose last
/// group may be partial: the structure builder's programs of one dimension.
/// Where no group barrier, two-wave exchange, or loop back to the entry
/// block keeps threads together, lanes past the count leave at entry;
/// otherwise they stay (`partial_active`) with memory, LDS, ballot, wave-op,
/// and active-mask effects masked out.
fn counted_in_threads(parts: &Parts) -> bool {
    let crate::native::StageIo::Cs(cs) = &parts.native.io else {
        return false;
    };
    cs.threads[0] > 1
        && cs.threads[1..] == [1, 1]
        && crate::spill::is_spilled(parts.native)
}

/// [`lower`]; `counted`: enforce `shader.rs` `USER_DISPATCH_THREADS_X` for lanes
/// past the thread count (early return when safe, else `partial_active`).
pub(super) fn lower_counted(parts: &Parts, counted: bool) -> Result<Lowered, ShaderError> {
    lower_colour(parts, counted, None, None)
}

pub(super) fn lower_container(parts: &Parts, digest: [u8; 16]) -> Result<Lowered, ShaderError> {
    // The two identically named materials have different output behaviour (#695).
    const DUST: [u8; 16] = [0x5a, 0xff, 0x83, 0x7f, 0x99, 0xef, 0xce, 0x46, 0xe9, 0xb8, 0xbd, 0x74, 0xd1, 0x18, 0x3b, 0xbe];
    if digest == DUST && parts.native.stage == HwStage::Ps && let Some(knee) = super::particle_knee() {
        return lower_colour(parts, counted_in_threads(parts), Some(knee), None);
    }
    // CS_RayMiss_de6b91a6 writes one radiance texel for each unresolved ray.
    const RAY_MISS: [u8; 16] = [0xd9, 0x23, 0xed, 0x25, 0xc5, 0xd8, 0xa3, 0x9b, 0x15, 0xeb, 0xb3, 0x28, 0x1b, 0xed, 0x60, 0x53];
    if digest == RAY_MISS && super::clear_glass_reflection_misses()
        && let Some(surface) = parts.native.layout.iter().position(|p| p.root == RootType::Constants && p.slot == 2)
    {
        return lower_colour(parts, counted_in_threads(parts), None, Some(surface));
    }
    lower(parts)
}

fn lower_colour(parts: &Parts, counted: bool, knee: Option<f32>, glass_miss_surface: Option<usize>) -> Result<Lowered, ShaderError> {
    let plan = rayquery::analyze(parts);
    if !plan.is_active() {
        let mut l = lower_with(parts, counted, knee, glass_miss_surface, rayquery::Plan::default())?;
        l.ray_queries = plan.counts();
        return Ok(l);
    }
    let counts = plan.counts();
    // A program the lifted form does not lower is lowered as it was: the
    // software traversal (`intersect.rs`), every query of it.
    match lower_with(parts, counted, knee, glass_miss_surface, plan) {
        Ok(mut l) => {
            l.ray_queries = counts;
            Ok(l)
        }
        Err(e) => {
            let mut l = lower_with(parts, counted, knee, glass_miss_surface, rayquery::Plan::default())?;
            l.ray_queries = super::RayQueries {
                found: counts.found,
                why: Some(rayquery::lowering_refused(&e)),
                ..Default::default()
            };
            Ok(l)
        }
    }
}

fn lower_with(parts: &Parts, counted: bool, knee: Option<f32>, glass_miss_surface: Option<usize>, plan: rayquery::Plan) -> Result<Lowered, ShaderError> {
    let primitive_masks = (parts.native.stage == HwStage::Gs)
        .then(|| geometry::primitive_masks(parts.p))
        .transpose()
        .map_err(|what| ShaderError::Unsupported { offset: 0, what })?;
    let mut bad = HashMap::new();
    let lift = plan.is_active();
    let mut plan = Some(plan);
    loop {
        let rq = plan.take().unwrap_or_default();
        let mut lower = Lower::new_with(parts, &bad, rq, primitive_masks);
        lower.particle_knee = knee;
        lower.glass_miss_surface = glass_miss_surface;
        match lower.run(counted) {
            Ok(l) => return Ok(l),
            Err(Stop::Retry(v, why)) => {
                if bad.insert(v, why).is_some() {
                    return Err(ShaderError::Unsupported {
                        offset: 0,
                        what: "a phi that does not settle",
                    });
                }
                if lift {
                    plan = Some(rayquery::analyze(parts));
                }
            }
            Err(Stop::Fail(e)) => return Err(e),
        }
    }
}

const TWO_PI: f32 = std::f32::consts::TAU;
/// `s_sendmsg` id of a mesh or NGG stage's output allocation request.
const GS_ALLOC_REQ: u16 = 9;
/// `s_sendmsg` id that ends a pixel wave's ordered section.
const ORDERED_PS_DONE: u16 = 7;
/// Hardware register (of `s_setreg_b32`) a pixel wave names its packer in
/// before it waits for the waves it overlaps.
const POPS_PACKER: u16 = 25;
/// The operand `src_pops_exiting_wave_id`.
const POPS_EXITING: u8 = 239;

/// Whether pixel float colour outputs are held to the console's HDR range
/// `[-65024, 65024]` (`VICTORY_HDR_CLAMP=0`: off). From aki-gta6/aki-runtime
/// 01f6f31 via ProjectLeonida/mandy 1411b6c.
fn hdr_clamp() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HDR_CLAMP").is_none_or(|v| v != "0"))
}

const HDR_MAX: f32 = 65024.0;

/// The instructions inside a pixel program's ordered section
/// (primitive-ordered pixel shading, which the console compiler makes of
/// rasterizer ordered views): from the write of `POPS_PACKER`, along every
/// path, to the message that ends the section or the program's end. The
/// console waits there until the waves holding earlier primitives' samples
/// of the same pixels have left their sections; a host's rasterizer ordered
/// views wait by themselves, at their first access. Empty for a program
/// without such a section.
fn ordered_section(p: &Program) -> HashSet<Site> {
    let starts = |i: &Inst| {
        i.name() == "s_setreg_b32"
            && matches!(i.fields, Fields::Sop { imm: Some(imm), .. } if imm & 0x3F == POPS_PACKER)
    };
    let ends = |i: &Inst| {
        i.name() == "s_sendmsg"
            && matches!(i.fields, Fields::Sopp { imm } if imm & 0xF == ORDERED_PS_DONE)
    };
    let mut section = HashSet::new();
    let mut entered = vec![false; p.blocks.len()];
    let mut work: Vec<Site> = p
        .blocks
        .iter()
        .enumerate()
        .flat_map(|(b, block)| {
            (0..block.insts.len())
                .filter(|&i| starts(&block.insts[i]))
                .map(move |i| (b, i))
        })
        .collect();
    while let Some((b, from)) = work.pop() {
        let block = &p.blocks[b];
        let mut done = false;
        for i in from..block.insts.len() {
            if ends(&block.insts[i]) {
                done = true;
                break;
            }
            section.insert((b, i));
        }
        if done {
            continue;
        }
        for (t, next) in p.blocks.iter().enumerate() {
            if next.preds.contains(&b) && !std::mem::replace(&mut entered[t], true) {
                work.push((t, 0));
            }
        }
    }
    section
}

/// The f16 bits of inline float constant `c` (240..=248: 0.5, -0.5, 1.0,
/// -1.0, 2.0, -2.0, 4.0, -4.0, 1/(2 pi)).
pub(super) fn inline_f16(c: u8) -> u32 {
    [
        0x3800, 0xB800, 0x3C00, 0xBC00, 0x4000, 0xC000, 0x4400, 0xC400, 0x3118,
    ][usize::from(c - 240)]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Numeric {
    Unorm,
    Snorm,
    Uscaled,
    Sscaled,
    Uint,
    Sint,
    Float,
}

/// A GFX10 buffer format (the unified format of typed buffer loads): the
/// channel widths from the lowest bits up, and how the channels convert.
/// Formats are numbered in families (`8`, `16`, `8_8`, ...: AMD names
/// list channels from the highest bits), each with its numeric formats in
/// the order unorm, snorm, uscaled, sscaled, uint, sint, float.
fn buffer_format(format: u8) -> Option<(&'static [u32], Numeric)> {
    use Numeric::*;
    const NORM: &[Numeric] = &[Unorm, Snorm, Uscaled, Sscaled, Uint, Sint];
    const ALL: &[Numeric] = &[Unorm, Snorm, Uscaled, Sscaled, Uint, Sint, Float];
    const WIDE: &[Numeric] = &[Uint, Sint, Float];
    // Numbers and order from LLVM's `UfmtGFX10` (`SIDefines.h`); the GFX10
    // buffer formats have no 5_9_9_9. Channel order from Mesa
    // (`ac_formats.c`): R11G11B10_FLOAT is 10_11_11, and 10_10_10_2 has
    // its 2-bit channel in the lowest bits.
    const FAMILIES: [(&[u32], &[Numeric]); 14] = [
        (&[8], NORM),
        (&[16], ALL),
        (&[8, 8], NORM),
        (&[32], WIDE),
        (&[16, 16], ALL),
        (&[11, 11, 10], ALL),     // 10_11_11
        (&[10, 11, 11], ALL),     // 11_11_10
        (&[2, 10, 10, 10], NORM), // 10_10_10_2
        (&[10, 10, 10, 2], NORM), // 2_10_10_10
        (&[8, 8, 8, 8], NORM),
        (&[32, 32], WIDE),
        (&[16, 16, 16, 16], ALL),
        (&[32, 32, 32], WIDE),
        (&[32, 32, 32, 32], WIDE),
    ];
    let mut n = usize::from(format.checked_sub(1)?);
    for (bits, numerics) in FAMILIES {
        if n < numerics.len() {
            return Some((bits, numerics[n]));
        }
        n -= numerics.len();
    }
    None
}

/// How far a float channel of `width` bits (16, or the unsigned 11- and
/// 10-bit floats of the packed formats) shifts up to be a half:
/// the small floats are a half's exponent (5 bits, biased 15) and the top
/// of its mantissa, without the sign, so `legacyF16ToF32` widens them
/// exactly, denormals, infinities and NaNs included.
fn half_shift(width: u32) -> u32 {
    debug_assert!(matches!(width, 10 | 11 | 16), "{width}-bit float");
    if width == 16 { 0 } else { 15 - width }
}

/// Stable identity of a texture heap-index expression, used to avoid emitting
/// duplicate [`Lower::mark_sampled`] blocks along dominated IR paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum MarkKey {
    /// Scalar descriptor load with SSA base, folded constant byte offset, and
    /// optional SSA scalar offset.
    LoadedExpr {
        base: Value,
        byte_off: u32,
        soff: Option<Value>,
    },
    /// Fallback for a scalar descriptor load with a non-trivial offset operand.
    LoadedSite(Site, u8),
    /// Per-lane descriptor load (`global_load_*`).
    FetchedSite(Site, u8),
    /// Uniform SCC select between two scalar descriptor loads.
    Select(Value, Site, u8, Site, u8),
}

fn ir_dominates(idom: &[usize], a: usize, mut b: usize) -> bool {
    loop {
        if b == a {
            return true;
        }
        if idom[b] == b || idom[b] == usize::MAX {
            return false;
        }
        b = idom[b];
    }
}

struct Lower<'a> {
    s: Shader,
    geometry: Option<geometry::Stream>,
    x: &'a Parts<'a>,
    bad: &'a HashMap<Value, Why>,
    lane_fail: HashMap<Value, Why>,
    vals: HashMap<Value, Val>,
    floats: HashMap<Value, V>,
    /// DXIL block per IR block (unreachable: none).
    block: Vec<Option<usize>>,
    cur: usize,
    bools: HashMap<(usize, Bool), V>,
    lane_bits: HashMap<Value, V>,
    /// IR phi location by value.
    phi_at: HashMap<Value, (usize, usize)>,
    /// Descriptor dwords with no host value (addresses, formats, all of a constant
    /// buffer's): no program reads them as numbers ([`Self::dead`]).
    stale: HashSet<Value>,
    /// See [`ordered_section`] (pixel programs).
    ordered: HashSet<Site>,
    /// Raw UAV buffers (see [`Lower::entry`]) the program loads from past its
    /// wave's cache (GLC): other groups write what it waits for. On the host
    /// they are globally coherent; a load in a loop that only waits would
    /// be made once otherwise.
    coherent: HashSet<(usize, u32)>,
    /// In the instruction being lowered: the host copy its root view's bytes
    /// are in ([`Lower::root_memory`]).
    root_copy: Option<V>,
    /// Whether the page [`Lower::memory`] last looked for has a copy.
    page_there: Option<V>,
    /// The looks in the directory of title memory that loads of a program
    /// that walks have made so far ([`Lower::memory_near`]), in the order
    /// they were lowered.
    looks: Vec<Look>,
    /// The IR blocks' immediate dominators, once a load asked for them.
    idom: Option<Vec<usize>>,
    mask_phis: HashMap<Value, V>,
    pending_masks: Vec<(V, usize, usize)>,
    data_phis: Vec<(V, usize, usize)>,
    read_phis: HashSet<Value>,
    params: HashMap<Value, (usize, u32)>,
    user_data: Option<V>,
    user_reads: BTreeMap<u32, UserData>,
    samplers: Vec<[u32; 4]>,
    descriptors: HashMap<(Site, bool), &'a Source>,
    scalar: HashMap<Site, Address>,
    /// Values a scalar or vector instruction or a phi reads, made on first use
    /// ([`Self::read_as_number`]).
    numbers: OnceCell<HashSet<Value>>,
    /// The instructions reading each value, made on first use ([`Self::computed_with`]).
    readers: OnceCell<HashMap<Value, Vec<&'a Inst>>>,
    exports: HashMap<Site, &'a Export>,
    interps: HashMap<Site, &'a Interp>,
    /// Inputs declared at center that are also evaluated at centroid.
    centroid_inputs: HashSet<usize>,
    handles: HashMap<(usize, Site, u8, bool, (u32, u32)), V>,
    /// The title's heap index and dedup key of each texture handle made from
    /// the heap, for [`Lower::mark_sampled`].
    heap_indices: HashMap<V, (V, bool, Option<MarkKey>)>,
    /// IR blocks in which [`Lower::mark_sampled`] already emitted a mark for
    /// `(key, per_lane)`.
    marked_slots: HashMap<(MarkKey, bool), Vec<usize>>,
    /// Texture handles the image instruction being lowered read, marked
    /// after it.
    pending_marks: Vec<V>,
    /// Element strides read from the host's table by heap slot
    /// ([`super::shader::SLOT_STRIDES`]), by block and descriptor load.
    strides: HashMap<(usize, Site, u8), V>,
    /// Blocks splitting the edge from one IR block to another.
    edges: HashMap<(usize, usize), usize>,
    /// Per IR block: a `done` export is behind every lane entering it.
    exported: Vec<bool>,
    /// Reverse-postorder index per IR block.
    rpo: Vec<usize>,
    /// DXIL block each IR block ends in (guarded stores split blocks).
    tail: Vec<Option<usize>>,
    /// The program writes UAVs: barriers fence them too.
    writes_uavs: bool,
    /// src0 of the current instruction as DPP fetched it.
    src0: Option<V>,
    /// Compute code that reads other lanes: thread ids follow the host
    /// lanes, so lane n is console lane n.
    console_lanes: bool,
    /// Mesh: the thread index in the group (made in the entry block).
    flat: Option<V>,
    /// Mesh: IR blocks whose `s_barrier` is left out.
    no_barrier: HashSet<usize>,
    /// IR blocks whose `s_barrier` not every lane is sure to reach (a lane
    /// branch lies between the entry and the block, or the program has a
    /// loop a lane can be cut out of): the barrier there keeps its fences
    /// and does not wait for the group ([`super::group_sync`]).
    fence_only: HashSet<usize>,
    /// A group barrier before every LDS access (a console wave run as two host waves).
    split_lds: bool,
    /// With `split_lds`, LDS accesses in lane branches: per IR block whether every lane runs
    /// it, and whether the host waves meet at its start and before its exit ([`super::lds::analyze`]).
    lds_meet: Option<(Vec<bool>, Vec<(bool, bool)>)>,
    /// Cross-half UAV write-then-read ordering on 32-lane hosts: convergent `(block, inst)` sites
    /// that need a group+UAV barrier (`dx.op.barrier` mode `1 | 2`) before the instruction.
    uav_before_inst: HashSet<(usize, usize)>,
    /// Cross-half UAV write-then-read ordering on 32-lane hosts: convergent IR blocks that need a
    /// group+UAV barrier (`dx.op.barrier` mode `1 | 2`) before exiting into a divergent load.
    uav_before_exit: Vec<bool>,
    /// Cross-half UAV write-then-read ordering on 32-lane hosts: non-convergent `(block, inst)`
    /// sites that emit a fence-only `dx.op.barrier(2)` (never a group sync, avoiding deadlock).
    uav_fence_before_inst: HashSet<(usize, usize)>,
    /// A console wave64 program run as two host waves of 32 that exchange through LDS: the first
    /// of two exchange dwords, whether the group has no upper half (32 threads or fewer), and per
    /// IR block whether every lane runs it (exchanges need both halves there).
    exchange: Option<(u32, bool, Vec<bool>)>,
    /// Extra group-shared dwords used by static half-wave exchange sites.
    private_exchange_dwords: u32,
    /// With `exchange`: nothing is exchanged, each host wave acts as a wave
    /// of its own ([`with_local_waves`]).
    local: bool,
    /// The instruction being lowered may read a lane mask as a number under
    /// `local` (a bit count, a first set bit, `v_mbcnt`).
    local_ok: bool,
    /// With `local`: every mask read and lane read is taken per host wave
    /// ([`with_local_waves_any`]).
    local_any: bool,
    /// With `exchange`: VGPR values every lane holds alike ([`lane_uniform`]); a first-lane
    /// read of one needs nothing from the other host wave.
    uniform: HashSet<Value>,
    /// With `exchange`: the wave ORs that only steer a loop over each lane's own bits, which
    /// a host wave takes over its own lanes wherever they stand ([`super::own_bits`]).
    own_bits: super::own_bits::OwnBits,
    /// A folded program ([`with_folded`]): per IR block whether every lane runs it.
    every_lane: Option<Vec<bool>>,
    /// The console lane (0..63) of this thread, made in the entry block.
    clane: Option<V>,
    /// The first exchange dword of this thread's console wave ([`Self::exchange_pair`]).
    pair: Option<V>,
    /// A console wave64 program in host waves of 32: the LDS dword counting the console threads
    /// handed to host waves (`wave_base`), and the base made in the entry block.
    halves: Option<u32>,
    /// A program with console lanes in a group of several host waves (not `halves`): the LDS
    /// dword of `wave_base`'s counter. A host need not give a host wave a wave-aligned run of
    /// flat thread ids (NVIDIA fills 2-D groups from 16 x 2 tiles), so the waves take their
    /// console threads from a counter as with `halves` (fxceless issue #1243, Vice-Tay c125c0c).
    ticket: Option<u32>,
    wave_base: Option<V>,
    /// With `wave_base`: this thread's place among the active lanes of its host wave.
    wave_rank: Option<V>,
    /// The host waves of a console wave meet on their own ([`with_pair_meetings`]): the first
    /// of the LDS dwords that count each console wave's arrivals, and the dword of this
    /// thread's console wave (made in the entry block).
    pairs: Option<u32>,
    meeting: Option<V>,
    /// With `pairs`: the LDS accesses that need no meeting ([`LdsOrder`]).
    lds_unordered: HashSet<(usize, usize)>,
    /// LDS atomics in loops that get no meeting ([`LdsOrder::looped`]).
    lds_looped: HashSet<(usize, usize)>,
    /// With `pairs`: the console waves of the group, and the first of this console wave's
    /// exchange dwords ([`Self::exchange_dword`], made in the entry block).
    pair_waves: u32,
    pair_base: Option<V>,
    /// With `pairs`: per IR block whether every thread of the group runs it, once (no lane
    /// branch, wave-wide branch or loop between it and the entry; no loop a lane can be cut out
    /// of). None without `pairs`, or when not known.
    group_blocks: Option<Vec<bool>>,
    /// With `pairs`: a half that ran out stops writing, and a half that left is not waited
    /// for ([`pair`]); not in a dispatch counted in threads, whose lanes past the count leave
    /// before the counts of lanes that left are made.
    pair_safe: bool,
    /// Vertex and mesh outputs holding 16-bit values: row, whether two per
    /// dword, and the row packed after it.
    half_outputs: HashMap<u8, (bool, Option<u8>)>,
    /// How lane masks become data.
    mask_data: MaskData,
    /// The instruction being lowered may read lane masks as data.
    mask_ok: bool,
    /// The scalar operation being lowered computes the number of a mask it writes, asked for
    /// by [`Self::mask_number`]; it is not lowered as one otherwise.
    number_of_mask: bool,
    /// Ballots of masks read as data, by low dword: (low, high).
    ballots: HashMap<Value, (V, V)>,
    /// Masks whose ballot is being built: a mask whose lane bit needs its
    /// own value as a number (an opaque mask keyed by a dword it shares
    /// with another) would otherwise recurse until the stack overflows.
    balloting: HashSet<Value>,
    /// Block writing each value.
    def_block: HashMap<Value, usize>,
    /// IR block being lowered.
    cur_ir: usize,
    /// Whole-wave sections by block and start index.
    sections: HashMap<usize, HashMap<usize, super::wave::Section>>,
    /// Values written in a section that code outside it reads.
    section_out: HashSet<Value>,
    mode16: round16::Mode,
    /// The program's constant table, its first byte from
    /// [`code_table_start`]: global, first byte, dwords.
    code_table: Option<(V, u32, u32)>,
    /// Loop headers' iteration counters (see [`LOOP_LIMIT`]): the phi by
    /// IR block, and its incoming (value, DXIL block) pairs.
    counters: HashMap<usize, (V, Vec<(V, usize)>)>,
    particle_knee: Option<f32>,
    glass_miss_surface: Option<usize>,
    small_particle_weight: Option<V>,
    /// The source-light export and its scale, for the paired transmission export in the same block.
    particle_source_scale: Option<(usize, V)>,
    /// Loop headers whose trip count the program fixes, with that count
    /// ([`trips::constant_trip`]): above the stage's cap, it is theirs.
    trips: HashMap<usize, u32>,
    /// The block a loop stopped by [`LOOP_LIMIT`] leaves the program from.
    abort: Option<usize>,
    /// Mesh loops whose latches jump back unconditionally and stop at the
    /// limit through an exit of their own instead of [`Self::abort`]: by
    /// exiting block, the header and the target outside the loop.
    exit_caps: HashMap<usize, (usize, usize)>,
    /// This shader meets the two halves of each console wave on their own.
    half_meet: bool,
    /// First LDS dword of the per-wave meet table, and how many sites fit.
    meet_base: u32,
    meet_cap: u32,
    meet_waves: u32,
    /// First of three LDS dwords: meetings, wait polls, wait atomics.
    meet_tally: u32,
    meets: u32,
    /// Half-meet sites that order a shader LDS read, and those that order a write.
    lds_reads: u32,
    lds_writes: u32,
    /// The counter UAV, made once in the entry.
    meet_uav: Option<V>,
    /// The last LDS access in this block since a meet: `false` a read, `true` a write.
    lds_run: Option<bool>,
    /// Set when a meet cannot be placed; [`Lower::run`] then refuses the shader.
    meet_refuse: Option<&'static str>,
    /// IR blocks both halves of a console wave run ([`all_lane_blocks`]).
    wave_all: Vec<bool>,
    /// IR blocks every thread of the group runs ([`every_thread_blocks`]).
    group_all: Vec<bool>,
    /// The open block after the last half meet, when one split the current block.
    sync_block: usize,
    /// Whether this lane is within the `USER_DISPATCH_THREADS_X` count when
    /// threads past the count stay for barriers or two-wave exchanges instead
    /// of returning at entry.
    partial_active: Option<V>,
    /// Cube image sites (`dim` 3) whose descriptor is a `TextureCubeArray`.
    cube_arrays: HashSet<Site>,
    #[cfg(test)]
    group_barriers: u32,
    #[cfg(test)]
    half_meet_count: u32,
    #[cfg(test)]
    group_sync_blocks: Vec<usize>,
    /// The lifted ray queries (`VICTORY_HW_RT=1`, [`rayquery`]); empty otherwise.
    rq: rayquery::Plan,
    /// `RayQuery` handle per lifted query.
    rq_handles: HashMap<usize, V>,
    /// Selector join per merged query ([`rayquery::MergedQuery`]).
    rq_merge_phis: HashMap<usize, V>,
    /// `(tlas_root_slot, table_root_slot, table_dword)` of the lifted queries.
    tlas_srvs: Vec<(u8, u8, u32)>,
}

/// One look in the directory of title memory ([`Lower::memory_near`]): what
/// a later load of the same 64 KiB page needs in place of a look of its own.
#[derive(Clone, Copy)]
struct Look {
    /// The IR block whose code made it. (Its values are made at the top of
    /// that block's code, in no branch of an instruction's own: they hold in
    /// every block that one dominates.)
    ir: usize,
    /// The address registers' values the load named, before its offset.
    base: (V, V),
    /// The page's number (clamped: its entry in the directory).
    page: V,
    /// The heap slot of the copy's view and the page's first byte in it.
    slot: V,
    start: V,
    /// Whether the page has a copy.
    there: V,
    /// The host block `slot` and `start` are made in (not in a branch of an
    /// instruction's own), and the handle of the view at `slot` if that
    /// block has one.
    home: usize,
    view: Option<V>,
}

/// Iterations after which a loop is left (per entry into it), unless
/// [`super::loop_limit`] says otherwise. The console runs a loop as long as
/// its data says; data the host has not mirrored yet (a null view reads
/// zeros) can make that four billion iterations, which hangs the host GPU
/// until the driver resets it. A lane that reaches the limit leaves the
/// program as killed (a pixel discards).
// shortcut: a genuine loop of more iterations than this is cut short too.
pub(super) const LOOP_LIMIT: u32 = 1 << 20;

/// Lane masks read as numbers (`s_bcnt1`, `s_ff1`, `v_mbcnt`, scalar
/// compares, bit tests) are ballots of the lanes' booleans, taken where the
/// mask is written: structurisation's `active` masks hold only lanes that
/// reach that block, so the ballot misses none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaskData {
    /// Compute: host lane n is console lane n (the program declares the
    /// console's wave size), so ballots are the console's masks bit for bit
    /// and any use is exact.
    Console,
    /// Pixel and vertex programs: ballots over the host's wave, whatever its
    /// size. Only uses that mean the same on any wave are allowed: counts,
    /// the first lane, the count below a lane, equality (the HLSL wave
    /// operations the console compiler expands). Lane numbers stay host
    /// lanes throughout (`v_mbcnt`, `v_readlane` at a computed lane).
    Host,
    /// Mesh programs: their lanes and waves (LDS per console wave) are the
    /// console's but no host wave size can be declared.
    None,
}

/// What a value holding a lane mask read as a number stops with.
pub(super) const LANE_MASK: Why = "a lane mask read as data";
pub(super) const DIVERGENT_MASK_EXCHANGE: Why = "a lane mask exchanged where not every lane runs";
/// A mask with lanes outside EXEC where it is written, read as a number where the lanes that
/// run that block are not all of the wave.
pub(super) const MASK_ELSEWHERE: Why = "a lane mask holding lanes elsewhere read as data";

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

/// The widest wave the host GPU runs (0: not known – no host-specific forms); see
/// [`set_host_max_wave`].
static HOST_MAX_WAVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The host GPU's `WaveLaneCountMax`: 32 lets console wave64 compute programs whose cross-lane
/// code stays inside 32-lane halves run in waves of 32 instead of being refused.
pub fn set_host_max_wave(lanes: u32) {
    HOST_MAX_WAVE.store(lanes, std::sync::atomic::Ordering::Relaxed);
}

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

/// Runs `f` while a group of two console waves orders its halves with a per-wave meet
/// instead of a group barrier, where not every thread of the group arrives.
pub(super) fn with_half_meets<R>(f: impl FnOnce() -> R) -> R {
    let was = HALF_MEETS.replace(true);
    let r = f();
    HALF_MEETS.set(was);
    r
}

pub(super) fn half_meets() -> bool {
    HALF_MEETS.get()
}

/// LDS dwords a host thread group has (D3D12: 32 KiB).
const HOST_LDS_DWORDS: u32 = 8192;

/// 人脸重定位计算产生的会合点数量，整个进程共用一个计数器。
static MEET_SITES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Of those sites, the ones that order a shader LDS read, and a shader LDS write.
static MEET_LDS_READS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static MEET_LDS_WRITES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(super) fn meet_sites() -> u32 {
    MEET_SITES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Shader LDS reads and writes that got their own half-meet, or `(0, 0)` before translation.
pub(super) fn meet_lds_sites() -> (u32, u32) {
    (
        MEET_LDS_READS.load(std::sync::atomic::Ordering::Relaxed),
        MEET_LDS_WRITES.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Runs `f` with the two host waves of each console wave meeting on their own
/// ([`Lower::meet`]) in console wave64 programs on 32-lane hosts whose thread group holds
/// several console waves, instead of with the whole group. Every console wave of such a group
/// takes its wave-wide branches ([`crate::structure::structure_wide`]) its own way, as the
/// console does: a group barrier inside one would wait for threads that took the other way.
/// The meeting is an LDS counter per console wave that its 64 lanes count up and wait on
/// (spinning, bounded): the host has no barrier for part of a group. Groups of whole console
/// waves only.
pub(super) fn with_pair_meetings<R>(f: impl FnOnce() -> R) -> R {
    let was = PAIR_MEETINGS.replace(true);
    let r = f();
    PAIR_MEETINGS.set(was);
    r
}

/// Polls of a meeting's counter before a host wave goes on without its partner
/// ([`Lower::meet`]): a partner that never comes (lanes cut out of a loop at
/// [`LOOP_LIMIT`]) costs wrong values, not a hung card. A poll is a few hundred
/// nanoseconds; the partner, in the same group on the same unit, is at most a memory
/// fetch behind.
const MEETING_POLLS: u32 = 1 << 12;

/// As [`with_local_waves`], with every other use of a lane mask as a number
/// and every lane read and write taken per host wave too: the program runs
/// as it would on a console of 32-lane waves, lanes numbered 0..31 or
/// 32..63 by half. Right for code that only relies on what HLSL's wave
/// operations promise; a program that takes one wave to be its whole
/// thread group gets per-half results. The last resort for programs that
/// do not translate otherwise.
pub(super) fn with_local_waves_any<R>(f: impl FnOnce() -> R) -> R {
    let was = LOCAL_ANY.replace(true);
    let r = with_local_waves(f);
    LOCAL_ANY.set(was);
    r
}

/// Runs `f` with console wave64 programs on 32-lane hosts lowered with each
/// host wave as a wave of its own ("local"): no exchange between the two
/// halves of a console wave, so no barriers and no need for every lane to
/// reach the code. What HLSL's wave operations promise holds for any
/// division of the threads into waves, and the idiom the title's compute
/// programs use them for does not care which wave a thread is in: count or
/// sum over the wave, the first lane reserves that many slots with an atomic
/// add, every lane takes the base (`WaveReadLaneFirst`) plus its prefix.
/// Each lane still gets a slot of its own; only the order differs.
/// Only that idiom's operations are lowered this way: a lane mask read as
/// a number by anything but a bit count, a first-set-bit or `v_mbcnt`, and
/// lane reads and writes outside whole-wave sections, stop the translation.
/// shortcut: where a count or sum goes is not checked. A program that uses
/// a wave-wide result as data for the whole console wave (a tile's maximum,
/// say, with one wave per thread group) gets its half's result. It is used
/// only for programs that do not translate otherwise.
/// Lowers a folded program (`crate::fold`): one host wave is one console wave, so a mask
/// written in a block every lane runs is a ballot of every console lane's bit, whatever
/// lanes it holds outside EXEC ([`Lower::mask_dword`]).
pub(super) fn with_folded<R>(f: impl FnOnce() -> R) -> R {
    let was = FOLDED.replace(true);
    let r = f();
    FOLDED.set(was);
    r
}

pub(super) fn with_local_waves<R>(f: impl FnOnce() -> R) -> R {
    let was = LOCAL_WAVES.replace(true);
    let r = f();
    LOCAL_WAVES.set(was);
    r
}

/// `VICTORY_F16_NEAREST=1`: the results of 16-bit float operations (`v_add_f16`,
/// `v_mul_f16`, `v_cvt_f16_f32` ...) are rounded to nearest as the console rounds them
/// ([`Lower::f16_nearest`]) instead of as the host's `f32tof16` does (toward zero on NVIDIA:
/// the last place of a result that is not exact is then one lower than the console's).
/// Off by default: it is exact but untried in a game run, and adds instructions to every
/// such operation. The wave sum of 16-bit floats ([`Lower::half_sum`]) is always exact.
fn f16_nearest_on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_F16_NEAREST.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_F16_NEAREST").is_some_and(|v| v == "1"))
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

fn uav_order_on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_UAV_ORDER.get() {
        return on;
    }
    true
}

/// `VICTORY_FILTER_3D=1`: a level-0 sample of a 3D texture with an immediate
/// sampler that filters linearly and clamps (`image_sample_lz`: the colour
/// grading's 33^3 and 64^3 tables in PS_CompositeNMB) is done in the shader:
/// the eight texels around the point are read as they are (`textureLoad`)
/// and weighted by distance, instead of the card's filtered sample.
/// Off by default: an experiment. In some runs the composite's first table
/// came out unfiltered (each pixel exactly one table entry: posterized light
/// in steps of 0.44 stops, green and magenta fringes where the channels step
/// apart), with every static part right: the root signature's sampler
/// linear, the view a Texture3D of the 33^3 RGBA16F texture, its contents
/// smooth, and the card filtering such a texture in a test program. Reads
/// that bypass the sampler say whether the sampling is what fails.
fn filter_3d_on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_FILTER_3D.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FILTER_3D").is_some_and(|v| v == "1"))
}

/// Whether immediate sampler words filter linearly in both directions
/// (any mip filter) without anisotropy, comparison or min/max reduction,
/// and clamp on all three axes: what [`filter_3d_on`] does by hand.
fn linear_clamp_sampler(words: &[u32]) -> bool {
    let Some(&[w0, w1, w2, w3]) = words.get(..4) else {
        return false;
    };
    let s = super::sampler::StaticSampler::from_words([w0, w1, w2, w3]);
    s.filter & !1 == 0x14 && s.address == [3, 3, 3]
}

/// Whether LDS atomics in loops go without a meeting of the host waves ([`LdsOrder::looped`];
/// `VICTORY_LDS_LOOP_ATOMICS=0`: they meet, as before 2026-11-27).
fn loop_atomics_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LDS_LOOP_ATOMICS").is_none_or(|v| v != "0"))
}

/// `VICTORY_WAVE_OWN_BITS=0`: a wave OR where not every lane runs is refused as before
/// ([`super::own_bits`]).
fn own_bits_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WAVE_OWN_BITS").is_none_or(|v| v != "0"))
}

/// `VICTORY_QUAD_DIVERGENT=0`: a pixel quad read inside divergent control flow is refused as
/// before, and the whole program with it. On (the default), it is read with the host's quad
/// operations where it stands. Where its whole quad takes the branch (what the title's
/// programs do: they branch on what a quad shares, a material or a sample) the read is the
/// console's. A lane of the quad that took the other way gives what the host has for it, where
/// the console gives its register or 0. Refusing dropped every draw with one of these programs:
/// about a quarter of the title's shaders.
pub(super) fn quad_divergent_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUAD_DIVERGENT").is_none_or(|v| v != "0"))
}

thread_local! {
    /// Whether pixel programs translate for the console's sample mask ([`with_pixel_mask`]).
    static PIXEL_MASK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` (a translation) with pixel programs made for draws under the
/// console's sample mask (`OMSetSampleMaskX`): each pixel whose position in
/// its 2x2 quad has its bit clear in the dword the host sets
/// ([`super::USER_PIXEL_MASK`]) is discarded at entry, and the program loses
/// the console's early depth test (a discarded pixel must not write depth).
/// The title fades between the levels of detail of an object this way: the
/// old and the new one drawn with complementary masks, a quarter of each
/// quad more every few frames. Host pipelines have no such per-draw mask,
/// so the host draws these draws with this second translation, and every
/// other draw with the first.
pub fn with_pixel_mask<T>(f: impl FnOnce() -> T) -> T {
    let before = PIXEL_MASK.replace(true);
    let out = f();
    PIXEL_MASK.set(before);
    out
}

#[cfg(test)]
thread_local! {
    /// [`sampled_marks_on`] for a test's thread alone.
    pub(crate) static SAMPLED_MARKS_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `VICTORY_SAMPLED_MARKS=1` (off by default): texture reads and samples
/// through a slot picked from the heap set that slot's bit in
/// [`super::shader::SLOT_SAMPLED`].
pub fn sampled_marks_on() -> bool {
    #[cfg(test)]
    if let Some(on) = SAMPLED_MARKS_HERE.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SAMPLED_MARKS").is_some_and(|v| v == "1"))
}

/// What the translator was told of the host, for a cache's key: the widest
/// wave, the view heap's limit (bit 31: view indices are placed through the
/// host's table, `set_view_remap`), where the raw twins of its views start,
/// and what it writes for the console's own hardware.
pub fn host_settings() -> [u32; 4] {
    let limit = super::shader::view_heap_limit() | u32::from(super::shader::view_remap()) << 31;
    [host_max_wave(), limit, super::shader::raw_views(), host_rdna()]
}

static HOST_RDNA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tells the translator that the host's shaders run on AMD RDNA hardware
/// ([`super::rdna_float`]).
pub fn set_host_rdna(on: bool) {
    HOST_RDNA.store(on, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
thread_local! {
    /// A test's choice for [`host_rdna`], for its thread only.
    pub(super) static TEST_RDNA: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// The bits of [`super::rdna`] that count on this host.
pub(super) fn host_rdna() -> u32 {
    #[cfg(test)]
    if let Some(bits) = TEST_RDNA.get() {
        return bits;
    }
    if HOST_RDNA.load(std::sync::atomic::Ordering::Relaxed) { super::rdna_float() } else { 0 }
}

/// The refusal of a first half of an interpolation whose result is read
/// as data ([`Lower::interp`]).
pub(super) const FIRST_HALF: &str = "the first half of an interpolation";

thread_local! {
    /// Whether first halves of interpolations are evaluated as the pair
    /// they start ([`with_first_half_pairs`]).
    static FIRST_HALF_PAIRS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `translate` with first halves of interpolations evaluated as the
/// pair they start: the translation of a program refused with
/// [`FIRST_HALF`] (`VICTORY_FIRST_HALF=0`: refused again, as before).
pub(super) fn with_first_half_pairs<R>(translate: impl FnOnce() -> R) -> R {
    let before = FIRST_HALF_PAIRS.replace(true);
    let result = translate();
    FIRST_HALF_PAIRS.set(before);
    result
}

/// Whether programs with console lanes in groups of several host waves take their console
/// threads from a group counter (`ticket`). `VICTORY_THREAD_TICKET=0`: as before.
fn ticket_on() -> bool {
    std::env::var_os("VICTORY_THREAD_TICKET").is_none_or(|v| v != "0")
}

pub(super) fn host_max_wave() -> u32 {
    #[cfg(test)]
    if let Some(lanes) = TEST_HOST_WAVE.get() {
        return lanes;
    }
    HOST_MAX_WAVE.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
thread_local! {
    /// A test's host wave size, for its thread only ([`set_host_max_wave`] is the process's).
    pub(super) static TEST_HOST_WAVE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

pub(super) fn reads_mask_as_data(st: &Structured, i: &Inst) -> bool {
    // A scalar select uses the condition of the whole guest wave, even
    // when the preceding mask operation has no scalar-dword consumers.
    if matches!(i.fields, Fields::Sop { .. } | Fields::Valu(_))
        && i.read(Reg::Scc).is_some_and(|s| st.scc_some.contains_key(&s))
    {
        return true;
    }
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let ops: Vec<&Operand> = match &i.fields {
        // A mask operation (its result a mask) is no data use.
        Fields::Sop { .. }
            if i.writes
                .iter()
                .any(|&(r, w)| matches!(r, Reg::S(_)) && is_mask(w)) =>
        {
            return false;
        }
        Fields::Sop { src, .. } => src.iter().collect(),
        Fields::Valu(v)
            if !matches!(i.name(), "v_cndmask_b32") && !i.name().contains("_co_ci_") =>
        {
            v.src.iter().collect()
        }
        _ => return false,
    };
    ops.into_iter().any(|op| match *op {
        Operand::Scalar { code, .. } if code != NULL => i.read(Reg::S(code)).is_some_and(is_mask),
        _ => false,
    })
}

/// A select (`v_cndmask_b32`) on a mask the code holds as a number, not one it
/// tracks as lanes (a constant bit pattern, one loaded from memory): the
/// lowering takes this lane's bit of it, which is the console's bit only where
/// host lanes are the console's.
pub(super) fn selects_on_mask_data(st: &Structured, i: &Inst) -> bool {
    let Fields::Valu(v) = &i.fields else {
        return false;
    };
    i.name() == "v_cndmask_b32"
        && matches!(v.src.get(2), Some(&Operand::Scalar { code, .. })
            if i.read(Reg::S(code)).is_some_and(|m| !st.masks.contains_key(&m)))
}

/// The parameters packing 16-bit rows two per dword and where each lays
/// its elements out: (first row, [(dword, register, column, columns)]).
///
/// The console gives every 16-bit element whole dwords. A parameter leads
/// with the first element of its first row, then the first element of its
/// second row. An element that shares a register behind another one (the
/// signature packs a short element into the free columns of an earlier
/// register) is NOT in that row's halves: it follows in the first
/// parameter, in row order, that has whole dwords left.
/// The title's packed pedestrian shaders show both cases: TEXCOORD7 (register 1,
/// columns 2-3, behind the two columns of TEXCOORD0) is exported in dword 3
/// of parameter 0, after TEXCOORD1's two dwords; TEXCOORD6 (register 4,
/// column 3, behind the three columns of TEXCOORD4) in dword 3 of
/// parameter 3, after TEXCOORD5 and TEXCOORD7, while the high half of
/// TEXCOORD4's second dword stays zero.
type PackedLayout = Vec<(u8, Vec<(u8, u8, u8, u8)>)>;

fn packed_layout(elements: &[SigElement], packs: &[(u8, Option<u8>)]) -> PackedLayout {
    let of_row = |r: u8| {
        let mut of: Vec<&SigElement> = elements
            .iter()
            .filter(|e| e.row == Some(u32::from(r)))
            .collect();
        of.sort_by_key(|e| e.col);
        of
    };
    let mut packs = packs.to_vec();
    packs.sort_unstable();
    packs.dedup_by_key(|p| p.0);
    // Per parameter: its first row, the dwords used, the elements.
    let mut layout: Vec<(u8, u8, Vec<(u8, u8, u8, u8)>)> = Vec::new();
    let mut behind = Vec::new();
    for &(a, b) in &packs {
        let mut placed = Vec::new();
        let mut at = 0u8;
        if !of_row(a).is_empty() {
            for r in [Some(a), b].into_iter().flatten() {
                let of = of_row(r);
                let Some((lead, more)) = of.split_first() else {
                    continue;
                };
                placed.push((at, r, lead.col, lead.cols));
                at += lead.cols.div_ceil(2);
                behind.extend(more.iter().map(|e| (r, e.col, e.cols)));
            }
        }
        layout.push((a, at, placed));
    }
    behind.sort_unstable();
    for (r, col, cols) in behind {
        let need = cols.div_ceil(2);
        if let Some(p) = layout.iter_mut().find(|p| p.1 + need <= 4) {
            p.2.push((p.1, r, col, cols));
            p.1 += need;
        }
    }
    layout.into_iter().map(|(a, _, of)| (a, of)).collect()
}

/// Where half `h` (dword h / 2, the high half when odd) of the parameter
/// whose first 16-bit row is `a` comes from: a register and column of
/// `elements`, none for padding ([`packed_layout`]; `packs` lists every
/// parameter packing two 16-bit rows per dword).
fn packed_half(
    elements: &[SigElement],
    packs: &[(u8, Option<u8>)],
    a: u8,
    h: u8,
) -> Option<(u8, u8)> {
    let layout = packed_layout(elements, packs);
    let (_, of) = layout.iter().find(|p| p.0 == a)?;
    of.iter().find_map(|&(dword, row, col, cols)| {
        let k = h.checked_sub(2 * dword)?;
        (k < cols).then_some((row, col + k))
    })
}

/// The pixel inputs packing two 16-bit rows per dword, as (first row,
/// second row) ([`packed_layout`]).
fn input_packs(io: &StageIo, inputs: &[SigElement]) -> Vec<(u8, Option<u8>)> {
    let StageIo::Ps {
        inputs: entries, ..
    } = io
    else {
        return Vec::new();
    };
    let partners = half_input_partners(io, inputs);
    entries
        .iter()
        .filter(|i| i.fp16 && i.pack2)
        .map(|i| {
            let b = if i.row2 != i.row {
                Some(i.row2)
            } else {
                partners.get(&i.row).copied()
            };
            (i.row, b)
        })
        .collect()
}

/// Vertex or mesh outputs of 16-bit values (see [`Lower::half_outputs`]):
/// a packed row's partner is the next 16-bit row of the signature that no
/// output entry names, taken in row order.
fn half_outputs(io: &StageIo, outputs: &[SigElement]) -> HashMap<u8, (bool, Option<u8>)> {
    let entries = match io {
        StageIo::Vs { outputs, .. } => outputs,
        StageIo::Ms(ms) => &ms.outputs,
        _ => return HashMap::new(),
    };
    let per_vertex = || entries.iter().filter(|o| o.param & 0x80 == 0);
    let mut free: Vec<u8> = outputs
        .iter()
        .filter(|e| e.half && e.kind == 0)
        .filter_map(|e| u8::try_from(e.row?).ok())
        .filter(|&r| !per_vertex().any(|o| o.row == r))
        .collect();
    free.sort_unstable();
    free.dedup();
    let mut halves: Vec<_> = per_vertex().filter(|o| o.fp16).collect();
    halves.sort_by_key(|o| o.row);
    halves
        .into_iter()
        .map(|o| {
            let b = o
                .pack2
                .then(|| free.iter().position(|&r| r > o.row))
                .flatten();
            (o.row, (o.pack2, b.map(|i| free.remove(i))))
        })
        .collect()
}

/// Pixel inputs packing two 16-bit rows per dword whose second row the
/// metadata leaves out (`row2` = `row`): as for outputs
/// ([`half_outputs`]), the next 16-bit row of the signature that no input
/// entry names, taken in row order (rows the metadata does give are taken
/// first).
fn half_input_partners(io: &StageIo, inputs: &[SigElement]) -> HashMap<u8, u8> {
    let StageIo::Ps {
        inputs: entries, ..
    } = io
    else {
        return HashMap::new();
    };
    let packed = || entries.iter().filter(|i| i.fp16 && i.pack2);
    let mut free: Vec<u8> = inputs
        .iter()
        .filter(|e| e.half && e.kind == 0)
        .filter_map(|e| u8::try_from(e.row?).ok())
        .filter(|&r| !entries.iter().any(|i| i.row == r))
        .filter(|&r| !packed().any(|i| i.row2 != i.row && i.row2 == r))
        .collect();
    free.sort_unstable();
    free.dedup();
    let mut missing: Vec<_> = packed().filter(|i| i.row2 == i.row).collect();
    missing.sort_by_key(|i| i.row);
    let mut partners = HashMap::new();
    for i in missing {
        if let Some(k) = free.iter().position(|&r| r > i.row) {
            partners.insert(i.row, free.remove(k));
        }
    }
    partners
}

/// Where a program's constant table starts in its code: where its
/// instructions end, unless a load at a fixed offset reads below that (then
/// at `lowest`, the lowest offset any load or descriptor names). The
/// program's constants follow its instructions, and a load at a computed
/// offset reads them, not instruction bytes. A table from offset 0 holds
/// those bytes as constants, and the driver reserves video memory for it in
/// every thread (desplmfao's change, Marvisak/VIctory#2143).
pub(super) fn code_table_start(p: &Program, addresses: &[&Address], lowest: u32) -> u32 {
    let code_end = p
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .map(|i| i.machine.offset + 4 * i.machine.words.len())
        .max()
        .unwrap_or(0) as u32;
    let fixed_below = addresses
        .iter()
        .any(|a| a.dynamic.is_none() && a.offset < code_end);
    if fixed_below {
        lowest
    } else {
        lowest.max(code_end & !3)
    }
}

fn unsupported(offset: usize, what: Why) -> Stop {
    Stop::Fail(ShaderError::Unsupported { offset, what })
}

fn has_memory_or_export_side_effect(inst: &Inst) -> bool {
    let name = inst.name();
    matches!(inst.fields, Fields::Exp { .. })
        || matches!(inst.fields, Fields::Flat { .. }) && !name.starts_with("global_load_")
        || name.contains("store")
        || name.contains("atomic")
        || matches!(inst.fields, Fields::Ds { .. })
            && !(name.starts_with("ds_read")
                || name.starts_with("ds_swizzle")
                || name.contains("permute")
                || name == "ds_nop")
}

fn whole_wave_side_effect(inst: &Inst) -> bool {
    has_memory_or_export_side_effect(inst)
        || inst.name() == "s_barrier"
        || matches!(inst.fields, Fields::Buffer { lds: true, .. } | Fields::Flat { lds: true, .. })
}

/// Whether a program's constant table starts where its instructions end
/// ([`code_table_start`]; `VICTORY_CODE_TABLE_AFTER=1`) instead of at the
/// lowest offset any load or descriptor names. Off by default.
///
/// A table from offset 0 is the whole program (16 to 18 KiB in the lighting
/// computes), which NVIDIA's compiler copies into every thread's local memory:
/// Xid 13 on an RTX 5090, gigabytes of video memory reserved on an RTX 5080.
/// Taken by default, the shorter table cost an RTX 3080 Ti 76 to 224 ms of card
/// time a frame instead of 18 to 19 on the Series X profile, with the picture
/// unchanged (A/B on #550); a computed load below the start reads the last
/// dword there, not the code's bytes. The switch is in the shader cache's key.
pub(super) fn code_table_after() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CODE_TABLE_AFTER").is_some_and(|v| v == "1"))
}

impl<'a> Lower<'a> {

    // ---- operands ----

    // ---- lane booleans ----

    // ---- results ----

    // ---- instructions ----
    // ---- instructions ----

}

/// The DXIL interpolation mode of a kind of barycentrics (none for the
/// pull model).
fn interp_mode(kind: Barycentric) -> Option<u8> {
    Some(match kind {
        Barycentric::PerspectiveCenter => 2,
        Barycentric::PerspectiveCentroid => 3,
        Barycentric::PerspectiveSample => 6,
        Barycentric::LinearCenter => 4,
        Barycentric::LinearCentroid => 5,
        Barycentric::LinearSample => 7,
        Barycentric::PerspectivePullModel => return None,
    })
}

#[cfg(test)]
mod tests;
