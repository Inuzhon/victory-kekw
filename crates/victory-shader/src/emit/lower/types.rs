use super::*;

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

pub(crate) struct Lower<'a> {
    pub(super) s: Shader,
    pub(super) geometry: Option<geometry::Stream>,
    pub(super) x: &'a Parts<'a>,
    pub(super) bad: &'a HashMap<Value, Why>,
    pub(super) lane_fail: HashMap<Value, Why>,
    pub(super) vals: HashMap<Value, Val>,
    pub(super) floats: HashMap<Value, V>,
    /// DXIL block per IR block (unreachable: none).
    pub(super) block: Vec<Option<usize>>,
    pub(super) cur: usize,
    pub(super) bools: HashMap<(usize, Bool), V>,
    pub(super) lane_bits: HashMap<Value, V>,
    /// IR phi location by value.
    pub(super) phi_at: HashMap<Value, (usize, usize)>,
    /// Descriptor dwords with no host value (addresses, formats, all of a constant
    /// buffer's): no program reads them as numbers ([`Self::dead`]).
    pub(super) stale: HashSet<Value>,
    /// See [`ordered_section`] (pixel programs).
    pub(super) ordered: HashSet<Site>,
    /// Raw UAV buffers (see [`Lower::entry`]) the program loads from past its
    /// wave's cache (GLC): other groups write what it waits for. On the host
    /// they are globally coherent; a load in a loop that only waits would
    /// be made once otherwise.
    pub(super) coherent: HashSet<(usize, u32)>,
    /// In the instruction being lowered: the host copy its root view's bytes
    /// are in ([`Lower::root_memory`]).
    pub(super) root_copy: Option<V>,
    /// Whether the page [`Lower::memory`] last looked for has a copy.
    pub(super) page_there: Option<V>,
    /// The looks in the directory of title memory that loads of a program
    /// that walks have made so far ([`Lower::memory_near`]), in the order
    /// they were lowered.
    pub(super) looks: Vec<Look>,
    /// The IR blocks' immediate dominators, once a load asked for them.
    pub(super) idom: Option<Vec<usize>>,
    pub(super) mask_phis: HashMap<Value, V>,
    pub(super) pending_masks: Vec<(V, usize, usize)>,
    pub(super) data_phis: Vec<(V, usize, usize)>,
    pub(super) read_phis: HashSet<Value>,
    pub(super) params: HashMap<Value, (usize, u32)>,
    pub(super) user_data: Option<V>,
    pub(super) user_reads: BTreeMap<u32, UserData>,
    pub(super) samplers: Vec<[u32; 4]>,
    pub(super) descriptors: HashMap<(Site, bool), &'a Source>,
    pub(super) scalar: HashMap<Site, Address>,
    /// Values a scalar or vector instruction or a phi reads, made on first use
    /// ([`Self::read_as_number`]).
    pub(super) numbers: OnceCell<HashSet<Value>>,
    /// The instructions reading each value, made on first use ([`Self::computed_with`]).
    pub(super) readers: OnceCell<HashMap<Value, Vec<&'a Inst>>>,
    pub(super) exports: HashMap<Site, &'a Export>,
    pub(super) interps: HashMap<Site, &'a Interp>,
    /// Inputs declared at center that are also evaluated at centroid.
    pub(super) centroid_inputs: HashSet<usize>,
    pub(super) handles: HashMap<(usize, Site, u8, bool, (u32, u32)), V>,
    /// The title's heap index and dedup key of each texture handle made from
    /// the heap, for [`Lower::mark_sampled`].
    pub(super) heap_indices: HashMap<V, (V, bool, Option<MarkKey>)>,
    /// IR blocks in which [`Lower::mark_sampled`] already emitted a mark for
    /// `(key, per_lane)`.
    pub(super) marked_slots: HashMap<(MarkKey, bool), Vec<usize>>,
    /// Texture handles the image instruction being lowered read, marked
    /// after it.
    pub(super) pending_marks: Vec<V>,
    /// Element strides read from the host's table by heap slot
    /// ([`super::shader::SLOT_STRIDES`]), by block and descriptor load.
    pub(super) strides: HashMap<(usize, Site, u8), V>,
    /// Blocks splitting the edge from one IR block to another.
    pub(super) edges: HashMap<(usize, usize), usize>,
    /// Per IR block: a `done` export is behind every lane entering it.
    pub(super) exported: Vec<bool>,
    /// Reverse-postorder index per IR block.
    pub(super) rpo: Vec<usize>,
    /// DXIL block each IR block ends in (guarded stores split blocks).
    pub(super) tail: Vec<Option<usize>>,
    /// The program writes UAVs: barriers fence them too.
    pub(super) writes_uavs: bool,
    /// src0 of the current instruction as DPP fetched it.
    pub(super) src0: Option<V>,
    /// Compute code that reads other lanes: thread ids follow the host
    /// lanes, so lane n is console lane n.
    pub(super) console_lanes: bool,
    /// Mesh: the thread index in the group (made in the entry block).
    pub(super) flat: Option<V>,
    /// Mesh: IR blocks whose `s_barrier` is left out.
    pub(super) no_barrier: HashSet<usize>,
    /// IR blocks whose `s_barrier` not every lane is sure to reach (a lane
    /// branch lies between the entry and the block, or the program has a
    /// loop a lane can be cut out of): the barrier there keeps its fences
    /// and does not wait for the group ([`super::group_sync`]).
    pub(super) fence_only: HashSet<usize>,
    /// A group barrier before every LDS access (a console wave run as two host waves).
    pub(super) split_lds: bool,
    /// With `split_lds`, LDS accesses in lane branches: per IR block whether every lane runs
    /// it, and whether the host waves meet at its start and before its exit ([`super::lds::analyze`]).
    pub(super) lds_meet: Option<(Vec<bool>, Vec<(bool, bool)>)>,
    /// Cross-half UAV write-then-read ordering on 32-lane hosts: convergent `(block, inst)` sites
    /// that need a group+UAV barrier (`dx.op.barrier` mode `1 | 2`) before the instruction.
    pub(super) uav_before_inst: HashSet<(usize, usize)>,
    /// Cross-half UAV write-then-read ordering on 32-lane hosts: convergent IR blocks that need a
    /// group+UAV barrier (`dx.op.barrier` mode `1 | 2`) before exiting into a divergent load.
    pub(super) uav_before_exit: Vec<bool>,
    /// Cross-half UAV write-then-read ordering on 32-lane hosts: non-convergent `(block, inst)`
    /// sites that emit a fence-only `dx.op.barrier(2)` (never a group sync, avoiding deadlock).
    pub(super) uav_fence_before_inst: HashSet<(usize, usize)>,
    /// A console wave64 program run as two host waves of 32 that exchange through LDS: the first
    /// of two exchange dwords, whether the group has no upper half (32 threads or fewer), and per
    /// IR block whether every lane runs it (exchanges need both halves there).
    pub(super) exchange: Option<(u32, bool, Vec<bool>)>,
    /// Extra group-shared dwords used by static half-wave exchange sites.
    pub(super) private_exchange_dwords: u32,
    /// With `exchange`: nothing is exchanged, each host wave acts as a wave
    /// of its own ([`with_local_waves`]).
    pub(super) local: bool,
    /// The instruction being lowered may read a lane mask as a number under
    /// `local` (a bit count, a first set bit, `v_mbcnt`).
    pub(super) local_ok: bool,
    /// With `local`: every mask read and lane read is taken per host wave
    /// ([`with_local_waves_any`]).
    pub(super) local_any: bool,
    /// With `exchange`: VGPR values every lane holds alike ([`lane_uniform`]); a first-lane
    /// read of one needs nothing from the other host wave.
    pub(super) uniform: HashSet<Value>,
    /// With `exchange`: the wave ORs that only steer a loop over each lane's own bits, which
    /// a host wave takes over its own lanes wherever they stand ([`super::own_bits`]).
    pub(super) own_bits: super::own_bits::OwnBits,
    /// A folded program ([`with_folded`]): per IR block whether every lane runs it.
    pub(super) every_lane: Option<Vec<bool>>,
    /// The console lane (0..63) of this thread, made in the entry block.
    pub(super) clane: Option<V>,
    /// The first exchange dword of this thread's console wave ([`Self::exchange_pair`]).
    pub(super) pair: Option<V>,
    /// A console wave64 program in host waves of 32: the LDS dword counting the console threads
    /// handed to host waves (`wave_base`), and the base made in the entry block.
    pub(super) halves: Option<u32>,
    /// A program with console lanes in a group of several host waves (not `halves`): the LDS
    /// dword of `wave_base`'s counter. A host need not give a host wave a wave-aligned run of
    /// flat thread ids (NVIDIA fills 2-D groups from 16 x 2 tiles), so the waves take their
    /// console threads from a counter as with `halves` (fxceless issue #1243, Vice-Tay c125c0c).
    pub(super) ticket: Option<u32>,
    pub(super) wave_base: Option<V>,
    /// With `wave_base`: this thread's place among the active lanes of its host wave.
    pub(super) wave_rank: Option<V>,
    /// The host waves of a console wave meet on their own ([`with_pair_meetings`]): the first
    /// of the LDS dwords that count each console wave's arrivals, and the dword of this
    /// thread's console wave (made in the entry block).
    pub(super) pairs: Option<u32>,
    pub(super) meeting: Option<V>,
    /// With `pairs`: the LDS accesses that need no meeting ([`LdsOrder`]).
    pub(super) lds_unordered: HashSet<(usize, usize)>,
    /// LDS atomics in loops that get no meeting ([`LdsOrder::looped`]).
    pub(super) lds_looped: HashSet<(usize, usize)>,
    /// With `pairs`: the console waves of the group, and the first of this console wave's
    /// exchange dwords ([`Self::exchange_dword`], made in the entry block).
    pub(super) pair_waves: u32,
    pub(super) pair_base: Option<V>,
    /// With `pairs`: per IR block whether every thread of the group runs it, once (no lane
    /// branch, wave-wide branch or loop between it and the entry; no loop a lane can be cut out
    /// of). None without `pairs`, or when not known.
    pub(super) group_blocks: Option<Vec<bool>>,
    /// With `pairs`: a half that ran out stops writing, and a half that left is not waited
    /// for ([`pair`]); not in a dispatch counted in threads, whose lanes past the count leave
    /// before the counts of lanes that left are made.
    pub(super) pair_safe: bool,
    /// Vertex and mesh outputs holding 16-bit values: row, whether two per
    /// dword, and the row packed after it.
    pub(super) half_outputs: HashMap<u8, (bool, Option<u8>)>,
    /// How lane masks become data.
    pub(super) mask_data: MaskData,
    /// The instruction being lowered may read lane masks as data.
    pub(super) mask_ok: bool,
    /// The scalar operation being lowered computes the number of a mask it writes, asked for
    /// by [`Self::mask_number`]; it is not lowered as one otherwise.
    pub(super) number_of_mask: bool,
    /// Ballots of masks read as data, by low dword: (low, high).
    pub(super) ballots: HashMap<Value, (V, V)>,
    /// Masks whose ballot is being built: a mask whose lane bit needs its
    /// own value as a number (an opaque mask keyed by a dword it shares
    /// with another) would otherwise recurse until the stack overflows.
    pub(super) balloting: HashSet<Value>,
    /// Block writing each value.
    pub(super) def_block: HashMap<Value, usize>,
    /// IR block being lowered.
    pub(super) cur_ir: usize,
    /// Whole-wave sections by block and start index.
    pub(super) sections: HashMap<usize, HashMap<usize, super::wave::Section>>,
    /// Values written in a section that code outside it reads.
    pub(super) section_out: HashSet<Value>,
    pub(super) mode16: round16::Mode,
    /// The program's constant table, its first byte from
    /// [`code_table_start`]: global, first byte, dwords.
    pub(super) code_table: Option<(V, u32, u32)>,
    /// Loop headers' iteration counters (see [`LOOP_LIMIT`]): the phi by
    /// IR block, and its incoming (value, DXIL block) pairs.
    pub(super) counters: HashMap<usize, (V, Vec<(V, usize)>)>,
    pub(super) particle_knee: Option<f32>,
    pub(super) glass_miss_surface: Option<usize>,
    pub(super) small_particle_weight: Option<V>,
    /// The source-light export and its scale, for the paired transmission export in the same block.
    pub(super) particle_source_scale: Option<(usize, V)>,
    /// Loop headers whose trip count the program fixes, with that count
    /// ([`trips::constant_trip`]): above the stage's cap, it is theirs.
    pub(super) trips: HashMap<usize, u32>,
    /// The block a loop stopped by [`LOOP_LIMIT`] leaves the program from.
    pub(super) abort: Option<usize>,
    /// Mesh loops whose latches jump back unconditionally and stop at the
    /// limit through an exit of their own instead of [`Self::abort`]: by
    /// exiting block, the header and the target outside the loop.
    pub(super) exit_caps: HashMap<usize, (usize, usize)>,
    /// This shader meets the two halves of each console wave on their own.
    pub(super) half_meet: bool,
    /// First LDS dword of the per-wave meet table, and how many sites fit.
    pub(super) meet_base: u32,
    pub(super) meet_cap: u32,
    pub(super) meet_waves: u32,
    /// First of three LDS dwords: meetings, wait polls, wait atomics.
    pub(super) meet_tally: u32,
    pub(super) meets: u32,
    /// Half-meet sites that order a shader LDS read, and those that order a write.
    pub(super) lds_reads: u32,
    pub(super) lds_writes: u32,
    /// The counter UAV, made once in the entry.
    pub(super) meet_uav: Option<V>,
    /// The last LDS access in this block since a meet: `false` a read, `true` a write.
    pub(super) lds_run: Option<bool>,
    /// Set when a meet cannot be placed; [`Lower::run`] then refuses the shader.
    pub(super) meet_refuse: Option<&'static str>,
    /// IR blocks both halves of a console wave run ([`all_lane_blocks`]).
    pub(super) wave_all: Vec<bool>,
    /// IR blocks every thread of the group runs ([`every_thread_blocks`]).
    pub(super) group_all: Vec<bool>,
    /// The open block after the last half meet, when one split the current block.
    pub(super) sync_block: usize,
    /// Whether this lane is within the `USER_DISPATCH_THREADS_X` count when
    /// threads past the count stay for barriers or two-wave exchanges instead
    /// of returning at entry.
    pub(super) partial_active: Option<V>,
    /// Cube image sites (`dim` 3) whose descriptor is a `TextureCubeArray`.
    pub(super) cube_arrays: HashSet<Site>,
    #[cfg(test)]
    pub(super) group_barriers: u32,
    #[cfg(test)]
    pub(super) half_meet_count: u32,
    #[cfg(test)]
    pub(super) group_sync_blocks: Vec<usize>,
    /// The lifted ray queries (`VICTORY_HW_RT=1`, [`rayquery`]); empty otherwise.
    pub(super) rq: rayquery::Plan,
    /// `RayQuery` handle per lifted query.
    pub(super) rq_handles: HashMap<usize, V>,
    /// Selector join per merged query ([`rayquery::MergedQuery`]).
    pub(super) rq_merge_phis: HashMap<usize, V>,
    /// `(tlas_root_slot, table_root_slot, table_dword)` of the lifted queries.
    pub(super) tlas_srvs: Vec<(u8, u8, u32)>,
}

/// One look in the directory of title memory ([`Lower::memory_near`]): what
/// a later load of the same 64 KiB page needs in place of a look of its own.
#[derive(Clone, Copy)]
pub(crate) struct Look {
    /// The IR block whose code made it. (Its values are made at the top of
    /// that block's code, in no branch of an instruction's own: they hold in
    /// every block that one dominates.)
    pub(super) ir: usize,
    /// The address registers' values the load named, before its offset.
    pub(super) base: (V, V),
    /// The page's number (clamped: its entry in the directory).
    pub(super) page: V,
    /// The heap slot of the copy's view and the page's first byte in it.
    pub(super) slot: V,
    pub(super) start: V,
    /// Whether the page has a copy.
    pub(super) there: V,
    /// The host block `slot` and `start` are made in (not in a branch of an
    /// instruction's own), and the handle of the view at `slot` if that
    /// block has one.
    pub(super) home: usize,
    pub(super) view: Option<V>,
}


/// How an interpolation evaluates an input channel.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Eval {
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
pub(crate) enum Val {
    I32(V),
    Bit(V),
    Missing(Why),
}

pub(crate) enum Stop {
    /// A phi whose incoming value has no DXIL form was read: redo with it missing.
    Retry(Value, Why),
    Fail(ShaderError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Numeric {
    Unorm,
    Snorm,
    Uscaled,
    Sscaled,
    Uint,
    Sint,
    Float,
}

/// Stable identity of a texture heap-index expression, used to avoid emitting
/// duplicate [`Lower::mark_sampled`] blocks along dominated IR paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MarkKey {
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

/// Lane masks read as numbers (`s_bcnt1`, `s_ff1`, `v_mbcnt`, scalar
/// compares, bit tests) are ballots of the lanes' booleans, taken where the
/// mask is written: structurisation's `active` masks hold only lanes that
/// reach that block, so the ballot misses none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaskData {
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


pub(crate) type Why = &'static str;

pub(crate) const TWO_PI: f32 = std::f32::consts::TAU;
/// `s_sendmsg` id of a mesh or NGG stage's output allocation request.
pub(crate) const GS_ALLOC_REQ: u16 = 9;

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
pub(crate) type PackedLayout = Vec<(u8, Vec<(u8, u8, u8, u8)>)>;


/// `s_sendmsg` id that ends a pixel wave's ordered section.
pub(crate) const ORDERED_PS_DONE: u16 = 7;

/// Hardware register (of `s_setreg_b32`) a pixel wave names its packer in
/// before it waits for the waves it overlaps.
pub(crate) const POPS_PACKER: u16 = 25;

/// The operand `src_pops_exiting_wave_id`.
pub(crate) const POPS_EXITING: u8 = 239;

pub(crate) const HDR_MAX: f32 = 65024.0;

/// Iterations after which a loop is left (per entry into it), unless
/// [`super::loop_limit`] says otherwise. The console runs a loop as long as
/// its data says; data the host has not mirrored yet (a null view reads
/// zeros) can make that four billion iterations, which hangs the host GPU
/// until the driver resets it. A lane that reaches the limit leaves the
/// program as killed (a pixel discards).
// shortcut: a genuine loop of more iterations than this is cut short too.
pub(crate) const LOOP_LIMIT: u32 = 1 << 20;

/// What a value holding a lane mask read as a number stops with.
pub(crate) const LANE_MASK: Why = "a lane mask read as data";

pub(crate) const DIVERGENT_MASK_EXCHANGE: Why = "a lane mask exchanged where not every lane runs";

/// A mask with lanes outside EXEC where it is written, read as a number where the lanes that
/// run that block are not all of the wave.
pub(crate) const MASK_ELSEWHERE: Why = "a lane mask holding lanes elsewhere read as data";

/// LDS dwords a host thread group has (D3D12: 32 KiB).
pub(crate) const HOST_LDS_DWORDS: u32 = 8192;

/// Polls of a meeting's counter before a host wave goes on without its partner
/// ([`Lower::meet`]): a partner that never comes (lanes cut out of a loop at
/// [`LOOP_LIMIT`]) costs wrong values, not a hung card. A poll is a few hundred
/// nanoseconds; the partner, in the same group on the same unit, is at most a memory
/// fetch behind.
pub(crate) const MEETING_POLLS: u32 = 1 << 12;

/// The refusal of a first half of an interpolation whose result is read
/// as data ([`Lower::interp`]).
pub(crate) const FIRST_HALF: &str = "the first half of an interpolation";


/// The widest wave the host GPU runs (0: not known – no host-specific forms); see
/// [`set_host_max_wave`].
pub(crate) static HOST_MAX_WAVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 人脸重定位计算产生的会合点数量，整个进程共用一个计数器。
pub(crate) static MEET_SITES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Of those sites, the ones that order a shader LDS read, and a shader LDS write.
pub(crate) static MEET_LDS_READS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(crate) static MEET_LDS_WRITES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(crate) static HOST_RDNA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
