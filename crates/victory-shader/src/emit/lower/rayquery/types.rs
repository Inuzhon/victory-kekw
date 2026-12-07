use super::*;

/// A user-level loop-carried accumulator updated inside a non-opaque candidate
/// callback (e.g. closest translucent/water/front-face distance).
#[derive(Debug, Clone)]
pub(crate) struct Accumulator {
    /// Header PHI value in `H`.
    pub header_phi: Value,
    /// All in-loop copies/PHIs of `header_phi` (outside callback) that should
    /// resolve to the `proceed_hdr` PHI inside the callback.
    pub in_loop_vals: Vec<Value>,
    /// Value flowing out of the callback into `tri_commit_merge` / back-edge.
    pub next_val: Value,
    /// Additional SSA values inside `L` (e.g. post-`tri_commit_merge` copies)
    /// that resolve to this accumulator outside `L`.
    pub out_vals: Vec<Value>,
}

/// An inlined non-opaque candidate callback subgraph inside a lifted BVH loop.
#[derive(Debug, Clone)]
pub(crate) struct Callback {
    /// Whether the callback is a separate multi-block CFG starting at
    /// `blocks[0]` and merging at `merge_block`, or an inline guarded slice
    /// `(inline_block, start_inst..end_inst)` inside a single block.
    pub kind: CallbackKind,
    /// SSA value of `v_t` (candidate ray T) read inside the callback.
    pub cand_t: Value,
    /// SSA value of `v_inv_d = rcp(denom)` (if read inside the callback).
    pub cand_inv_d: Option<Value>,
    /// SSA values of candidate barycentrics `u` and `v` (if computed before callback).
    pub cand_u: Option<Value>,
    pub cand_v: Option<Value>,
    /// SSA value of candidate front face `0xfe`/`0xff` (if computed before callback).
    pub cand_ff: Option<Value>,
    /// SSA values of `cur_tri`, `cur_inst`, `v_flags` read inside the callback.
    pub cand_tris: Vec<Value>,
    pub cand_insts: Vec<Value>,
    pub cand_flags: Vec<Value>,
    /// SSA value of `v_tmax_old` (current committed T) read inside the callback.
    pub committed_t_old: Value,
    /// SSA values of previous committed hit state read inside the callback.
    pub committed_tri_old: Option<Value>,
    pub committed_inst_old: Option<Value>,
    pub committed_u_old: Option<Value>,
    pub committed_v_old: Option<Value>,
    pub committed_ff_old: Option<Value>,
    /// Instruction inside the callback that conditionally selects `v_t` vs
    /// `v_tmax_old` (or `cur_tri` vs `hit_tri_old`) to decide commit!
    pub commit_decision: CommitDecision,
    /// Whether committing a non-opaque hit also aborts traversal (`v_state = 0`).
    pub abort_on_commit: bool,
    /// `Atom::Lane(v)` values defined in `L \ callback` that must be pre-bound
    /// so guards/branches/masks inside the callback don't refer to skipped
    /// traversal blocks.
    pub prebound_lanes: Vec<(Value, PreboundLane)>,
    /// `Atom::Phi(id)` mask-PHI values defined in `L \ callback` that must be
    /// pre-bound to `true` inside the callback.
    pub prebound_mask_phis: Vec<Value>,
    /// Implicit old-dst VGPR reads on guarded instructions inside the callback
    /// whose defining sites are in `L \ callback` (bound to 0 so `Lower::write`
    /// never sees a missing value).
    pub dead_old_dsts: Vec<Value>,
    /// Read-only in-loop PHIs/copies (e.g. Template B `inner_header` PHIs)
    /// explicitly read inside the callback, mapped to the `outer_header` PHI or
    /// pre-loop value they carry into the callback.
    pub forwarded_in_loop_vals: Vec<(Value, Value)>,
}

/// A `global_load_dword*` replaced by a DXIL `RayQuery` attribute intrinsic.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AttrLoad {
    /// Query or cross-query merge backing this attribute load.
    pub source: AttrSource,
    /// Whether this load reads a candidate attribute (inside callback) or committed attribute.
    pub candidate: bool,
    pub kind: AttrKind,
}

/// A CFG merge block joining the committed hit outputs of 2+ lifted queries
/// (e.g. Near TLAS hit vs Far TLAS fallback hit).
#[derive(Debug, Clone)]
pub(crate) struct MergedQuery {
    /// IR block where the queries' committed hit state merges.
    pub merge_block: usize,
    /// Sorted, deduplicated indices into `Plan::query_list`.
    pub queries: Vec<usize>,
    /// For each predecessor slot `n` of `p.blocks[merge_block].preds`:
    /// `Some(qidx)` if that edge carries hits from `qidx`, or `None` for a miss/unreachable edge.
    pub pred_query: Vec<Option<usize>>,
}

/// One lifted BVH traversal loop.
#[derive(Debug, Clone)]
pub(crate) struct Query {
    /// Loop header IR block `H`.
    pub header: usize,
    /// Loop latch IR block `T` (unique predecessor of `exit` inside the loop
    /// whose `tail` is wired to `done_blk`/`merge_blk`).
    pub latch: usize,
    /// Single exit IR block `E` outside the loop.
    pub exit: usize,
    /// All IR blocks belonging to the natural loop (including `header` and `latch`).
    pub loop_blocks: HashSet<usize>,
    /// Predecessors of `header` outside `loop_blocks`.
    pub entry_preds: Vec<usize>,
    /// Where the TLAS acceleration structure handle comes from.
    pub tlas: TlasSource,
    /// Ray input values (either `header` PHIs or loop-invariant values defined before `H`).
    pub origin_vals: [Value; 3],
    pub dir_vals: [Value; 3],
    pub tmax_val: Value,
    /// Optional per-lane active mask (Template B wave-shared loops: lanes with 0 bit
    /// skip `TraceRayInline` and preserve their pre-loop initial values).
    pub active_mask: Option<Value>,
    /// Initial `TMin`.
    pub tmin: TMin,
    /// `InstanceMask`.
    pub instance_mask: InstanceMask,
    /// Constant `RAY_FLAG_*` bits passed to `allocateRayQuery`.
    pub const_ray_flags: u32,
    /// Optional dynamic `RAY_FLAG_*` value passed to `TraceRayInline`.
    pub dyn_ray_flags: Option<Value>,
    /// Optional non-opaque candidate callback subgraph.
    pub callback: Option<Callback>,
    /// User loop-carried accumulators updated inside `callback`.
    pub accumulators: Vec<Accumulator>,
    /// Every SSA value defined inside `loop_blocks` that is used outside
    /// `loop_blocks` (in `exit` PHIs or later instructions), mapped to how it
    /// is materialized from the `RayQuery`, plus its optional pre-loop initial
    /// value (`header_phi`) preserved for inactive lanes when `active_mask` is set.
    pub live_outs: Vec<(Value, LiveOutKind, Option<Value>)>,
}

/// Complete lifting plan computed before `Lower::new` / `Lower::run`.
#[derive(Default)]
pub(crate) struct Plan {
    /// All lifted queries in program order.
    pub query_list: Vec<Query>,
    /// Lookup by loop header block `H` -> index into `query_list`.
    pub by_header: HashMap<usize, usize>,
    /// All blocks in `L \ {H}` for every lifted query (skipped by `Lower::run`
    /// and excluded from wave64/LDS analysis; callback blocks are lowered
    /// explicitly inside `emit_ray_query`).
    pub skipped_blocks: HashSet<usize>,
    /// Blocks inside lifted queries that are actually lowered (callback blocks)
    /// — NOT skipped from wave64/LDS analysis!
    pub callback_blocks: HashSet<usize>,
    /// Instructions outside `skipped_blocks` that become dead once the BVH
    /// loops are lifted (TLAS+48 root load -> 0 or 1, pre-loop stack init
    /// `ds_write_b32`/`v_writelane_b32`/`v_mbcnt` -> 0, dead `[instance + 60]`
    /// BLAS base loads -> 0).
    pub dead_sites: HashMap<Site, u32>,
    /// `global_load_dword*` sites (in callbacks or post-loop) replaced with
    /// DXIL `RayQuery` attribute getters.
    pub attr_loads: HashMap<Site, AttrLoad>,
    /// Cross-query post-loop merge blocks whose committed attributes are
    /// dispatched dynamically by a merge-block selector PHI.
    pub merged_queries: Vec<MergedQuery>,
    /// Lookup by IR merge block -> indices into `merged_queries`.
    pub merged_by_block: HashMap<usize, Vec<usize>>,
    /// Unique `(tlas_slot, table_root_slot, table_dword)` bindings to declare.
    pub tlas_bindings: Vec<(u8, u8, u32)>,
    /// Traversal loops found (`bvh64` sites, `bvh32` outer loops and lone
    /// sites) and lifted, for the counters ([`super::super::super::RayQueries`]).
    pub found: [u16; 2],
    pub lifted: [u16; 2],
    /// Why the first loop left in software was.
    pub first_skip: Option<String>,
}

pub(crate) struct IrIndex<'a> {
    pub(super) p: &'a Program,
    /// Defining instruction `(block, inst_idx)` for non-PHI SSA values.
    pub(super) def_inst: HashMap<Value, Site>,
    /// Defining PHI `(block, phi_idx)` for PHI SSA values.
    pub(super) def_phi: HashMap<Value, (usize, usize)>,
    /// Block defining each value (inst or PHI).
    pub(super) def_block: HashMap<Value, usize>,
    /// All instruction uses `(block, inst_idx)` of each SSA value.
    pub(super) inst_uses: HashMap<Value, Vec<Site>>,
    /// All PHI uses `(block, phi_idx)` of each SSA value.
    pub(super) phi_uses: HashMap<Value, Vec<(usize, usize)>>,
    pub(super) rpo: Vec<usize>,
    pub(super) idom: Vec<usize>,
}

pub(crate) struct SurvivingMeta {
    pub(super) tlas_shr8_lo_vals: HashSet<Value>,
    pub(super) tlas_lo_vals: HashSet<Value>,
    pub(super) committed_inst_vals: HashSet<Value>,
    pub(super) committed_tri_vals: HashSet<Value>,
}

pub(crate) struct LoopCandidate {
    pub(super) is_bvh32: bool,
    pub(super) bvh_site: Site,
    pub(super) header: usize,
    pub(super) latch: usize,
    pub(super) exit: usize,
    pub(super) loop_blocks: HashSet<usize>,
    pub(super) entry_preds: Vec<usize>,
    pub(super) origin_vals: [Value; 3],
    pub(super) dir_vals: [Value; 3],
    pub(super) tmax_val: Value,
    pub(super) tmax_phi: Option<Value>,
    pub(super) active_mask: Option<Value>,
    pub(super) tlas_info: TlasInfo,
    pub(super) inst_block_info: InstanceBlockInfo,
    pub(super) tri_info: TriHitInfo,
    pub(super) const_ray_flags: u32,
    pub(super) tlas_root_load: Option<Site>,
    pub(super) bvh32_preloop_regs: Vec<Value>,
    pub(super) bvh32_preloop_dead: Vec<Site>,
}

pub(crate) struct FinalizedCandidate {
    pub(super) live_outs: Vec<(Value, LiveOutKind, Option<Value>)>,
    pub(super) accumulators: Vec<Accumulator>,
    pub(super) attr_loads: Vec<(Site, AttrLoad)>,
    pub(super) dead_sites: Vec<(Site, u32)>,
    pub(super) committed_inst_vals: HashSet<Value>,
    pub(super) committed_tri_vals: HashSet<Value>,
}

pub(crate) struct TlasInfo {
    pub(super) kind: TlasKind,
    pub(super) load_site: Site,
    /// Masked TLAS VA low (`s_and_b32 ..., d0, 0xffffff00`).
    pub(super) tlas_lo_vals: HashSet<Value>,
    /// Shifted TLAS base low (`s_lshr_b64 ..., [d0:d1], 8`) and its direct
    /// non-PHI register copies (used to identify cross-query merge PHIs).
    pub(super) tlas_shr8_lo_vals: HashSet<Value>,
}

pub(crate) struct LeafFetchInfo {
    /// `inst_dwords[0]` plus any forward PHIs/copies inside `loop_blocks` (not crossing `header`).
    pub(super) dw0_vals: HashSet<Value>,
    /// `cur_inst` VGPR/SGPR plus forward PHIs/copies inside `loop_blocks`.
    pub(super) cur_inst_vals: HashSet<Value>,
    /// `cur_tri` VGPR written when `kind != 6` plus forward PHIs/copies inside `loop_blocks`.
    pub(super) cur_tri_vals: HashSet<Value>,
    /// Triangle dword 12 (`tri_dw12`, loaded via `global_load_dword [tri+48]`), if separate from `dw0_vals`.
    pub(super) tri_dw12_vals: HashSet<Value>,
}

pub(crate) struct InstanceBlockInfo {
    pub(super) mask: InstanceMask,
    /// `RAY_FLAG_CULL_BACK_FACING_TRIANGLES` / `CULL_FRONT` / `NONE`.
    pub(super) cull_flags: u32,
    /// `RAY_FLAG_FORCE_OPAQUE` / `FORCE_NON_OPAQUE` / `NONE`.
    pub(super) opacity_flags: u32,
    /// Optional dynamic `RAY_FLAG_*` register passed directly to `TraceRayInline`.
    pub(super) dyn_ray_flags: Option<Value>,
    /// The `v_flags` value updated by `v_bfi_b32 ..., 60, ...` (or its final `v_bfi_b32 ..., 0xffffff80, ...`).
    pub(super) flags_bfi_val: Value,
}

pub(crate) struct TriHitInfo {
    pub(super) tmin: TMin,
    pub(super) accept_first_hit: bool,
    pub(super) cull_non_opaque: bool,
    pub(super) cull_opaque: bool,
    pub(super) hit_tri_phi: Option<Value>,
    pub(super) hit_inst_phi: Option<Value>,
    pub(super) hit_u_phi: Option<Value>,
    pub(super) hit_v_phi: Option<Value>,
    pub(super) hit_ff_phi: Option<Value>,
    pub(super) callback: Option<Callback>,
    /// `v_flags` header PHI (if any).
    pub(super) flags_phi: Option<Value>,
    /// Blocks in `loop_blocks` where committed hit values or user callback state
    /// can be written (`tri_block`, `search_blk`, `tri_merge_block`, `cb_blocks`).
    /// Any live-out defined strictly outside these blocks is provably BVH-internal
    /// traversal scratch (e.g. wave stack / box sort temporaries reused as
    /// uninitialized register slots by a post-loop array).
    pub(super) hit_and_cb_blocks: HashSet<usize>,
}

/// A conjunction of `(Bool, polarity)` clauses holding at an observation site
/// (capped at 6 literals; fewer literals = strictly weaker = 100% sound).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClauseSet(pub(crate) Vec<(Bool, bool)>);

impl ClauseSet {
    pub(crate) fn from_pair(a: Bool, b: Bool) -> Self {
        let mut v = Vec::with_capacity(2);
        if a != Bool::TRUE {
            v.push((a, true));
        }
        if b != Bool::TRUE && b != a {
            v.push((b, true));
        }
        Self(v)
    }

    pub(crate) fn with_lit(&self, b: Bool, pol: bool) -> Self {
        if b == Bool::TRUE && pol {
            return self.clone();
        }
        if self.0.contains(&(b, pol)) || self.0.len() >= 12 {
            return self.clone();
        }
        let mut v = self.0.clone();
        v.push((b, pol));
        Self(v)
    }

    pub(crate) fn meets_with(
        &self,
        st: &crate::structure::Structured,
        extra: &[(Bool, bool)],
        meets: &mut crate::structure::Meets,
    ) -> bool {
        let mut all = Vec::with_capacity(self.0.len() + extra.len());
        all.extend_from_slice(&self.0);
        for &(b, p) in extra {
            if !(b == Bool::TRUE && p) {
                all.push((b, p));
            }
        }
        if all.is_empty() {
            return true;
        }
        st.bools.meet_seen(&all, meets)
    }
}


/// Ray TMin operand.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TMin {
    Zero,
    Value(Value),
}

/// Instance inclusion mask operand (low 8 bits).
#[derive(Debug, Clone, Copy)]
pub(crate) enum InstanceMask {
    Const(u8),
    /// Dynamic mask already in bits 7:0.
    Value(Value),
    /// Dynamic mask shifted into bits 31:24 (`val >> 24`).
    ValueShr24(Value),
}

/// Where the query's TLAS handle comes from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TlasSource {
    /// Fixed entry in a descriptor table `(table_root_slot, table_dword)`,
    /// bound via a direct root `RaytracingAccelerationStructure` SRV at `tlas_slot`.
    RootTable {
        tlas_slot: u8,
    },
    /// Dynamic descriptor in `ResourceDescriptorHeap[]` at byte offset `byte_off`
    /// (`index = (byte_off + const_off) >> 5`).
    Heap {
        const_off: u32,
        dynamic: Option<Value>,
    },
}

/// How an `Atom::Lane(v)` defined inside the skipped BVH traversal before a
/// non-opaque candidate callback is materialized inside the callback.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PreboundLane {
    Const(bool),
    CandFrontFace,
}

/// How a lifted query's live-out SSA value is materialized after `Proceed()`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LiveOutKind {
    CommittedRayT,
    CommittedHitSentinel,
    CommittedBaryU,
    CommittedBaryV,
    CommittedFrontFace,
    IterOverflowZero,
    /// Provably dead outside the loop (only referenced by non-pruned dead SSA PHIs).
    DeadZero,
    /// Index into `Query::accumulators`.
    Accumulator(usize),
}

#[derive(Debug, Clone)]
pub(crate) enum CallbackKind {
    /// Separate blocks in RPO order, ending by branching to `merge_block`.
    Blocks {
        blocks: Vec<usize>,
        merge_block: usize,
    },
    /// Straight-line predicated instructions in a single IR block.
    Inline {
        block: usize,
        start: usize,
        end: usize,
    },
}

/// How the candidate callback decides whether to commit the candidate triangle.
#[derive(Debug, Clone, Copy)]
pub(crate) enum CommitDecision {
    /// Always commit (`Proceed` body unconditionally commits).
    Always,
    /// Never commit (side-effect-only callback).
    Never,
    /// Commit when lane mask `mask_val` is `true` (if `!invert`) or `false` (if `invert`).
    Mask { mask_val: Value, invert: bool },
}

/// Which `RayQuery` handle(s) back an attribute load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttrSource {
    /// Single lifted query index in `Plan::query_list`.
    Single(usize),
    /// Cross-query merge index in `Plan::merged_queries` (e.g. Near + Far TLAS
    /// queries converging at a shared post-loop attribute block).
    Merged(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttrKind {
    InstanceId,
    InstanceContribution,
    InstanceIndex,
    GeometryIndexShl8,
    PrimitiveIndex,
    ObjToWorldRow(u8),
    /// Constant 32-bit replacement (e.g. RDNA2 `triangle_id` = `0x04040404`,
    /// unquantized BLAS header word = `0x00ffffff`).
    ConstU32(u32),
    /// Synthetic triangle vertex (`0` = origin, `1`/`2` = Duff orthonormal
    /// basis vectors `(t1, t2)` whose cross product faces `-ObjectRayDir * ff`)
    /// for shaders that fetch BLAS triangle vertices solely to compute a
    /// geometric normal (e.g. `CS_RaytraceVBuffer_*` screen-space normal test).
    SynthTriVertex(u8),
}

pub(crate) enum TlasKind {
    Table((u8, u32)),
    Heap { const_off: u32, dynamic: Option<Value> },
}

/// Disjunctive observation-condition lattice per SSA value:
/// - `Disj(sets)`: every live observation of `v` so far satisfies at least one
///   conjunction in `sets` (capped at 6 distinct sets before widening to `Any`).
/// - `Any`: `v` may be observed unconditionally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObsState {
    Disj(Vec<ClauseSet>),
    Any,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum TriNodeOff {
    Fixed(u32),
    /// Dynamic `52 + 4 * subtri` (or `cndmask(52, 52 + 4*subtri, subtri < 2)`) for `PrimitiveIndex`.
    PrimIdDynamic,
    /// `(blas_base << 8) + off` (BLAS header word, e.g. `+60` quantization/rotation header).
    BlasHeader(u32),
    /// `(blas_base << 8) + ((tri_ptr >> 3) << 6) + (12 * vtx_idx)` (triangle vertex position).
    VertexDynamic,
}
