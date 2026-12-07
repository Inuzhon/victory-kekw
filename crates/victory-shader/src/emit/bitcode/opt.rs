//! Clean-up of a finished module before it is written: the lowering emits
//! one instruction after another as the console code names them, and
//! nothing stands between it and the driver's compiler. Every pass here is
//! exact: the module computes the same values and has the same effects for
//! every input.
//!
//! - [`DEAD`]: instructions without an effect whose result nothing reads
//!   are left out (the lowering computes every dword of every register a
//!   console instruction writes; a guarded write reads the register's old
//!   value whether anything reads the new one or not).
//! - [`FOLD`]: integer arithmetic on constants is done here, and identities
//!   (`x + 0`, `x & -1`, a select between a value and itself, a cast there
//!   and back, a join of one value) give their operand. Float arithmetic is
//!   left alone: `x + 0.0` and `x * 1.0` are not `x` for every `x`.
//! - [`REUSE`]: an instruction without an effect whose operands are those
//!   of an earlier one that every path to it has run gives that one's
//!   result (a descriptor handle made again in each block, an index clamped
//!   again, a register read as a float again).
//! - [`FACTS`]: in the blocks only one side of a branch leads to, the
//!   branch's condition is that side's constant, and so is what the
//!   condition was made of (both terms of an `and` that held, the opposite
//!   comparison). The lowering branches on a lane's condition and then
//!   guards each instruction behind the branch with the same condition.
//! - [`LOADS`]: within a block, a read of the same place as an earlier read
//!   gives that one's result while no aliasing store, atomic, barrier or other
//!   call with an effect stands between them (another thread's unsynchronised
//!   store may fall between any two reads or before both: the title's code
//!   cannot tell which). Pointer roots distinguish thread-private (`space 0`),
//!   shared (`space 3`), constant tables, and DXIL resource memory so
//!   non-aliasing writes preserve unrelated reads, forward thread-private
//!   stores to loads, reuse consecutive shared reads, and drop overwritten
//!   dead local/shared stores within a block.
//! - [`LICM`]: pure, non-trapping loop-invariant instructions are hoisted out
//!   of natural loops to their dominating preheader (splitting a conditional
//!   entry edge lazily when needed).
//! - [`BARRIERS`]: redundant `dx.op.barrier(mode)` calls within a block are
//!   dropped when an earlier barrier covers all of their mode bits — either
//!   immediately across pure ALU, or between consecutive non-escaping LDS
//!   (`space 3`) read phases bounded by a covering group+TGSM barrier before
//!   and either a covering barrier or shader return after, with no intervening
//!   stores, atomics, resource/lane calls, or control-flow edges.
//!
//! Which passes run is `emit::shader_opt()` (`VICTORY_SHADER_OPT`), part of
//! the translation and so of the shader cache's key.

use std::collections::HashMap;

use super::{
    Attr, Bin, Cast, Const, Func, MdDef, Module, Op, Term, Ty, TypeDef, V, for_each_operand, pred,
    successors,
};

/// Dead-code elimination.
pub const DEAD: u32 = 1;
/// Constants folded, identities and algebraic/bitwise/compare/select rules removed.
pub const FOLD: u32 = 2;
/// One instruction for one value.
pub const REUSE: u32 = 4;
/// What a branch taken says about its condition.
pub const FACTS: u32 = 8;
/// One read for one place within a block, thread-private store-to-load
/// forwarding, non-aliasing shared read reuse, and overwritten dead store elimination.
pub const LOADS: u32 = 16;
/// Not a pass over the module: the lowering of a first-lane read in a
/// wave64 program run as two host waves skips the exchange that asks which
/// half has a lane where every lane is in EXEC (`lower.rs`,
/// `v_readfirstlane_b32`).
pub const FIRST: u32 = 32;
/// Not a pass over the module either: the lowering reads the dwords of one
/// console load (`s_buffer_load_dwordx2` to `x16` from an SRV, a
/// `global_load_dwordx2` to `x4`) by one call for every four of them, not
/// by a call each (`lower.rs`, `raw_dwords`). The same bytes are read.
/// From fxceless/victory-fork c36971b2. On an RX 7900 XTX it is worth nothing:
/// the yard's frame replayed turn by turn, dispatches and draws 18.47 -> 18.45
/// ms (12 loops) and 18.23 -> 18.16 (5 loops): the driver joins the loads.
pub const WIDE: u32 = 64;
/// Pure loop-invariant code motion to dominating loop preheaders.
pub const LICM: u32 = 128;
/// Redundant adjacent and read-after-read `dx.op.barrier(mode)` elimination within a block.
pub const BARRIERS: u32 = 256;
/// The passes over the module.
pub const MODULE: u32 = DEAD | FOLD | REUSE | FACTS | LOADS | LICM | BARRIERS;
/// Every pass.
pub const ALL: u32 = MODULE | FIRST | WIDE;
/// The passes that run when nothing says which: every one but [`WIDE`],
/// which no card has shown a gain for yet (`VICTORY_SHADER_OPT=511` asks
/// for it).
pub const DEFAULT: u32 = ALL & !WIDE;

/// What the instructions a module writes use, of the features a shader
/// declares by flag (the validator's "flags must match usage").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    /// A wave or quad operation.
    pub wave_ops: bool,
    /// A rasterizer ordered view.
    pub rovs: bool,
    /// A 64-bit integer, as a result or an operand.
    pub int64: bool,
    /// A typed load of several components from a UAV.
    pub typed_uav_loads: bool,
    /// A handle from the view heap.
    pub heap_views: bool,
    /// A handle from the sampler heap.
    pub heap_samplers: bool,
    /// A 64-bit atomic.
    pub atomic64: bool,
    /// DXR 1.1 inline ray tracing (`RayQuery`, `VICTORY_HW_RT`).
    pub raytracing_tier_1_1: bool,
}

/// What makes two instructions without an effect the same value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Bin(u8, V, V),
    Cast(u8, Ty, V),
    Cmp(u8, V, V),
    Select(V, V, V),
    Extract(V, u32),
    Call(u32, Vec<V>),
    Gep(Ty, V, Vec<V>),
    Load(V),
}

/// The blocks reached from the entry, each after the blocks that dominate
/// it, and each block's children in the dominator tree.
struct Tree {
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
    /// Immediate dominator per block (`usize::MAX` if unreachable; `0` for entry).
    idom: Vec<usize>,
}

/// Whether block `a` dominates block `b` in the dominator tree `idom`.
fn dominates(idom: &[usize], a: usize, b: usize) -> bool {
    if a >= idom.len() || b >= idom.len() || idom[a] == usize::MAX || idom[b] == usize::MAX {
        return false;
    }
    let mut cur = b;
    loop {
        if cur == a {
            return true;
        }
        if cur == 0 {
            return false;
        }
        cur = idom[cur];
    }
}

/// The comparison that holds exactly when `p` does not (floats 0-15,
/// integers 32-41).
fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// Canonical `(pred, a, b)` for comparison equivalence: symmetric predicates
/// order operands `a <= b`, and greater-than predicates flip to less-than by
/// swapping `(a, b)`. Preserves IEEE-754 NaN semantics for every float
/// predicate (ordered stays ordered, unordered stays unordered).
fn canonical_cmp(p: u8, a: V, b: V) -> (u8, V, V) {
    match p {
        pred::EQ
        | pred::NE
        | pred::OEQ
        | pred::UEQ
        | pred::ONE
        | pred::UNE
        | pred::ORD
        | pred::UNO => {
            if b < a {
                (p, b, a)
            } else {
                (p, a, b)
            }
        }
        pred::IUGT => (pred::IULT, b, a),
        pred::IUGE => (pred::IULE, b, a),
        pred::SGT => (pred::SLT, b, a),
        pred::SGE => (pred::SLE, b, a),
        pred::OGT => (pred::OLT, b, a),
        pred::OGE => (pred::OLE, b, a),
        pred::UGT => (pred::ULT, b, a),
        pred::UGE => (pred::ULE, b, a),
        _ => (p, a, b),
    }
}

/// Memory domain for a pointer traced through GEP chains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PtrRoot {
    /// Immutable constant global (`init.is_some()`).
    ConstGlobal(u32),
    /// Non-escaping thread-private global (`space == 0`, `init.is_none()`).
    PrivateGlobal(u32),
    /// Non-escaping thread-group shared global (`space == 3`, LDS).
    SharedGlobal(u32),
    /// Escaped global or non-global pointer.
    Unknown,
}

/// Constant canonical scalar-leaf vs dynamic GEP path from a [`PtrRoot`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PtrPath {
    /// Canonical in-bounds root-to-scalar-leaf path with its exact leaf type.
    Const(Ty, Vec<u64>),
    Dynamic,
}

/// Fine-grained classification of `Effect::Writes` `dx.op.*` calls for
/// non-aliasing tracking and barrier elimination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteKind {
    /// Stage output sinks (`storeOutput*`, `emitIndices`, etc.): never alias
    /// buffers, textures, LDS, private memory, or wave lanes.
    OutputOnly,
    /// Resource buffer/texture stores and atomics: invalidate DXIL resource
    /// reads, never alias LDS, non-escaping private memory, or wave lanes.
    ResourceMemory,
    /// `dx.op.barrier`: synchronises shared/UAV memory according to mode bits;
    /// never aliases non-escaping thread-private memory.
    Barrier,
    /// `dx.op.discard` or any unrecognised side-effecting call.
    All,
}

fn write_kind(f: &Func) -> WriteKind {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    if name == "barrier" {
        WriteKind::Barrier
    } else if name.starts_with("storeOutput")
        || name.starts_with("storeVertexOutput")
        || name.starts_with("storePrimitiveOutput")
        || matches!(
            name,
            "emitIndices" | "setMeshOutputCounts" | "emitStream" | "cutStream"
        )
    {
        WriteKind::OutputOnly
    } else if name.starts_with("bufferStore")
        || name.starts_with("rawBufferStore")
        || name.starts_with("textureStore")
        || name.starts_with("atomicBinOp")
        || name.starts_with("atomicCompareExchange")
    {
        WriteKind::ResourceMemory
    } else {
        WriteKind::All
    }
}

/// Tracked values of non-escaping thread-private globals (`space == 0`).
#[derive(Default, Clone)]
struct PrivateVals {
    const_vals: HashMap<(u32, Vec<u64>), V>,
    dyn_vals: HashMap<(u32, V, Ty), V>,
}

/// Intra-block `dx.op.barrier` tracking for [`BARRIERS`]: eliminates both
/// immediately adjacent covered barriers and read-after-read barriers between
/// non-escaping LDS (`space == 3`) loads when bounded on the left by a covering
/// group+TGSM barrier (`mode & 9 == 9`) and on the right by either a covering
/// group+TGSM barrier or `Term::Ret` (when `mid_mode` has no UAV fence bits),
/// with no intervening stores, atomics, resource/wave calls, or branches.
#[derive(Default)]
struct BarrierState {
    /// Mode of the last barrier when no memory or lane op has run since it.
    adj: Option<u64>,
    rar: RarState,
}

#[derive(Default, Clone, Copy)]
enum RarState {
    #[default]
    None,
    /// Saw `B_anchor(anchor_mode)` with `(anchor_mode & 9) == 9`.
    AfterAnchor {
        anchor_mode: u64,
        saw_lds_load: bool,
    },
    /// Saw `B_anchor -> [>=1 LDS load] -> B_mid(mid_mode)` at `kept[mid_pos]`.
    AfterMid {
        anchor_mode: u64,
        mid_mode: u64,
        mid_pos: usize,
        saw_lds_load: bool,
    },
    /// Saw `B_anchor -> [>=1 LDS load] -> B_mid -> [>=1 LDS load]` where
    /// `(mid_mode & 1) != 0` and `mid_mode` has no UAV fence bits, followed
    /// only by non-atomic UAV or stage-output stores; drops `B_mid` if the
    /// block terminates in `Term::Ret`.
    TailBeforeRet {
        mid_pos: usize,
    },
}

impl BarrierState {
    fn reset(&mut self) {
        self.adj = None;
        self.rar = RarState::None;
    }

    fn on_load(&mut self, root: PtrRoot) {
        self.adj = None;
        match root {
            PtrRoot::ConstGlobal(_) | PtrRoot::PrivateGlobal(_) => {}
            PtrRoot::SharedGlobal(_) => match &mut self.rar {
                RarState::AfterAnchor { saw_lds_load, .. }
                | RarState::AfterMid { saw_lds_load, .. } => *saw_lds_load = true,
                RarState::TailBeforeRet { .. } | RarState::None => {}
            },
            PtrRoot::Unknown => self.rar = RarState::None,
        }
    }

    fn on_non_lds_sink_store(&mut self) {
        self.adj = None;
        self.rar = match self.rar {
            RarState::AfterMid {
                mid_mode,
                mid_pos,
                saw_lds_load: true,
                ..
            } if (mid_mode & 1) != 0 && mid_mode & !(1 | 8) == 0 => {
                RarState::TailBeforeRet { mid_pos }
            }
            RarState::TailBeforeRet { mid_pos } => RarState::TailBeforeRet { mid_pos },
            _ => RarState::None,
        };
    }
}

/// A natural loop detected via the dominator tree.
struct NaturalLoop {
    header: usize,
    in_loop: Vec<bool>,
    size: usize,
}

/// What holds in the block being walked: values that are a known bit there,
/// and comparisons (by their operands) with a known outcome.
#[derive(Default)]
struct Facts {
    bits: HashMap<V, bool>,
    compares: HashMap<(u8, V, V), bool>,
}

/// The facts a block added, to forget when its part of the tree is done.
#[derive(Default)]
struct Learned {
    bits: Vec<V>,
    compares: Vec<(u8, V, V)>,
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// What `v` stands for after the replacements so far.
fn resolve(repl: &[Option<V>], mut v: V) -> V {
    while let V::Inst(i) = v {
        match repl[i as usize] {
            Some(r) => v = r,
            None => break,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) | Op::VolatileLoad(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

/// What a call does besides returning its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing, and the result depends on the arguments alone for the whole
    /// run of the shader (arithmetic, handles, inputs, constant buffers,
    /// resource sizes).
    Pure,
    /// Nothing, but the result depends on memory a store may change
    /// (buffer and texture reads).
    Reads,
    /// Nothing, but the result depends on which lanes run the instruction
    /// (wave and quad operations).
    Lanes,
    /// Stores, atomics, barriers, outputs, discards: always kept.
    Writes,
}

pub(super) fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    match f.attr {
        Some(Attr::ReadNone) if name.starts_with("deriv") => Effect::Lanes,
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") || name.starts_with("quad") => {
            Effect::Lanes
        }
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have
        // none: they read the other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") || name.starts_with("deriv") => {
            Effect::Lanes
        }
        _ => Effect::Writes,
    }
}

impl Module {
    /// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
    pub(crate) fn optimise(&mut self, passes: u32) {
        if passes & (FOLD | REUSE | FACTS | LOADS | LICM | BARRIERS) != 0 {
            // Values merged in one round can make two joins the same in
            // the next (a loop's registers that only go round), a branch
            // that goes one way leaves blocks with one way in, and LICM
            // exposes hoisted pure values to REUSE/FOLD outside the loop.
            for _ in 0..4 {
                let mut changed = false;
                if passes & (FOLD | REUSE | FACTS | LOADS | BARRIERS) != 0 {
                    changed |= self.merge(passes);
                }
                if passes & FOLD != 0 {
                    changed |= self.simplify_guarded_uses();
                    changed |= self.prune();
                    if passes & DEAD != 0 {
                        // Drop dead ALU and unread phis first so dead diamonds
                        // become empty trampolines for `simplify_cfg`.
                        self.drop_dead_insts();
                    }
                    changed |= self.simplify_cfg();
                }
                if passes & LICM != 0 {
                    changed |= self.licm();
                }
                if !changed {
                    break;
                }
            }
        }
        if passes & DEAD != 0 {
            self.drop_dead();
        }
    }

    /// Per function: what a call of it does.
    pub(super) fn effects(&self) -> Vec<Effect> {
        self.funcs.iter().map(effect).collect()
    }

    /// The blocks reached from the entry.
    pub(super) fn reached(&self) -> Vec<bool> {
        let mut seen = vec![false; self.blocks.len()];
        if self.blocks.is_empty() {
            return seen;
        }
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }

    fn dominator_tree(&self) -> Tree {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        // Reverse postorder, as `write` lays the blocks out.
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let order = post;
        let mut number = vec![usize::MAX; n];
        for (k, &b) in order.iter().enumerate() {
            number[b] = k;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &order {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while number[x] > number[y] {
                            x = idom[x];
                        }
                        while number[y] > number[x] {
                            y = idom[y];
                        }
                    }
                    new = x;
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut children = vec![Vec::new(); n];
        for &b in &order[1..] {
            children[idom[b]].push(b);
        }
        Tree {
            order,
            children,
            preds,
            idom,
        }
    }

    /// Notes that `v` (an i1) is `holds` in the block being walked, and what
    /// follows from it for the values `v` was made of.
    fn learn(
        &self,
        repl: &[Option<V>],
        v: V,
        holds: bool,
        facts: &mut Facts,
        learned: &mut Learned,
        depth: u32,
    ) {
        let v = resolve(repl, v);
        let V::Inst(i) = v else { return };
        if facts.bits.contains_key(&v) {
            return;
        }
        facts.bits.insert(v, holds);
        learned.bits.push(v);
        if depth == 0 {
            return;
        }
        match self.insts[i as usize].op {
            // Both terms of an `and` that holds hold; neither of an `or`
            // that does not.
            Op::Bin(Bin::And, a, b) if holds => {
                self.learn(repl, a, true, facts, learned, depth - 1);
                self.learn(repl, b, true, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Or, a, b) if !holds => {
                self.learn(repl, a, false, facts, learned, depth - 1);
                self.learn(repl, b, false, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (a, b) = (resolve(repl, a), resolve(repl, b));
                let (x, k) = match (self.int_k(a), self.int_k(b)) {
                    (None, Some((1, k))) => (a, k),
                    (Some((1, k)), None) => (b, k),
                    _ => return,
                };
                self.learn(repl, x, holds != (k != 0), facts, learned, depth - 1);
            }
            // The comparison itself and its opposite, both canonicalised so
            // flipped operands (`b > a` vs `a < b`) hit the same entry.
            Op::Cmp(p, a, b) => {
                let (a, b) = (resolve(repl, a), resolve(repl, b));
                for (key, val) in [
                    (canonical_cmp(p, a, b), holds),
                    (canonical_cmp(opposite(p), a, b), !holds),
                ] {
                    if let std::collections::hash_map::Entry::Vacant(e) =
                        facts.compares.entry(key)
                    {
                        e.insert(val);
                        learned.compares.push(key);
                    }
                }
            }
            _ => {}
        }
    }

    fn int_bits(&self, ty: Ty) -> Option<u32> {
        match self.types.get(ty.0 as usize)? {
            TypeDef::Int(bits) => Some(*bits),
            _ => None,
        }
    }

    /// An integer constant's width and value (the bits of that width).
    pub(crate) fn int_k(&self, v: V) -> Option<(u32, u64)> {
        let V::Const(i) = v else { return None };
        let (ty, Const::Int(x)) = self.consts.get(i as usize)? else {
            return None;
        };
        let bits = self.int_bits(*ty)?;
        Some((bits, *x as u64 & mask(bits)))
    }

    /// The bits of a 32-bit float that is a constant, given as one or as a
    /// cast of an integer constant.
    pub(crate) fn float_k(&self, v: V) -> Option<f32> {
        let (v, cast) = match v {
            V::Inst(i) => match self.insts.get(i as usize)?.op {
                Op::Cast(Cast::Bitcast, x) => (x, true),
                _ => return None,
            },
            _ => (v, false),
        };
        let V::Const(i) = v else { return None };
        match &self.consts.get(i as usize)?.1 {
            Const::Float(bits) if !cast => Some(f32::from_bits(*bits)),
            Const::Int(_) if cast => {
                let (bits, x) = self.int_k(v)?;
                (bits == 32).then_some(f32::from_bits(x as u32))
            }
            _ => None,
        }
    }

    /// For a float that is a number and not an infinity whatever the program
    /// reads: a power of two its magnitude does not pass.
    pub(crate) fn bounded(&self, v: V, depth: u32) -> Option<f32> {
        if let Some(k) = self.float_k(v) {
            return k.is_finite().then(|| k.abs().max(1e-30).log2().ceil());
        }
        let V::Inst(i) = v else { return None };
        let depth = depth.checked_sub(1)?;
        let of = |v: V| self.bounded(v, depth);
        // (A power that overflows, or might with rounding, is no bound.)
        let held = |b: f32| (b < 126.0).then_some(b);
        match &self.insts[i as usize].op {
            Op::Cast(Cast::UiToFp | Cast::SiToFp, _) => Some(32.0),
            Op::Cast(Cast::Bitcast, x) => match *x {
                V::Inst(j) => match self.insts[j as usize].op {
                    Op::Cast(Cast::Bitcast, y) if self.type_of(y) == self.type_of(v) => of(y),
                    _ => None,
                },
                _ => None,
            },
            Op::Bin(Bin::Mul, a, b) => held(of(*a)? + of(*b)?),
            Op::Bin(Bin::Add | Bin::Sub, a, b) => held(of(*a)?.max(of(*b)?) + 1.0),
            Op::Select(_, a, b) => Some(of(*a)?.max(of(*b)?)),
            Op::Call(_, args) => {
                let (_, code) = self.int_k(*args.first()?)?;
                match (code, &args[1..]) {
                    // Saturated, a fraction, a cosine or sine (of a number).
                    (7, [_]) => Some(0.0),
                    (6, [x]) => of(*x),
                    (22 | 12 | 13, [x]) => of(*x).map(|_| 0.0),
                    (26..=29, [x]) => held(of(*x)? + 1.0),
                    // Of two numbers; or one of them the other way round: the
                    // minimum (36) of a constant and a maximum of another.
                    (35 | 36, [a, b]) => match (of(*a), of(*b)) {
                        (Some(x), Some(y)) => Some(x.max(y)),
                        _ => {
                            let other = if code == 35 { 36 } else { 35 };
                            let (inner, k) = if self.float_k(*b).is_some() { (*a, *b) } else { (*b, *a) };
                            let k = self.float_k(k).and_then(|_| of(k))?;
                            let V::Inst(j) = inner else { return None };
                            let Op::Call(_, inner) = &self.insts[j as usize].op else { return None };
                            let (_, code) = self.int_k(*inner.first()?)?;
                            let low = inner[1..].iter().find(|x| self.float_k(**x).is_some())?;
                            (code == other).then_some(())?;
                            Some(k.max(of(*low)?))
                        }
                    },
                    (46, [a, b, c]) => held((of(*a)? + of(*b)?).max(of(*c)?) + 1.0),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The constant `x` of the integer type `ty`, kept sign-extended as
    /// [`Module::i32`] and [`Module::bool`] keep theirs.
    fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
        self.int_const(ty, signed(bits, x & mask(bits)))
    }

    /// If `v` is `xor(x, true)` or `xor(true, x)` on `i1`, returns `Some(x)`.
    fn is_bool_not(&self, v: V) -> Option<V> {
        let V::Inst(j) = v else { return None };
        let inst = &self.insts[j as usize];
        if self.int_bits(inst.ty) != Some(1) {
            return None;
        }
        let Op::Bin(Bin::Xor, a, b) = inst.op else {
            return None;
        };
        match (self.int_k(a), self.int_k(b)) {
            (None, Some((1, 1))) => Some(a),
            (Some((1, 1)), None) => Some(b),
            _ => None,
        }
    }

    /// Simplifies `xor(x, true)` for an `i1` instruction `i`: returns a direct
    /// replacement value when possible, or rewrites `self.insts[i].op` in place
    /// to an inverted comparison or `xor(x, true)`.
    fn negate_bool_in_place(&mut self, i: u32, x: V, changed: &mut bool) -> Option<V> {
        if let Some((1, k)) = self.int_k(x) {
            return Some(self.bool(k == 0));
        }
        if let Some(orig) = self.is_bool_not(x) {
            return Some(orig);
        }
        if let V::Inst(j) = x
            && let Op::Cmp(p, a, b) = self.insts[j as usize].op
            && (p <= pred::TRUE || (pred::EQ..=pred::SLE).contains(&p))
        {
            let opp = opposite(p);
            if opp == pred::FALSE {
                return Some(self.bool(false));
            }
            if opp == pred::TRUE {
                return Some(self.bool(true));
            }
            // Never emit `fcmp one` (`pred::ONE`): the AMD D3D12 driver
            // treats it as `une`.
            if opp != pred::ONE {
                self.insts[i as usize].op = Op::Cmp(opp, a, b);
                *changed = true;
                return None;
            }
        }
        let yes = self.bool(true);
        let already = matches!(
            self.insts[i as usize].op,
            Op::Bin(Bin::Xor, a, b) if (a == x && b == yes) || (a == yes && b == x)
        );
        if !already {
            self.insts[i as usize].op = Op::Bin(Bin::Xor, x, yes);
            *changed = true;
        }
        None
    }

    /// If `v` is an integer instruction of form `(x op c)` (with either operand
    /// order for commutative `op`), returns `Some((x, c))`.
    fn bin_with_const(&self, v: V, want: Bin) -> Option<(V, u64)> {
        let V::Inst(j) = v else { return None };
        let Op::Bin(op, a, b) = self.insts[j as usize].op else {
            return None;
        };
        if op != want {
            return None;
        }
        match (self.int_k(a), self.int_k(b)) {
            (None, Some((_, k))) => Some((a, k)),
            (Some((_, k)), None)
                if matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor) =>
            {
                Some((b, k))
            }
            _ => None,
        }
    }

    /// If `v` is a two-valued integer driven by an `i1` condition `c`, returns
    /// `(c, value_when_true, value_when_false)` masked to `bits`.
    fn two_valued_int(&self, v: V, bits: u32) -> Option<(V, u64, u64)> {
        if bits == 1 && self.int_k(v).is_none() {
            return Some((v, 1, 0));
        }
        let V::Inst(j) = v else { return None };
        match self.insts[j as usize].op {
            Op::Select(c, t, f) => {
                let (_, k1) = self.int_k(t)?;
                let (_, k2) = self.int_k(f)?;
                Some((c, k1, k2))
            }
            Op::Cast(Cast::ZExt, b) if self.int_bits(self.type_of(b)) == Some(1) => {
                Some((b, 1, 0))
            }
            Op::Cast(Cast::SExt, b) if self.int_bits(self.type_of(b)) == Some(1) => {
                Some((b, mask(bits), 0))
            }
            _ => None,
        }
    }

    fn is_complement(&self, a: V, b: V, bits: u32, all: u64) -> bool {
        if self
            .bin_with_const(a, Bin::Xor)
            .is_some_and(|(x, c)| x == b && c == all)
            || self
                .bin_with_const(b, Bin::Xor)
                .is_some_and(|(x, c)| x == a && c == all)
        {
            return true;
        }
        if bits == 1
            && let (V::Inst(ia), V::Inst(ib)) = (a, b)
            && let (&Op::Cmp(pa, xa, ya), &Op::Cmp(pb, xb, yb)) =
                (&self.insts[ia as usize].op, &self.insts[ib as usize].op)
            && (pa <= pred::TRUE || (pred::EQ..=pred::SLE).contains(&pa))
            && (pb <= pred::TRUE || (pred::EQ..=pred::SLE).contains(&pb))
            && xa == xb
            && ya == yb
            && opposite(pa) == pb
        {
            return true;
        }
        false
    }

    /// The value instruction `i` is known to have without it, if any: a
    /// constant or an earlier value. May instead give `i` simpler operands
    /// (`changed` says so).
    fn simplify(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        let ty = self.insts[i as usize].ty;
        match self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                // Floats: `x + 0.0`, `x * 1.0` and the like are not `x` for
                // every `x` (a negative zero, a signalling NaN).
                let bits = self.int_bits(ty)?;
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                let all = mask(bits);
                if let (Some(x), Some(y)) = (ka, kb) {
                    // A shift by the width or more and a division by zero
                    // (or signed MIN / -1) have no defined result: left as they are.
                    let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                    let r = match op {
                        Bin::Add => x.wrapping_add(y),
                        Bin::Sub => x.wrapping_sub(y),
                        Bin::Mul => x.wrapping_mul(y),
                        Bin::And => x & y,
                        Bin::Or => x | y,
                        Bin::Xor => x ^ y,
                        Bin::Shl => x << amount?,
                        Bin::LShr => x >> amount?,
                        Bin::AShr => (signed(bits, x) >> amount?) as u64,
                        Bin::UDiv if y != 0 => x / y,
                        Bin::SDiv
                            if y != 0
                                && !(signed(bits, y) == -1 && x == (1u64 << (bits - 1))) =>
                        {
                            (signed(bits, x) / signed(bits, y)) as u64
                        }
                        Bin::URem if y != 0 => x % y,
                        _ => return None,
                    };
                    return Some(self.k(ty, bits, r));
                }
                // Direct single-instruction identities.
                match (op, ka, kb) {
                    (
                        Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                        _,
                        Some(0),
                    ) => return Some(a),
                    (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => return Some(b),
                    (Bin::Mul | Bin::UDiv, _, Some(1)) => return Some(a),
                    (Bin::SDiv, _, Some(1)) if bits > 1 => return Some(a),
                    (Bin::Mul, Some(1), _) => return Some(b),
                    (Bin::Mul | Bin::And, _, Some(0)) => return Some(b),
                    (Bin::Mul | Bin::And, Some(0), _) => return Some(a),
                    (Bin::URem, _, Some(1)) => return Some(self.k(ty, bits, 0)),
                    (Bin::And, _, Some(m)) if m == all => return Some(a),
                    (Bin::And, Some(m), _) if m == all => return Some(b),
                    (Bin::Or, _, Some(m)) if m == all => return Some(b),
                    (Bin::Or, Some(m), _) if m == all => return Some(a),
                    (Bin::And | Bin::Or, _, _) if a == b => return Some(a),
                    (Bin::Sub | Bin::Xor, _, _) if a == b => return Some(self.k(ty, bits, 0)),
                    _ => {}
                }
                // Algebraic, bitwise, shift-mask, and power-of-two strength reduction.
                match op {
                    Bin::Xor => {
                        if bits == 1 {
                            match (ka, kb) {
                                (None, Some(1)) => return self.negate_bool_in_place(i, a, changed),
                                (Some(1), None) => return self.negate_bool_in_place(i, b, changed),
                                _ => {}
                            }
                        }
                        let const_pair = match (ka, kb) {
                            (None, Some(c2)) => Some((a, c2)),
                            (Some(c2), None) => Some((b, c2)),
                            _ => None,
                        };
                        if let Some((other, c2)) = const_pair
                            && let Some((x, c1)) = self.bin_with_const(other, Bin::Xor)
                        {
                            let c = (c1 ^ c2) & all;
                            if c == 0 {
                                return Some(x);
                            }
                            let ck = self.k(ty, bits, c);
                            self.insts[i as usize].op = Op::Bin(Bin::Xor, x, ck);
                            *changed = true;
                            return None;
                        }
                        // `(x ^ y) ^ y => x` and symmetric forms.
                        if let V::Inst(j) = a
                            && let Op::Bin(Bin::Xor, x, y) = self.insts[j as usize].op
                        {
                            if y == b {
                                return Some(x);
                            }
                            if x == b {
                                return Some(y);
                            }
                        }
                        if let V::Inst(j) = b
                            && let Op::Bin(Bin::Xor, x, y) = self.insts[j as usize].op
                        {
                            if y == a {
                                return Some(x);
                            }
                            if x == a {
                                return Some(y);
                            }
                        }
                        None
                    }
                    Bin::Add => {
                        let const_pair = match (ka, kb) {
                            (None, Some(c2)) => Some((a, c2)),
                            (Some(c2), None) => Some((b, c2)),
                            _ => None,
                        };
                        if let Some((other, c2)) = const_pair {
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::Add) {
                                let c = c1.wrapping_add(c2) & all;
                                if c == 0 {
                                    return Some(x);
                                }
                                let ck = self.k(ty, bits, c);
                                self.insts[i as usize].op = Op::Bin(Bin::Add, x, ck);
                                *changed = true;
                                return None;
                            }
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::Sub) {
                                let d = c2.wrapping_sub(c1) & all;
                                if d == 0 {
                                    return Some(x);
                                }
                                let dk = self.k(ty, bits, d);
                                self.insts[i as usize].op = Op::Bin(Bin::Add, x, dk);
                                *changed = true;
                                return None;
                            }
                        }
                        // `(x - y) + y => x` and `y + (x - y) => x`.
                        if let V::Inst(j) = a
                            && let Op::Bin(Bin::Sub, x, y) = self.insts[j as usize].op
                            && y == b
                        {
                            return Some(x);
                        }
                        if let V::Inst(j) = b
                            && let Op::Bin(Bin::Sub, x, y) = self.insts[j as usize].op
                            && y == a
                        {
                            return Some(x);
                        }
                        None
                    }
                    Bin::Sub => {
                        if let Some(c2) = kb {
                            if let Some((x, c1)) = self.bin_with_const(a, Bin::Sub) {
                                let c = c1.wrapping_add(c2) & all;
                                if c == 0 {
                                    return Some(x);
                                }
                                let ck = self.k(ty, bits, c);
                                self.insts[i as usize].op = Op::Bin(Bin::Sub, x, ck);
                                *changed = true;
                                return None;
                            }
                            if let Some((x, c1)) = self.bin_with_const(a, Bin::Add) {
                                let d = c1.wrapping_sub(c2) & all;
                                if d == 0 {
                                    return Some(x);
                                }
                                let dk = self.k(ty, bits, d);
                                self.insts[i as usize].op = Op::Bin(Bin::Add, x, dk);
                                *changed = true;
                                return None;
                            }
                        }
                        // `(x + y) - y => x` and `(y + x) - y => x`.
                        if let V::Inst(j) = a
                            && let Op::Bin(Bin::Add, x, y) = self.insts[j as usize].op
                        {
                            if y == b {
                                return Some(x);
                            }
                            if x == b {
                                return Some(y);
                            }
                        }
                        None
                    }
                    Bin::And => {
                        if self.is_complement(a, b, bits, all) {
                            return Some(self.k(ty, bits, 0));
                        }
                        if let V::Inst(j) = a
                            && let Op::Bin(Bin::Or, x, y) = self.insts[j as usize].op
                            && (x == b || y == b)
                        {
                            return Some(b);
                        }
                        if let V::Inst(j) = b
                            && let Op::Bin(Bin::Or, x, y) = self.insts[j as usize].op
                            && (x == a || y == a)
                        {
                            return Some(a);
                        }
                        let const_pair = match (ka, kb) {
                            (None, Some(c2)) => Some((a, c2)),
                            (Some(c2), None) => Some((b, c2)),
                            _ => None,
                        };
                        if let Some((other, c2)) = const_pair {
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::And) {
                                let c = c1 & c2;
                                if c == 0 {
                                    return Some(self.k(ty, bits, 0));
                                }
                                if c == c1 {
                                    return Some(other);
                                }
                                let ck = self.k(ty, bits, c);
                                self.insts[i as usize].op = Op::Bin(Bin::And, x, ck);
                                *changed = true;
                                return None;
                            }
                            if let Some((_, s)) = self.bin_with_const(other, Bin::Shl)
                                && s > 0
                                && s < u64::from(bits)
                            {
                                let valid = (all << s) & all;
                                if c2 & valid == 0 {
                                    return Some(self.k(ty, bits, 0));
                                }
                                if c2 & valid == valid {
                                    return Some(other);
                                }
                            }
                            if let Some((_, s)) = self.bin_with_const(other, Bin::LShr)
                                && s > 0
                                && s < u64::from(bits)
                            {
                                let valid = all >> s;
                                if c2 & valid == 0 {
                                    return Some(self.k(ty, bits, 0));
                                }
                                if c2 & valid == valid {
                                    return Some(other);
                                }
                            }
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::Or) {
                                if c1 & c2 == c2 {
                                    return Some(self.k(ty, bits, c2));
                                }
                                if c1 & c2 == 0 {
                                    let ck = self.k(ty, bits, c2);
                                    self.insts[i as usize].op = Op::Bin(Bin::And, x, ck);
                                    *changed = true;
                                    return None;
                                }
                            }
                            // `and(zext i1 b, c)` is `zext i1 b` when bit 0 is set, else 0.
                            if let V::Inst(z) = other
                                && let Op::Cast(Cast::ZExt, src) = self.insts[z as usize].op
                                && self.int_bits(self.type_of(src)) == Some(1)
                            {
                                return Some(if c2 & 1 != 0 {
                                    other
                                } else {
                                    self.k(ty, bits, 0)
                                });
                            }
                        }
                        None
                    }
                    Bin::Or => {
                        if self.is_complement(a, b, bits, all) {
                            return Some(self.k(ty, bits, all));
                        }
                        if let V::Inst(j) = a
                            && let Op::Bin(Bin::And, x, y) = self.insts[j as usize].op
                            && (x == b || y == b)
                        {
                            return Some(b);
                        }
                        if let V::Inst(j) = b
                            && let Op::Bin(Bin::And, x, y) = self.insts[j as usize].op
                            && (x == a || y == a)
                        {
                            return Some(a);
                        }
                        let const_pair = match (ka, kb) {
                            (None, Some(c2)) => Some((a, c2)),
                            (Some(c2), None) => Some((b, c2)),
                            _ => None,
                        };
                        if let Some((other, c2)) = const_pair {
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::Or) {
                                let c = (c1 | c2) & all;
                                if c == all {
                                    return Some(self.k(ty, bits, all));
                                }
                                if c == c1 {
                                    return Some(other);
                                }
                                let ck = self.k(ty, bits, c);
                                self.insts[i as usize].op = Op::Bin(Bin::Or, x, ck);
                                *changed = true;
                                return None;
                            }
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::And)
                                && (c1 | c2) & all == all
                            {
                                let ck = self.k(ty, bits, c2);
                                self.insts[i as usize].op = Op::Bin(Bin::Or, x, ck);
                                *changed = true;
                                return None;
                            }
                        }
                        None
                    }
                    Bin::Shl | Bin::LShr | Bin::AShr => {
                        if let Some(c2) = kb
                            && c2 < u64::from(bits)
                        {
                            if let Some((x, c1)) = self.bin_with_const(a, op)
                                && c1 < u64::from(bits)
                                && let Some(sum) = c1.checked_add(c2)
                            {
                                if sum < u64::from(bits) {
                                    let sk = self.k(ty, bits, sum);
                                    self.insts[i as usize].op = Op::Bin(op, x, sk);
                                    *changed = true;
                                    return None;
                                }
                                if matches!(op, Bin::Shl | Bin::LShr) {
                                    return Some(self.k(ty, bits, 0));
                                }
                                let max_s = u64::from(bits - 1);
                                if c1 == max_s {
                                    return Some(a);
                                }
                                let sk = self.k(ty, bits, max_s);
                                self.insts[i as usize].op = Op::Bin(Bin::AShr, x, sk);
                                *changed = true;
                                return None;
                            }
                            if c2 > 0
                                && matches!(op, Bin::Shl | Bin::LShr)
                                && let Some((x, m)) = self.bin_with_const(a, Bin::And)
                            {
                                let (kept, valid) = if op == Bin::Shl {
                                    ((m << c2) & all, (all << c2) & all)
                                } else {
                                    (m >> c2, all >> c2)
                                };
                                if kept == 0 {
                                    return Some(self.k(ty, bits, 0));
                                }
                                if kept == valid {
                                    self.insts[i as usize].op = Op::Bin(op, x, b);
                                    *changed = true;
                                    return None;
                                }
                            }
                        }
                        None
                    }
                    Bin::Mul => {
                        let const_pair = match (ka, kb) {
                            (None, Some(c)) => Some((a, c)),
                            (Some(c), None) => Some((b, c)),
                            _ => None,
                        };
                        if let Some((other, c2)) = const_pair {
                            let folded = if let Some((x, c1)) = self.bin_with_const(other, Bin::Mul)
                            {
                                Some((x, c1.wrapping_mul(c2) & all))
                            } else if let Some((x, s)) = self.bin_with_const(other, Bin::Shl)
                                && s > 0
                                && s < u64::from(bits)
                            {
                                Some((x, (c2 << s) & all))
                            } else {
                                None
                            };
                            if let Some((x, c)) = folded {
                                if c == 0 {
                                    return Some(self.k(ty, bits, 0));
                                }
                                if c == 1 {
                                    return Some(x);
                                }
                                if c.is_power_of_two() {
                                    let sh = self.k(ty, bits, u64::from(c.trailing_zeros()));
                                    self.insts[i as usize].op = Op::Bin(Bin::Shl, x, sh);
                                } else {
                                    let ck = self.k(ty, bits, c);
                                    self.insts[i as usize].op = Op::Bin(Bin::Mul, x, ck);
                                }
                                *changed = true;
                                return None;
                            }
                            if c2 > 1 && c2.is_power_of_two() {
                                let sh = self.k(ty, bits, u64::from(c2.trailing_zeros()));
                                self.insts[i as usize].op = Op::Bin(Bin::Shl, other, sh);
                                *changed = true;
                            }
                        }
                        None
                    }
                    Bin::UDiv => {
                        if let Some(c) = kb
                            && c > 1
                            && c.is_power_of_two()
                        {
                            let sh = self.k(ty, bits, u64::from(c.trailing_zeros()));
                            self.insts[i as usize].op = Op::Bin(Bin::LShr, a, sh);
                            *changed = true;
                        }
                        None
                    }
                    Bin::URem => {
                        if let Some(c) = kb
                            && c > 1
                            && c.is_power_of_two()
                        {
                            let m = self.k(ty, bits, c - 1);
                            self.insts[i as usize].op = Op::Bin(Bin::And, a, m);
                            *changed = true;
                        }
                        None
                    }
                    _ => None,
                }
            }
            Op::Cmp(p, a, b) if p <= pred::TRUE => {
                if p == pred::FALSE {
                    return Some(self.bool(false));
                }
                if p == pred::TRUE {
                    return Some(self.bool(true));
                }
                // Two float constants compare one way (`v_mul_legacy` asks
                // whether its constant factor is zero).
                let (V::Const(x), V::Const(y)) = (a, b) else {
                    return None;
                };
                let (Const::Float(x), Const::Float(y)) =
                    (&self.consts[x as usize].1, &self.consts[y as usize].1)
                else {
                    return None;
                };
                let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
                let unordered = x.is_nan() || y.is_nan();
                // Bits 0-2 of a predicate: equal, greater, less; bit 3:
                // or unordered.
                let holds = if unordered {
                    p & 8 != 0
                } else {
                    (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
                };
                Some(self.bool(holds))
            }
            Op::Cmp(p, a, b) => {
                if !(pred::EQ..=pred::SLE).contains(&p) {
                    return None;
                }
                let holds = |x: u64, y: u64, bits: u32| {
                    let (sx, sy) = (signed(bits, x), signed(bits, y));
                    match p {
                        pred::EQ => x == y,
                        pred::NE => x != y,
                        pred::IUGT => x > y,
                        pred::IUGE => x >= y,
                        pred::IULT => x < y,
                        pred::IULE => x <= y,
                        pred::SGT => sx > sy,
                        pred::SGE => sx >= sy,
                        pred::SLT => sx < sy,
                        _ => sx <= sy,
                    }
                };
                if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                    return Some(self.bool(holds(x, y, bits)));
                }
                if a == b {
                    return Some(self.bool(holds(0, 0, 32)));
                }
                // Comparing `select(c, k1, k2)`, `zext i1 c`, `sext i1 c`, or
                // `i1` against an integer constant reduces directly to a
                // constant, `c`, or `!c`.
                let reduced = if let Some((bits, k)) = self.int_k(b)
                    && let Some((c, k1, k2)) = self.two_valued_int(a, bits)
                {
                    Some((c, holds(k1, k, bits), holds(k2, k, bits)))
                } else if let Some((bits, k)) = self.int_k(a)
                    && let Some((c, k1, k2)) = self.two_valued_int(b, bits)
                {
                    Some((c, holds(k, k1, bits), holds(k, k2, bits)))
                } else {
                    None
                };
                if let Some((c, wt, wf)) = reduced {
                    return match (wt, wf) {
                        (true, true) => Some(self.bool(true)),
                        (false, false) => Some(self.bool(false)),
                        (true, false) => Some(c),
                        (false, true) => self.negate_bool_in_place(i, c, changed),
                    };
                }
                None
            }
            Op::Select(mut c, mut t, mut f) => {
                let mut inner = false;
                while let Some(not_c) = self.is_bool_not(c) {
                    c = not_c;
                    std::mem::swap(&mut t, &mut f);
                    inner = true;
                }
                if let Some((_, c)) = self.int_k(c) {
                    return Some(if c != 0 { t } else { f });
                }
                // Under the same condition an inner select is one of its
                // operands (two guarded writes of one register in a row).
                while let V::Inst(x) = t
                    && let Op::Select(c2, t2, _) = self.insts[x as usize].op
                    && c2 == c
                {
                    (t, inner) = (t2, true);
                }
                while let V::Inst(x) = f
                    && let Op::Select(c2, _, f2) = self.insts[x as usize].op
                    && c2 == c
                {
                    (f, inner) = (f2, true);
                }
                if t == f {
                    return Some(t);
                }
                if self.int_bits(ty) == Some(1) {
                    let (kt, kf) = (self.int_k(t).map(|k| k.1), self.int_k(f).map(|k| k.1));
                    match (kt, kf) {
                        (Some(1), Some(0)) => return Some(c),
                        (Some(0), Some(1)) => return self.negate_bool_in_place(i, c, changed),
                        (Some(1), _) => {
                            if f == c {
                                return Some(c);
                            }
                            self.insts[i as usize].op = Op::Bin(Bin::Or, c, f);
                            *changed = true;
                            return None;
                        }
                        (_, Some(0)) => {
                            if t == c {
                                return Some(c);
                            }
                            self.insts[i as usize].op = Op::Bin(Bin::And, c, t);
                            *changed = true;
                            return None;
                        }
                        _ => {}
                    }
                    if t == c {
                        self.insts[i as usize].op = Op::Bin(Bin::Or, c, f);
                        *changed = true;
                        return None;
                    }
                    if f == c {
                        self.insts[i as usize].op = Op::Bin(Bin::And, c, t);
                        *changed = true;
                        return None;
                    }
                }
                if inner {
                    self.insts[i as usize].op = Op::Select(c, t, f);
                    *changed = true;
                }
                None
            }
            Op::Cast(op, x) => {
                let from = self.type_of(x);
                let through = match x {
                    V::Inst(y) => match self.insts[y as usize].op {
                        Op::Cast(op2, z) => Some((op2, z)),
                        _ => None,
                    },
                    _ => None,
                };
                match op {
                    Cast::Bitcast => {
                        if from == ty {
                            return Some(x);
                        }
                        // There and back: the bits are the same.
                        if let Some((Cast::Bitcast, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        if let V::Inst(s) = x
                            && let Op::Select(c, a, b) = self.insts[s as usize].op
                            && let Some(a2) = self.free_bitcast(a, from, ty)
                            && let Some(b2) = self.free_bitcast(b, from, ty)
                        {
                            self.insts[i as usize].op = Op::Select(c, a2, b2);
                            *changed = true;
                            return None;
                        }
                        self.const_bitcast(x, from, ty)
                    }
                    Cast::ZExt | Cast::SExt | Cast::Trunc => {
                        let to = self.int_bits(ty)?;
                        if let Some((bits, k)) = self.int_k(x) {
                            let k = if op == Cast::SExt {
                                signed(bits, k) as u64
                            } else {
                                k
                            };
                            return Some(self.k(ty, to, k));
                        }
                        // Widened and narrowed again.
                        if op == Cast::Trunc
                            && let Some((Cast::ZExt | Cast::SExt, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        None
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Constant bitcast `from -> to` without emitting an instruction.
    fn const_bitcast(&mut self, v: V, from: Ty, to: Ty) -> Option<V> {
        let V::Const(c) = v else { return None };
        let to_float = matches!(self.types[to.0 as usize], TypeDef::Float);
        match self.consts[c as usize].1 {
            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                Some(self.f32(bits as u32))
            }
            Const::Float(bits) if self.int_bits(to) == Some(32) => {
                Some(self.int_const(to, i64::from(bits as i32)))
            }
            Const::Undef => Some(self.undef(to)),
            _ => None,
        }
    }

    /// Reinterprets `v` (`from -> to`) for free when `v` is an inverse bitcast
    /// from `to` or a bitcastable constant.
    fn free_bitcast(&mut self, v: V, from: Ty, to: Ty) -> Option<V> {
        if let V::Inst(j) = v
            && let Op::Cast(Cast::Bitcast, z) = self.insts[j as usize].op
            && self.type_of(z) == to
        {
            return Some(z);
        }
        self.const_bitcast(v, from, to)
    }

    /// Whether `ty` is an indivisible scalar leaf (never a struct/array aggregate).
    fn is_scalar_ty(&self, ty: Ty) -> bool {
        matches!(
            self.types[ty.0 as usize],
            TypeDef::Int(_) | TypeDef::Float | TypeDef::Double | TypeDef::Ptr(..)
        )
    }

    /// Traces pointer `v` through arbitrarily deep GEP chains to its root
    /// global and canonical, provably in-bounds, non-overlapping scalar-leaf
    /// path (or [`PtrPath::Dynamic`] for any dynamic, out-of-bounds, negative,
    /// aggregate, or non-canonical pointer).
    fn trace_ptr(&self, mut v: V, escaped: &[bool]) -> (PtrRoot, PtrPath) {
        let mut hops: Vec<(Ty, Ty, Vec<V>)> = Vec::new();
        for _ in 0..=self.insts.len() {
            match v {
                V::Global(g) => {
                    let global = &self.globals[g as usize];
                    let root = if global.init.is_some() {
                        PtrRoot::ConstGlobal(g)
                    } else if escaped.get(g as usize).copied().unwrap_or(true) {
                        PtrRoot::Unknown
                    } else if global.space == 0 {
                        PtrRoot::PrivateGlobal(g)
                    } else if global.space == 3 {
                        PtrRoot::SharedGlobal(g)
                    } else {
                        PtrRoot::Unknown
                    };
                    let mut cur_ty = global.ty;
                    let g_space = global.space;
                    let mut path: Vec<u64> = Vec::new();
                    let mut parent_array_len: Option<u32> = None;
                    for (gep_ty, res_ty, idx) in hops.into_iter().rev() {
                        if gep_ty != cur_ty || idx.is_empty() {
                            return (root, PtrPath::Dynamic);
                        }
                        let mut consts = Vec::with_capacity(idx.len());
                        for ix in idx {
                            let Some((bits, k)) = self.int_k(ix) else {
                                return (root, PtrPath::Dynamic);
                            };
                            if bits == 0 {
                                return (root, PtrPath::Dynamic);
                            }
                            consts.push(signed(bits, k));
                        }
                        let s0 = consts[0];
                        if s0 != 0 {
                            let (Some(len), Some(last)) = (parent_array_len, path.last_mut())
                            else {
                                return (root, PtrPath::Dynamic);
                            };
                            let next = i128::from(*last) + i128::from(s0);
                            if next < 0 || next >= i128::from(len) {
                                return (root, PtrPath::Dynamic);
                            }
                            *last = next as u64;
                        }
                        for &s in &consts[1..] {
                            if s < 0 {
                                return (root, PtrPath::Dynamic);
                            }
                            match &self.types[cur_ty.0 as usize] {
                                TypeDef::Array(len, elem) if (s as u64) < u64::from(*len) => {
                                    path.push(s as u64);
                                    parent_array_len = Some(*len);
                                    cur_ty = *elem;
                                }
                                TypeDef::Struct(_, fields) if (s as u64) < fields.len() as u64 => {
                                    path.push(s as u64);
                                    parent_array_len = None;
                                    cur_ty = fields[s as usize];
                                }
                                _ => return (root, PtrPath::Dynamic),
                            }
                        }
                        if !matches!(
                            self.types[res_ty.0 as usize],
                            TypeDef::Ptr(pt, sp) if pt == cur_ty && sp == g_space
                        ) {
                            return (root, PtrPath::Dynamic);
                        }
                    }
                    if !self.is_scalar_ty(cur_ty) {
                        return (root, PtrPath::Dynamic);
                    }
                    return (root, PtrPath::Const(cur_ty, path));
                }
                V::Inst(id) => {
                    let inst = &self.insts[id as usize];
                    let Op::Gep(gep_ty, base, idx) = &inst.op else {
                        return (PtrRoot::Unknown, PtrPath::Dynamic);
                    };
                    hops.push((*gep_ty, inst.ty, idx.clone()));
                    v = *base;
                }
                _ => return (PtrRoot::Unknown, PtrPath::Dynamic),
            }
        }
        (PtrRoot::Unknown, PtrPath::Dynamic)
    }

    /// Per global: whether its address (or any GEP derived from it) escapes
    /// beyond direct `Gep`/`Load`/`Store`/`AtomicRmw`/`CmpXchg` pointer slots.
    fn escaped_globals(&self, order: &[usize]) -> Vec<bool> {
        let mut escaped = vec![false; self.globals.len()];
        if escaped.is_empty() {
            return escaped;
        }
        let mut gep_root: Vec<Option<u32>> = vec![None; self.insts.len()];
        let root_of = |gep_root: &[Option<u32>], v: V| match v {
            V::Global(g) => Some(g),
            V::Inst(i) => gep_root[i as usize],
            _ => None,
        };
        // Collect GEP roots in RPO order (bases dominate derived GEPs).
        for &b in order {
            for &i in &self.blocks[b].body {
                if let Op::Gep(_, base, _) = self.insts[i as usize].op {
                    gep_root[i as usize] = root_of(&gep_root, base);
                }
            }
        }
        let mark = |escaped: &mut [bool], gep_root: &[Option<u32>], v: V| {
            if let Some(g) = root_of(gep_root, v) {
                escaped[g as usize] = true;
            }
        };
        for &b in order {
            for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                match &self.insts[i as usize].op {
                    Op::Gep(_, _, idx) => {
                        for &ix in idx {
                            mark(&mut escaped, &gep_root, ix);
                        }
                    }
                    Op::Load(_) => {}
                    Op::Store(_, val) | Op::AtomicRmw(_, _, val) => {
                        mark(&mut escaped, &gep_root, *val);
                    }
                    Op::CmpXchg(_, exp, new) => {
                        mark(&mut escaped, &gep_root, *exp);
                        mark(&mut escaped, &gep_root, *new);
                    }
                    other => {
                        for_each_operand(other, |v| mark(&mut escaped, &gep_root, v));
                    }
                }
            }
        }
        escaped
    }

    /// Whether `p` is a provably in-bounds constant pointer to a scalar of
    /// type `val_ty` inside an immutable constant global (safe to load
    /// speculatively during LICM).
    fn is_in_bounds_const_global_ptr(&self, p: V, val_ty: Ty) -> bool {
        matches!(
            self.trace_ptr(p, &[]),
            (PtrRoot::ConstGlobal(_), PtrPath::Const(leaf_ty, _)) if leaf_ty == val_ty
        )
    }

    /// What kind of instruction `i` is for merging.
    fn class(&self, effects: &[Effect], i: u32) -> Effect {
        match &self.insts[i as usize].op {
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => Effect::Pure,
            Op::VolatileLoad(_) => Effect::Reads,
            Op::Load(p) => {
                // A constant table reads the same whatever is stored (walk
                // arbitrarily deep GEP chains).
                let mut cur = *p;
                for _ in 0..=self.insts.len() {
                    match cur {
                        V::Global(g) if self.globals[g as usize].init.is_some() => {
                            return Effect::Pure;
                        }
                        V::Inst(g) => match &self.insts[g as usize].op {
                            Op::Gep(_, base, _) => cur = *base,
                            _ => break,
                        },
                        _ => break,
                    }
                }
                Effect::Reads
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Effect::Writes,
            Op::Phi(_) => Effect::Lanes,
            Op::Call(f, _) => effects[*f as usize],
        }
    }

    fn key(&self, i: u32) -> Option<Key> {
        let inst = &self.insts[i as usize];
        Some(match &inst.op {
            Op::Bin(op, a, b) => {
                // Integer sums, products and bit operations whichever way
                // round; float ones as written (which NaN an operation of
                // two NaNs gives is the hardware's choice by operand).
                let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && self.int_bits(inst.ty).is_some();
                let (a, b) = if commutes && b < a {
                    (*b, *a)
                } else {
                    (*a, *b)
                };
                Key::Bin(*op as u8, a, b)
            }
            Op::Cast(op, v) => Key::Cast(*op as u8, inst.ty, *v),
            Op::Cmp(p, a, b) => {
                let (cp, ca, cb) = canonical_cmp(*p, *a, *b);
                Key::Cmp(cp, ca, cb)
            }
            Op::Select(c, t, f) => Key::Select(*c, *t, *f),
            Op::Extract(a, n) => Key::Extract(*a, *n),
            Op::Call(f, args) => Key::Call(*f, args.clone()),
            Op::Gep(ty, p, idx) => Key::Gep(*ty, *p, idx.clone()),
            Op::Load(p) => Key::Load(*p),
            _ => return None,
        })
    }

    /// [`FOLD`], [`REUSE`], [`FACTS`], [`LOADS`] and [`BARRIERS`]: one walk
    /// over the dominator tree. Returns whether anything changed.
    fn merge(&mut self, passes: u32) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let tree = self.dominator_tree();
        let escaped = self.escaped_globals(&tree.order);
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut changed = false;
        // Joins of one value: until none is left (one gone can leave
        // another with one value).
        if passes & FOLD != 0 {
            let mut again = true;
            while again {
                again = false;
                for &b in &tree.order {
                    for &p in &self.blocks[b].phis {
                        if repl[p as usize].is_some() {
                            continue;
                        }
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            continue;
                        };
                        let mut one = None;
                        let mut same = true;
                        for &(v, _) in incoming {
                            let v = resolve(&repl, v);
                            if v == V::Inst(p) {
                                continue;
                            }
                            match one {
                                None => one = Some(v),
                                Some(o) if o == v => {}
                                Some(_) => same = false,
                            }
                        }
                        if let (true, Some(v)) = (same, one) {
                            repl[p as usize] = Some(v);
                            again = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        // The values every path to the block being walked has computed
        // (those of the blocks above it in the tree, and its own so far).
        let mut known: HashMap<Key, V> = HashMap::new();
        // Per-block resource memory reads (`dx.op.*` with `Effect::Reads`).
        let mut read_mem: HashMap<Key, V> = HashMap::new();
        // Per-block wave/quad lane ops (`Effect::Lanes`).
        let mut read_lanes: HashMap<Key, V> = HashMap::new();
        // Per-block shared memory (LDS, space 3) tracked values.
        let mut shared_const: HashMap<(u32, Vec<u64>), V> = HashMap::new();
        let mut shared_dyn: HashMap<(u32, V, Ty), V> = HashMap::new();
        // Per-block escaped/unknown pointer loads.
        let mut unknown_loads: HashMap<V, V> = HashMap::new();
        // Per-block un-observed local/shared stores eligible for overwritten DSE.
        let mut pending_const_stores: HashMap<(u32, Vec<u64>), usize> = HashMap::new();
        let mut pending_dyn_stores: HashMap<(u32, V, Ty), usize> = HashMap::new();
        // Exit state of non-escaping thread-private globals for single-pred children.
        let mut exit_private: Vec<Option<PrivateVals>> = vec![None; self.blocks.len()];
        let mut facts = Facts::default();
        let (yes, no) = (self.bool(true), self.bool(false));
        enum Step {
            Enter(usize),
            Leave(usize, Vec<Key>, Learned),
        }
        let mut steps = vec![Step::Enter(0)];
        while let Some(step) = steps.pop() {
            let b = match step {
                Step::Enter(b) => b,
                Step::Leave(b, keys, learned) => {
                    for k in keys {
                        known.remove(&k);
                    }
                    for v in learned.bits {
                        facts.bits.remove(&v);
                    }
                    for k in learned.compares {
                        facts.compares.remove(&k);
                    }
                    exit_private[b] = None;
                    continue;
                }
            };
            let mut added = Vec::new();
            // Reached from one block alone, by one side of its branch: the
            // condition is that side's, here and in every block below.
            let mut learned = Learned::default();
            if passes & FACTS != 0
                && let [p] = tree.preds[b][..]
                && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                && t != f
            {
                self.learn(&repl, c, b == t, &mut facts, &mut learned, 8);
            }
            let known_bit = |facts: &Facts, v: V| match facts.bits.get(&v) {
                Some(true) => yes,
                Some(false) => no,
                None => v,
            };
            read_mem.clear();
            read_lanes.clear();
            shared_const.clear();
            shared_dyn.clear();
            unknown_loads.clear();
            pending_const_stores.clear();
            pending_dyn_stores.clear();
            let mut priv_vals = if passes & LOADS != 0
                && let [p] = tree.preds[b][..]
            {
                exit_private[p].clone().unwrap_or_default()
            } else {
                PrivateVals::default()
            };
            let mut barriers = BarrierState::default();
            let mut dropped_kept = false;
            // Two joins of the same values from the same blocks are one.
            if passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
                let mut joins: HashMap<Vec<(usize, V)>, V> = HashMap::new();
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let ty = self.insts[p as usize].ty;
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    let mut key: Vec<(usize, V)> = incoming
                        .iter()
                        .map(|&(v, from)| (from, resolve(&repl, v)))
                        .collect();
                    key.sort();
                    // The type too: an undefined value of one type is not
                    // that of another.
                    key.push((ty.0 as usize, V::Global(u32::MAX)));
                    match joins.get(&key) {
                        Some(&first) => {
                            repl[p as usize] = Some(first);
                            changed = true;
                        }
                        None => {
                            joins.insert(key, V::Inst(p));
                        }
                    }
                }
            }
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut kept = Vec::with_capacity(body.len());
            for i in body {
                map_operands(&mut self.insts[i as usize].op, |v| {
                    let v = resolve(&repl, v);
                    let bit = known_bit(&facts, v);
                    changed |= bit != v;
                    bit
                });
                if passes & FACTS != 0
                    && let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&canonical_cmp(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0
                    && let Some(v) = self.simplify(i, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0 && passes & REUSE != 0 {
                    let mut folded_sel = false;
                    while let Op::Select(c1, t, f) = self.insts[i as usize].op {
                        if let V::Inst(x) = t
                            && let Op::Select(c2, t2, f2) = self.insts[x as usize].op
                            && c1 != c2
                            && f2 == f
                            && let Some(&both) = known.get(&Key::Bin(
                                Bin::And as u8,
                                c1.min(c2),
                                c1.max(c2),
                            ))
                        {
                            self.insts[i as usize].op = Op::Select(both, t2, f);
                            changed = true;
                            folded_sel = true;
                            continue;
                        }
                        if let V::Inst(x) = f
                            && let Op::Select(c2, t2, f2) = self.insts[x as usize].op
                            && c1 != c2
                            && t2 == t
                            && let Some(&either) = known.get(&Key::Bin(
                                Bin::Or as u8,
                                c1.min(c2),
                                c1.max(c2),
                            ))
                        {
                            self.insts[i as usize].op = Op::Select(either, t, f2);
                            changed = true;
                            folded_sel = true;
                            continue;
                        }
                        break;
                    }
                    if folded_sel
                        && let Some(v) = self.simplify(i, &mut changed)
                    {
                        repl[i as usize] = Some(v);
                        changed = true;
                        continue;
                    }
                }
                if passes & FACTS != 0
                    && let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&canonical_cmp(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                let class = self.class(&effects, i);
                if passes & REUSE != 0
                    && class == Effect::Pure
                    && let Some(key) = self.key(i)
                {
                    if let Some(&first) = known.get(&key) {
                        repl[i as usize] = Some(first);
                        changed = true;
                        continue;
                    }
                    known.insert(key.clone(), V::Inst(i));
                    added.push(key);
                }
                match self.insts[i as usize].op.clone() {
                    Op::Load(_) if class == Effect::Pure => {
                        barriers.on_load(PtrRoot::ConstGlobal(0));
                    }
                    Op::Load(ptr) => {
                        if passes & (LOADS | BARRIERS) != 0 {
                            let val_ty = self.insts[i as usize].ty;
                            let (root, raw_path) = self.trace_ptr(ptr, &escaped);
                            if passes & LOADS != 0 {
                                let path = match raw_path {
                                    PtrPath::Const(leaf_ty, cp) if leaf_ty == val_ty => {
                                        PtrPath::Const(leaf_ty, cp)
                                    }
                                    _ => PtrPath::Dynamic,
                                };
                                match root {
                                    PtrRoot::PrivateGlobal(g) => {
                                        let hit = match &path {
                                            PtrPath::Const(_, cp) => {
                                                priv_vals.const_vals.get(&(g, cp.clone())).copied()
                                            }
                                            PtrPath::Dynamic => {
                                                priv_vals.dyn_vals.get(&(g, ptr, val_ty)).copied()
                                            }
                                        };
                                        if let Some(v) = hit {
                                            repl[i as usize] = Some(v);
                                            changed = true;
                                            continue;
                                        }
                                        match path {
                                            PtrPath::Const(_, cp) => {
                                                pending_const_stores
                                                    .retain(|(pg, pp), _| !(*pg == g && *pp == cp));
                                                pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                                priv_vals.const_vals.insert((g, cp), V::Inst(i));
                                            }
                                            PtrPath::Dynamic => {
                                                pending_const_stores.retain(|(pg, _), _| *pg != g);
                                                pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                                priv_vals
                                                    .dyn_vals
                                                    .insert((g, ptr, val_ty), V::Inst(i));
                                            }
                                        }
                                    }
                                    PtrRoot::SharedGlobal(g) => {
                                        let hit = match &path {
                                            PtrPath::Const(_, cp) => {
                                                shared_const.get(&(g, cp.clone())).copied()
                                            }
                                            PtrPath::Dynamic => {
                                                shared_dyn.get(&(g, ptr, val_ty)).copied()
                                            }
                                        };
                                        if let Some(v) = hit {
                                            repl[i as usize] = Some(v);
                                            changed = true;
                                            continue;
                                        }
                                        match path {
                                            PtrPath::Const(_, cp) => {
                                                pending_const_stores
                                                    .retain(|(pg, pp), _| !(*pg == g && *pp == cp));
                                                pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                                shared_const.insert((g, cp), V::Inst(i));
                                            }
                                            PtrPath::Dynamic => {
                                                pending_const_stores.retain(|(pg, _), _| *pg != g);
                                                pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                                shared_dyn.insert((g, ptr, val_ty), V::Inst(i));
                                            }
                                        }
                                    }
                                    PtrRoot::Unknown => {
                                        if let Some(&first) = unknown_loads.get(&ptr)
                                            && self.type_of(first) == val_ty
                                        {
                                            repl[i as usize] = Some(first);
                                            changed = true;
                                            continue;
                                        }
                                        unknown_loads.insert(ptr, V::Inst(i));
                                    }
                                    PtrRoot::ConstGlobal(_) => {}
                                }
                            }
                            barriers.on_load(root);
                        } else {
                            barriers.reset();
                        }
                    }
                    Op::Store(ptr, val) => {
                        if passes & LOADS != 0 {
                            let val_ty = self.type_of(val);
                            let (root, raw_path) = self.trace_ptr(ptr, &escaped);
                            let path = match raw_path {
                                PtrPath::Const(leaf_ty, cp) if leaf_ty == val_ty => {
                                    PtrPath::Const(leaf_ty, cp)
                                }
                                _ => PtrPath::Dynamic,
                            };
                            match root {
                                PtrRoot::PrivateGlobal(g) => match path {
                                    PtrPath::Const(_, cp) => {
                                        let slot = (g, cp);
                                        if priv_vals.const_vals.get(&slot) == Some(&val) {
                                            changed = true;
                                            continue;
                                        }
                                        if let Some(prev) = pending_const_stores.remove(&slot) {
                                            kept[prev] = u32::MAX;
                                            dropped_kept = true;
                                            changed = true;
                                        }
                                        priv_vals.dyn_vals.retain(|(pg, _, _), _| *pg != g);
                                        pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                        priv_vals.const_vals.insert(slot.clone(), val);
                                        let pos = kept.len();
                                        kept.push(i);
                                        pending_const_stores.insert(slot, pos);
                                        barriers.reset();
                                        continue;
                                    }
                                    PtrPath::Dynamic => {
                                        let slot = (g, ptr, val_ty);
                                        if priv_vals.dyn_vals.get(&slot) == Some(&val) {
                                            changed = true;
                                            continue;
                                        }
                                        if let Some(prev) = pending_dyn_stores.remove(&slot) {
                                            kept[prev] = u32::MAX;
                                            dropped_kept = true;
                                            changed = true;
                                        }
                                        pending_const_stores.retain(|(pg, _), _| *pg != g);
                                        pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                        priv_vals.const_vals.retain(|(pg, _), _| *pg != g);
                                        priv_vals.dyn_vals.retain(|(pg, _, _), _| *pg != g);
                                        priv_vals.dyn_vals.insert(slot, val);
                                        let pos = kept.len();
                                        kept.push(i);
                                        pending_dyn_stores.insert(slot, pos);
                                        barriers.reset();
                                        continue;
                                    }
                                },
                                PtrRoot::SharedGlobal(g) => match path {
                                    PtrPath::Const(_, cp) => {
                                        let slot = (g, cp);
                                        if let Some(prev) = pending_const_stores.remove(&slot) {
                                            kept[prev] = u32::MAX;
                                            dropped_kept = true;
                                            changed = true;
                                        }
                                        shared_dyn.retain(|(pg, _, _), _| *pg != g);
                                        pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                        // Do not forward space-3 store -> load: without a
                                        // barrier, another lane in the same wave can write the
                                        // same LDS slot (`lds[bucket] = lane; if (lds[bucket] == lane)`).
                                        shared_const.remove(&slot);
                                        let pos = kept.len();
                                        kept.push(i);
                                        pending_const_stores.insert(slot, pos);
                                        barriers.reset();
                                        continue;
                                    }
                                    PtrPath::Dynamic => {
                                        let slot = (g, ptr, val_ty);
                                        if let Some(prev) = pending_dyn_stores.remove(&slot) {
                                            kept[prev] = u32::MAX;
                                            dropped_kept = true;
                                            changed = true;
                                        }
                                        pending_const_stores.retain(|(pg, _), _| *pg != g);
                                        pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                        shared_const.retain(|(pg, _), _| *pg != g);
                                        shared_dyn.retain(|(pg, _, _), _| *pg != g);
                                        // Do not insert into `shared_dyn` on store (same
                                        // intra-wave LDS race as const-indexed stores).
                                        let pos = kept.len();
                                        kept.push(i);
                                        pending_dyn_stores.insert(slot, pos);
                                        barriers.reset();
                                        continue;
                                    }
                                },
                                PtrRoot::Unknown | PtrRoot::ConstGlobal(_) => {
                                    unknown_loads.clear();
                                }
                            }
                        }
                        barriers.reset();
                    }
                    Op::AtomicRmw(_, ptr, _) | Op::CmpXchg(ptr, _, _) => {
                        if passes & LOADS != 0 {
                            let (root, _) = self.trace_ptr(ptr, &escaped);
                            match root {
                                PtrRoot::PrivateGlobal(g) => {
                                    priv_vals.const_vals.retain(|(pg, _), _| *pg != g);
                                    priv_vals.dyn_vals.retain(|(pg, _, _), _| *pg != g);
                                    pending_const_stores.retain(|(pg, _), _| *pg != g);
                                    pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                }
                                PtrRoot::SharedGlobal(g) => {
                                    shared_const.retain(|(pg, _), _| *pg != g);
                                    shared_dyn.retain(|(pg, _, _), _| *pg != g);
                                    pending_const_stores.retain(|(pg, _), _| *pg != g);
                                    pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                }
                                PtrRoot::Unknown | PtrRoot::ConstGlobal(_) => {
                                    unknown_loads.clear();
                                }
                            }
                        }
                        barriers.reset();
                    }
                    Op::Call(f, args) => match class {
                        Effect::Reads => {
                            if passes & LOADS != 0
                                && let Some(key) = self.key(i)
                            {
                                if let Some(&first) = read_mem.get(&key) {
                                    repl[i as usize] = Some(first);
                                    changed = true;
                                    continue;
                                }
                                read_mem.insert(key, V::Inst(i));
                            }
                            barriers.reset();
                        }
                        Effect::Lanes => {
                            if passes & LOADS != 0
                                && let Some(key) = self.key(i)
                            {
                                if let Some(&first) = read_lanes.get(&key) {
                                    repl[i as usize] = Some(first);
                                    changed = true;
                                    continue;
                                }
                                read_lanes.insert(key, V::Inst(i));
                            }
                            barriers.reset();
                        }
                        Effect::Writes => match write_kind(&self.funcs[f as usize]) {
                            WriteKind::Barrier => {
                                let mode = if args.len() == 2
                                    && self.int_k(args[0]).is_some_and(|(_, op)| op == 80)
                                {
                                    self.int_k(args[1]).map(|(_, m)| m)
                                } else {
                                    None
                                };
                                if passes & BARRIERS != 0
                                    && self.is_void(self.insts[i as usize].ty)
                                {
                                    if let (Some(prev), Some(m)) = (barriers.adj, mode)
                                        && (prev & m) == m
                                    {
                                        changed = true;
                                        continue;
                                    }
                                    if let Some(m) = mode {
                                        let next_pos = kept.len();
                                        barriers.rar = match barriers.rar {
                                            RarState::AfterAnchor {
                                                anchor_mode,
                                                saw_lds_load: true,
                                            } if (m & 9) != 0 && (anchor_mode & m) == m => {
                                                RarState::AfterMid {
                                                    anchor_mode,
                                                    mid_mode: m,
                                                    mid_pos: next_pos,
                                                    saw_lds_load: false,
                                                }
                                            }
                                            RarState::AfterMid {
                                                anchor_mode,
                                                mid_mode,
                                                mid_pos,
                                                saw_lds_load: true,
                                            } => {
                                                if (m & 9) == 9 && (m & mid_mode) == mid_mode {
                                                    kept[mid_pos] = u32::MAX;
                                                    dropped_kept = true;
                                                    changed = true;
                                                    if (anchor_mode & m) == m {
                                                        RarState::AfterMid {
                                                            anchor_mode,
                                                            mid_mode: m,
                                                            mid_pos: next_pos,
                                                            saw_lds_load: false,
                                                        }
                                                    } else {
                                                        RarState::AfterAnchor {
                                                            anchor_mode: m,
                                                            saw_lds_load: false,
                                                        }
                                                    }
                                                } else if (mid_mode & 9) == 9
                                                    && (m & 9) != 0
                                                    && (mid_mode & m) == m
                                                {
                                                    RarState::AfterMid {
                                                        anchor_mode: mid_mode,
                                                        mid_mode: m,
                                                        mid_pos: next_pos,
                                                        saw_lds_load: false,
                                                    }
                                                } else if (m & 9) == 9 {
                                                    RarState::AfterAnchor {
                                                        anchor_mode: m,
                                                        saw_lds_load: false,
                                                    }
                                                } else {
                                                    RarState::None
                                                }
                                            }
                                            _ if (m & 9) == 9 => RarState::AfterAnchor {
                                                anchor_mode: m,
                                                saw_lds_load: false,
                                            },
                                            _ => RarState::None,
                                        };
                                        barriers.adj = Some(m);
                                    } else {
                                        barriers.reset();
                                    }
                                } else {
                                    barriers.reset();
                                }
                                if passes & LOADS != 0 {
                                    let touches_lds = mode.is_none_or(|m| m & (1 | 8) != 0);
                                    let touches_uav = mode.is_none_or(|m| m & (1 | 2 | 4) != 0);
                                    if touches_lds {
                                        shared_const.clear();
                                        shared_dyn.clear();
                                        unknown_loads.clear();
                                        pending_const_stores.retain(|(pg, _), _| {
                                            self.globals[*pg as usize].space == 0
                                        });
                                        pending_dyn_stores.retain(|(pg, _, _), _| {
                                            self.globals[*pg as usize].space == 0
                                        });
                                    }
                                    if touches_uav {
                                        read_mem.clear();
                                    }
                                }
                            }
                            WriteKind::OutputOnly => {
                                barriers.on_non_lds_sink_store();
                            }
                            WriteKind::ResourceMemory => {
                                read_mem.clear();
                                let name = self.funcs[f as usize]
                                    .name
                                    .strip_prefix("dx.op.")
                                    .unwrap_or(&self.funcs[f as usize].name);
                                if name.starts_with("atomic") {
                                    barriers.reset();
                                } else {
                                    barriers.on_non_lds_sink_store();
                                }
                            }
                            WriteKind::All => {
                                let is_discard = self.funcs[f as usize]
                                    .name
                                    .strip_prefix("dx.op.")
                                    .unwrap_or(&self.funcs[f as usize].name)
                                    == "discard";
                                read_mem.clear();
                                read_lanes.clear();
                                shared_const.clear();
                                shared_dyn.clear();
                                unknown_loads.clear();
                                pending_const_stores.clear();
                                pending_dyn_stores.clear();
                                if !is_discard {
                                    priv_vals = PrivateVals::default();
                                }
                                barriers.reset();
                            }
                        },
                        Effect::Pure => {
                            if self.funcs[f as usize].attr != Some(Attr::ReadNone) {
                                barriers.reset();
                            }
                        }
                    },
                    Op::Phi(_) => barriers.reset(),
                    _ => {}
                }
                kept.push(i);
            }
            if passes & BARRIERS != 0 && matches!(self.blocks[b].term, Some(Term::Ret)) {
                match barriers.rar {
                    RarState::AfterMid {
                        mid_mode,
                        mid_pos,
                        saw_lds_load: true,
                        ..
                    } if (mid_mode & 1) != 0 && mid_mode & !(1 | 8) == 0 => {
                        kept[mid_pos] = u32::MAX;
                        dropped_kept = true;
                        changed = true;
                    }
                    RarState::TailBeforeRet { mid_pos } => {
                        kept[mid_pos] = u32::MAX;
                        dropped_kept = true;
                        changed = true;
                    }
                    _ => {}
                }
            }
            if dropped_kept {
                kept.retain(|&id| id != u32::MAX);
            }
            self.blocks[b].body = kept;
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                let c = known_bit(&facts, resolve(&repl, c));
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
            }
            if passes & LOADS != 0
                && (!priv_vals.const_vals.is_empty() || !priv_vals.dyn_vals.is_empty())
                && tree.children[b].iter().any(|&c| tree.preds[c].len() == 1)
            {
                exit_private[b] = Some(priv_vals);
            }
            steps.push(Step::Leave(b, added, learned));
            for &c in tree.children[b].iter().rev() {
                steps.push(Step::Enter(c));
            }
        }
        if !changed {
            return false;
        }
        // Everything that read a replaced value reads its replacement
        // (joins read values from blocks walked after them).
        for blk in &mut self.blocks {
            blk.phis.retain(|&p| repl[p as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        true
    }

    /// Whether a `dx.op.*` name is a pure value-only math intrinsic safe to
    /// execute speculatively (never accesses descriptors, resources, inputs,
    /// or memory, and never traps on any bit pattern).
    fn is_speculatable_pure_call(name: &str) -> bool {
        let base = name.split('.').next().unwrap_or(name);
        matches!(
            base,
            "unary"
                | "unaryBits"
                | "binary"
                | "tertiary"
                | "quaternary"
                | "isSpecialFloat"
                | "legacyF16ToF32"
                | "legacyF32ToF16"
                | "makeDouble"
                | "splitDouble"
                | "dot2"
                | "dot3"
                | "dot4"
        )
    }

    /// Whether instruction `i` inside a loop is pure, non-trapping, and safe to
    /// hoist to the loop preheader (`guaranteed`: `i` executes on every entry
    /// to the loop with the exact same active lanes as the preheader, before
    /// any `dx.op.discard` or unknown side-effecting call).
    fn can_hoist(&self, effects: &[Effect], i: u32, guaranteed: bool) -> bool {
        match &self.insts[i as usize].op {
            Op::Bin(Bin::UDiv | Bin::URem, _, rhs) => {
                self.int_k(*rhs).is_some_and(|(_, k)| k != 0)
            }
            Op::Bin(Bin::SDiv, _, rhs) => self
                .int_k(*rhs)
                .is_some_and(|(bits, k)| k != 0 && signed(bits, k) != -1),
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => true,
            Op::Load(p) => {
                self.class(effects, i) == Effect::Pure
                    && (guaranteed
                        || self.is_in_bounds_const_global_ptr(*p, self.insts[i as usize].ty))
            }
            Op::Call(f, _) => {
                if effects[*f as usize] != Effect::Pure {
                    return false;
                }
                if guaranteed {
                    return true;
                }
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                Self::is_speculatable_pure_call(name)
            }
            // A volatile load reads memory other lanes or groups write: never moved.
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) | Op::Phi(_) | Op::VolatileLoad(_) => false,
        }
    }

    /// Whether every operand of instruction `i` is defined outside the loop
    /// `in_loop` and dominates `dom_target`.
    fn operands_invariant(
        &self,
        i: u32,
        in_loop: &[bool],
        def_block: &[usize],
        idom: &[usize],
        dom_target: usize,
    ) -> bool {
        let mut ok = true;
        for_each_operand(&self.insts[i as usize].op, |v| {
            if let V::Inst(op) = v {
                let b = def_block[op as usize];
                if b == usize::MAX || in_loop[b] || !dominates(idom, b, dom_target) {
                    ok = false;
                }
            }
        });
        ok
    }

    /// Splits conditional entry edge `entry_pred -> header` into
    /// `entry_pred -> ph -> header`, updating header phis, `tree`, and outer
    /// loop memberships.
    fn split_preheader(
        &mut self,
        entry_pred: usize,
        header: usize,
        tree: &mut Tree,
        loops: &mut [NaturalLoop],
        cur_idx: usize,
    ) -> usize {
        let ph = self.new_block();
        self.blocks[ph].term = Some(Term::Br(header));
        match self.blocks[entry_pred].term {
            Some(Term::CondBr(c, t, f)) => {
                let t = if t == header { ph } else { t };
                let f = if f == header { ph } else { f };
                self.blocks[entry_pred].term = Some(Term::CondBr(c, t, f));
            }
            _ => unreachable!("split_preheader called on non-CondBr predecessor"),
        }
        for n in 0..self.blocks[header].phis.len() {
            let p = self.blocks[header].phis[n];
            if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                for (_, from) in incoming {
                    if *from == entry_pred {
                        *from = ph;
                    }
                }
            }
        }
        tree.idom.push(entry_pred);
        tree.idom[header] = ph;
        tree.preds.push(vec![entry_pred]);
        for p in &mut tree.preds[header] {
            if *p == entry_pred {
                *p = ph;
            }
        }
        tree.children.push(vec![header]);
        for c in &mut tree.children[entry_pred] {
            if *c == header {
                *c = ph;
            }
        }
        if let Some(pos) = tree.order.iter().position(|&b| b == header) {
            tree.order.insert(pos, ph);
        }
        for (k, lp) in loops.iter_mut().enumerate() {
            let in_outer = k != cur_idx && lp.in_loop[entry_pred] && lp.in_loop[header];
            lp.in_loop.push(in_outer);
            if in_outer {
                lp.size += 1;
            }
        }
        ph
    }

    /// [`LICM`]: hoists pure, non-trapping loop-invariant instructions out of
    /// natural loops (innermost first) to their dominating preheader.
    fn licm(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let mut tree = self.dominator_tree();
        // Group all backedges `(latch -> header)` by header.
        let mut latches_by_header: HashMap<usize, Vec<usize>> = HashMap::new();
        for &b in &tree.order {
            for &s in successors(self.blocks[b].term).iter() {
                if dominates(&tree.idom, s, b) {
                    latches_by_header.entry(s).or_default().push(b);
                }
            }
        }
        if latches_by_header.is_empty() {
            return false;
        }
        let n_blocks = self.blocks.len();
        let mut loops: Vec<NaturalLoop> = Vec::with_capacity(latches_by_header.len());
        for (header, latches) in latches_by_header {
            if header == 0 {
                continue;
            }
            let mut in_loop = vec![false; n_blocks];
            in_loop[header] = true;
            let mut work = Vec::new();
            for latch in latches {
                if !in_loop[latch] {
                    in_loop[latch] = true;
                    work.push(latch);
                }
            }
            while let Some(b) = work.pop() {
                for &p in &tree.preds[b] {
                    if !in_loop[p] {
                        in_loop[p] = true;
                        work.push(p);
                    }
                }
            }
            let size = in_loop.iter().filter(|&&x| x).count();
            loops.push(NaturalLoop {
                header,
                in_loop,
                size,
            });
        }
        // Innermost loops first, deterministically ordered by header.
        loops.sort_by_key(|l| (l.size, l.header));

        let mut def_block = vec![usize::MAX; self.insts.len()];
        for &b in &tree.order {
            for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                def_block[i as usize] = b;
            }
        }

        let mut any_changed = false;
        for idx in 0..loops.len() {
            let header = loops[idx].header;
            let outside_preds: Vec<usize> = tree.preds[header]
                .iter()
                .copied()
                .filter(|&p| !loops[idx].in_loop[p])
                .collect();
            if outside_preds.len() != 1 {
                continue;
            }
            let entry_pred = outside_preds[0];
            let mut preheader = match self.blocks[entry_pred].term {
                Some(Term::Br(t)) if t == header => Some(entry_pred),
                Some(Term::CondBr(_, t, f)) if (t == header) != (f == header) => None,
                _ => continue,
            };

            // Blocks reached unconditionally from `header` along a single-pred /
            // single-succ `Term::Br` chain without any intervening
            // `WriteKind::All` call (e.g. `dx.op.discard`). Instructions in
            // these blocks (before any `WriteKind::All` in the block itself)
            // run on every loop entry with the exact same active lanes as the
            // preheader, preserving dynamic uniformity and preventing
            // speculation past conditional branches or discards.
            let mut guaranteed_blocks = vec![false; self.blocks.len()];
            let mut cur = header;
            loop {
                if guaranteed_blocks[cur] {
                    break;
                }
                guaranteed_blocks[cur] = true;
                let has_barrier_exit = self.blocks[cur].body.iter().any(|&inst_id| {
                    matches!(self.insts[inst_id as usize].op, Op::Call(f, _)
                        if effects[f as usize] == Effect::Writes
                            && write_kind(&self.funcs[f as usize]) == WriteKind::All)
                });
                if has_barrier_exit {
                    break;
                }
                match self.blocks[cur].term {
                    Some(Term::Br(next))
                        if loops[idx].in_loop[next]
                            && next != header
                            && tree.preds[next].len() == 1
                            && tree.preds[next][0] == cur =>
                    {
                        cur = next;
                    }
                    _ => break,
                }
            }
            let loop_blocks: Vec<usize> = tree
                .order
                .iter()
                .copied()
                .filter(|&b| loops[idx].in_loop[b])
                .collect();

            loop {
                let mut round_changed = false;
                for &b in &loop_blocks {
                    let mut guaranteed = guaranteed_blocks[b];
                    let body = std::mem::take(&mut self.blocks[b].body);
                    let mut kept = Vec::with_capacity(body.len());
                    for i in body {
                        if let Op::Call(f, _) = self.insts[i as usize].op
                            && effects[f as usize] == Effect::Writes
                            && write_kind(&self.funcs[f as usize]) == WriteKind::All
                        {
                            guaranteed = false;
                        }
                        let dom_target = preheader.unwrap_or(entry_pred);
                        if self.can_hoist(&effects, i, guaranteed)
                            && self.operands_invariant(
                                i,
                                &loops[idx].in_loop,
                                &def_block,
                                &tree.idom,
                                dom_target,
                            )
                        {
                            let ph = match preheader {
                                Some(ph) => ph,
                                None => {
                                    let ph = self.split_preheader(
                                        entry_pred,
                                        header,
                                        &mut tree,
                                        &mut loops,
                                        idx,
                                    );
                                    preheader = Some(ph);
                                    ph
                                }
                            };
                            self.blocks[ph].body.push(i);
                            def_block[i as usize] = ph;
                            round_changed = true;
                            any_changed = true;
                        } else {
                            kept.push(i);
                        }
                    }
                    self.blocks[b].body = kept;
                }
                if !round_changed {
                    break;
                }
            }
        }
        any_changed
    }

    /// [`FOLD`]: backward guarded-demand simplification.
    ///
    /// When an instruction's result is only observed under a conjunction of `i1`
    /// guards (or a single negated guard), any pure, non-trapping, per-lane
    /// instruction feeding it may unwrap matching or logically implied
    /// `select(c, t, f)` operands directly to `t` (or `f`) and fold implied `i1`
    /// operands to constants. This breaks long `bitcast -> op -> bitcast ->
    /// select(g, _, old)` chains—including across narrowed nested guards
    /// `and(g, inner)`—so `simplify` cancels paired bitcasts and `DEAD` drops
    /// intermediate guarded selects.
    fn simplify_guarded_uses(&mut self) -> bool {
        const MAX_CONJ: usize = 8;

        /// Small sorted, deduplicated set of `i1` `V::Inst` atoms known to be `true`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        struct Conj {
            items: [u32; MAX_CONJ],
            len: u8,
        }

        impl Conj {
            const EMPTY: Self = Self {
                items: [0; MAX_CONJ],
                len: 0,
            };

            fn contains(&self, id: u32) -> bool {
                self.items[..self.len as usize].binary_search(&id).is_ok()
            }

            fn insert(&mut self, id: u32) {
                let slice = &self.items[..self.len as usize];
                if let Err(pos) = slice.binary_search(&id)
                    && (self.len as usize) < MAX_CONJ
                {
                    let len = self.len as usize;
                    self.items.copy_within(pos..len, pos + 1);
                    self.items[pos] = id;
                    self.len += 1;
                }
            }

            fn from_value(insts: &[super::Inst], v: V) -> Self {
                let mut out = Self::EMPTY;
                let mut stack = [(v, 8u8); 16];
                let mut sp = 1usize;
                while sp > 0 {
                    sp -= 1;
                    let (cur, depth) = stack[sp];
                    let V::Inst(id) = cur else { continue };
                    if depth > 0
                        && let Op::Bin(Bin::And, a, b) = insts[id as usize].op
                        && sp + 2 <= stack.len()
                    {
                        stack[sp] = (b, depth - 1);
                        stack[sp + 1] = (a, depth - 1);
                        sp += 2;
                    } else {
                        out.insert(id);
                    }
                }
                out
            }

            fn intersect(self, other: Self) -> Self {
                let mut out = Self::EMPTY;
                let (mut i, mut j) = (0usize, 0usize);
                let (a, b) = (
                    &self.items[..self.len as usize],
                    &other.items[..other.len as usize],
                );
                while i < a.len() && j < b.len() {
                    match a[i].cmp(&b[j]) {
                        std::cmp::Ordering::Less => i += 1,
                        std::cmp::Ordering::Greater => j += 1,
                        std::cmp::Ordering::Equal => {
                            out.items[out.len as usize] = a[i];
                            out.len += 1;
                            i += 1;
                            j += 1;
                        }
                    }
                }
                out
            }

            fn union(mut self, other: Self) -> Self {
                for &id in &other.items[..other.len as usize] {
                    self.insert(id);
                }
                self
            }

            fn filter_dom(self, def_block: &[usize], idom: &[usize], b: usize) -> Self {
                let mut out = Self::EMPTY;
                for &id in &self.items[..self.len as usize] {
                    let gb = def_block[id as usize];
                    if gb != usize::MAX && gb != b && dominates(idom, gb, b) {
                        out.items[out.len as usize] = id;
                        out.len += 1;
                    }
                }
                out
            }
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Demand {
            Unused,
            UnderTrue(Conj),
            UnderFalse(u32),
            Any,
        }

        impl Demand {
            fn join(self, other: Self) -> Self {
                match (self, other) {
                    (Self::Unused, x) | (x, Self::Unused) => x,
                    (Self::UnderTrue(a), Self::UnderTrue(b)) => {
                        let inter = a.intersect(b);
                        if inter.len > 0 {
                            Self::UnderTrue(inter)
                        } else {
                            Self::Any
                        }
                    }
                    (Self::UnderFalse(a), Self::UnderFalse(b)) if a == b => Self::UnderFalse(a),
                    _ => Self::Any,
                }
            }
        }

        fn implied_true(insts: &[super::Inst], v: V, s: &Conj, depth: u8) -> bool {
            let V::Inst(id) = v else { return false };
            if s.contains(id) {
                return true;
            }
            if depth == 0 {
                return false;
            }
            match insts[id as usize].op {
                Op::Bin(Bin::And, a, b) => {
                    implied_true(insts, a, s, depth - 1) && implied_true(insts, b, s, depth - 1)
                }
                Op::Bin(Bin::Or, a, b) => {
                    implied_true(insts, a, s, depth - 1) || implied_true(insts, b, s, depth - 1)
                }
                _ => false,
            }
        }

        fn implied_false_from_true(
            insts: &[super::Inst],
            types: &[TypeDef],
            consts: &[(Ty, Const)],
            v: V,
            s: &Conj,
            depth: u8,
        ) -> bool {
            let V::Inst(id) = v else { return false };
            if depth == 0 {
                return false;
            }
            match insts[id as usize].op {
                Op::Bin(Bin::Xor, a, b)
                    if matches!(types[insts[id as usize].ty.0 as usize], TypeDef::Int(1)) =>
                {
                    let is_true = |x: V| match x {
                        V::Const(c) => matches!(
                            consts.get(c as usize),
                            Some((t, Const::Int(k)))
                                if matches!(types[t.0 as usize], TypeDef::Int(1)) && (*k & 1) != 0
                        ),
                        _ => false,
                    };
                    (is_true(b) && implied_true(insts, a, s, depth - 1))
                        || (is_true(a) && implied_true(insts, b, s, depth - 1))
                }
                Op::Bin(Bin::And, a, b) => {
                    implied_false_from_true(insts, types, consts, a, s, depth - 1)
                        || implied_false_from_true(insts, types, consts, b, s, depth - 1)
                }
                _ => false,
            }
        }

        fn implied_false_from_false(insts: &[super::Inst], v: V, g_false: u32, depth: u8) -> bool {
            let V::Inst(id) = v else { return false };
            if id == g_false {
                return true;
            }
            if depth == 0 {
                return false;
            }
            if let Op::Bin(Bin::And, a, b) = insts[id as usize].op {
                return implied_false_from_false(insts, a, g_false, depth - 1)
                    || implied_false_from_false(insts, b, g_false, depth - 1);
            }
            false
        }

        fn implied_cond(
            insts: &[super::Inst],
            types: &[TypeDef],
            consts: &[(Ty, Const)],
            c: V,
            d: Demand,
        ) -> Option<bool> {
            match d {
                Demand::UnderTrue(ref s) if implied_true(insts, c, s, 8) => Some(true),
                Demand::UnderTrue(ref s)
                    if implied_false_from_true(insts, types, consts, c, s, 8) =>
                {
                    Some(false)
                }
                Demand::UnderFalse(gf) if implied_false_from_false(insts, c, gf, 8) => Some(false),
                _ => None,
            }
        }

        fn unwrap_select(
            insts: &[super::Inst],
            types: &[TypeDef],
            consts: &[(Ty, Const)],
            mut v: V,
            d: Demand,
        ) -> V {
            while let V::Inst(s) = v
                && let Op::Select(c, t, f) = insts[s as usize].op
                && let Some(want) = implied_cond(insts, types, consts, c, d)
            {
                v = if want { t } else { f };
            }
            v
        }

        fn can_propagate(
            insts: &[super::Inst],
            types: &[TypeDef],
            funcs: &[Func],
            effects: &[Effect],
            i: u32,
        ) -> bool {
            let inst = &insts[i as usize];
            match &inst.op {
                Op::Bin(Bin::UDiv | Bin::SDiv | Bin::URem, _, _)
                    if matches!(types[inst.ty.0 as usize], TypeDef::Int(_)) =>
                {
                    false
                }
                Op::Bin(..) | Op::Cmp(..) | Op::Cast(..) | Op::Extract(..) | Op::Select(..) => true,
                Op::Call(f, _) => {
                    if effects[*f as usize] != Effect::Pure {
                        return false;
                    }
                    let name = funcs[*f as usize].name.as_str();
                    let name = name.strip_prefix("dx.op.").unwrap_or(name);
                    Module::is_speculatable_pure_call(name)
                }
                _ => false,
            }
        }

        if self.blocks.is_empty() || self.insts.is_empty() {
            return false;
        }
        let tree = self.dominator_tree();
        let effects = self.effects();
        let mut def_block = vec![usize::MAX; self.insts.len()];
        for &b in &tree.order {
            for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                def_block[i as usize] = b;
            }
        }

        let mut demand = vec![Demand::Unused; self.insts.len()];
        let mut in_work = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let push = |demand: &mut [Demand],
                    in_work: &mut [bool],
                    work: &mut Vec<u32>,
                    v: V,
                    d: Demand| {
            if let V::Inst(idx) = v {
                let u = idx as usize;
                if def_block[u] != usize::MAX {
                    let merged = demand[u].join(d);
                    if merged != demand[u] {
                        demand[u] = merged;
                        if !in_work[u] {
                            in_work[u] = true;
                            work.push(idx);
                        }
                    }
                }
            }
        };

        for &b in &tree.order {
            for &i in &self.blocks[b].body {
                if self.has_effect(&effects, i) {
                    push(&mut demand, &mut in_work, &mut work, V::Inst(i), Demand::Any);
                }
            }
            if let Some(Term::CondBr(c, ..)) = self.blocks[b].term {
                push(&mut demand, &mut in_work, &mut work, c, Demand::Any);
            }
        }

        while let Some(i) = work.pop() {
            in_work[i as usize] = false;
            let d = demand[i as usize];
            match &self.insts[i as usize].op {
                Op::Select(c, t, f) => {
                    if let Some(want) =
                        implied_cond(&self.insts, &self.types, &self.consts, *c, d)
                    {
                        push(&mut demand, &mut in_work, &mut work, *c, Demand::Any);
                        let active = if want { *t } else { *f };
                        push(&mut demand, &mut in_work, &mut work, active, d);
                    } else {
                        match d {
                            Demand::UnderTrue(s) => {
                                push(&mut demand, &mut in_work, &mut work, *c, d);
                                let c_conj = Conj::from_value(&self.insts, *c);
                                let td = Demand::UnderTrue(s.union(c_conj));
                                push(&mut demand, &mut in_work, &mut work, *t, td);
                                push(&mut demand, &mut in_work, &mut work, *f, d);
                            }
                            Demand::UnderFalse(_) => {
                                push(&mut demand, &mut in_work, &mut work, *c, d);
                                push(&mut demand, &mut in_work, &mut work, *t, d);
                                push(&mut demand, &mut in_work, &mut work, *f, d);
                            }
                            Demand::Any => {
                                push(&mut demand, &mut in_work, &mut work, *c, Demand::Any);
                                let c_conj = Conj::from_value(&self.insts, *c);
                                let td = if c_conj.len > 0 {
                                    Demand::UnderTrue(c_conj)
                                } else {
                                    Demand::Any
                                };
                                let fd = match *c {
                                    V::Inst(cid) => Demand::UnderFalse(cid),
                                    _ => Demand::Any,
                                };
                                push(&mut demand, &mut in_work, &mut work, *t, td);
                                push(&mut demand, &mut in_work, &mut work, *f, fd);
                            }
                            Demand::Unused => {}
                        }
                    }
                }
                Op::Bin(Bin::And, a, b)
                    if matches!(self.types[self.insts[i as usize].ty.0 as usize], TypeDef::Int(1)) =>
                {
                    let (first, second) = if *a <= *b { (*a, *b) } else { (*b, *a) };
                    push(&mut demand, &mut in_work, &mut work, first, d);
                    let f_conj = Conj::from_value(&self.insts, first);
                    let second_d = match d {
                        Demand::UnderTrue(s) => Demand::UnderTrue(s.union(f_conj)),
                        Demand::Any if f_conj.len > 0 => Demand::UnderTrue(f_conj),
                        _ => d,
                    };
                    push(&mut demand, &mut in_work, &mut work, second, second_d);
                }
                Op::Phi(inc) => {
                    let pb = def_block[i as usize];
                    let prop = match d {
                        Demand::UnderTrue(s) => {
                            let dom = s.filter_dom(&def_block, &tree.idom, pb);
                            if dom.len > 0 {
                                Demand::UnderTrue(dom)
                            } else {
                                Demand::Any
                            }
                        }
                        Demand::UnderFalse(gf) => {
                            let gb = def_block[gf as usize];
                            if gb != usize::MAX && gb != pb && dominates(&tree.idom, gb, pb) {
                                Demand::UnderFalse(gf)
                            } else {
                                Demand::Any
                            }
                        }
                        _ => Demand::Any,
                    };
                    for &(v, _) in inc {
                        push(&mut demand, &mut in_work, &mut work, v, prop);
                    }
                }
                op => {
                    let prop = if can_propagate(&self.insts, &self.types, &self.funcs, &effects, i) {
                        d
                    } else {
                        Demand::Any
                    };
                    for_each_operand(op, |v| {
                        push(&mut demand, &mut in_work, &mut work, v, prop);
                    });
                }
            }
        }

        if !demand
            .iter()
            .any(|d| matches!(d, Demand::UnderTrue(_) | Demand::UnderFalse(_)))
        {
            return false;
        }
        let (true_k, false_k) = (self.bool(true), self.bool(false));
        let subst_val = |insts: &[super::Inst],
                         types: &[TypeDef],
                         consts: &[(Ty, Const)],
                         v: V,
                         d: Demand|
         -> V {
            let nv = unwrap_select(insts, types, consts, v, d);
            match implied_cond(insts, types, consts, nv, d) {
                Some(true) => true_k,
                Some(false) => false_k,
                None => nv,
            }
        };
        let mut changed = false;

        // Rewrite phis first (they only mutate `Op::Phi`), then walk bodies in
        // reverse RPO and reverse instruction order so every consumer inspects
        // `Select`/`Bin` definitions before those definitions are mutated.
        for &b in &tree.order {
            for n in 0..self.blocks[b].phis.len() {
                let p = self.blocks[b].phis[n];
                let pd = match demand[p as usize] {
                    Demand::UnderTrue(s) => {
                        let dom = s.filter_dom(&def_block, &tree.idom, b);
                        if dom.len > 0 {
                            Demand::UnderTrue(dom)
                        } else {
                            continue;
                        }
                    }
                    Demand::UnderFalse(gf) => {
                        let gb = def_block[gf as usize];
                        if gb != usize::MAX && gb != b && dominates(&tree.idom, gb, b) {
                            Demand::UnderFalse(gf)
                        } else {
                            continue;
                        }
                    }
                    _ => continue,
                };
                let Op::Phi(ref inc) = self.insts[p as usize].op else {
                    continue;
                };
                let mut updated: Option<Vec<(V, usize)>> = None;
                for (idx, &(v, _)) in inc.iter().enumerate() {
                    let nv = subst_val(&self.insts, &self.types, &self.consts, v, pd);
                    if nv != v {
                        let buf = updated.get_or_insert_with(|| inc.clone());
                        buf[idx].0 = nv;
                    }
                }
                if let Some(buf) = updated {
                    self.insts[p as usize].op = Op::Phi(buf);
                    changed = true;
                }
            }
        }

        for &b in tree.order.iter().rev() {
            for n in (0..self.blocks[b].body.len()).rev() {
                let i = self.blocks[b].body[n];
                let d = demand[i as usize];
                if d == Demand::Unused {
                    continue;
                }
                match self.insts[i as usize].op {
                    Op::Select(c, t, f) => {
                        if implied_cond(&self.insts, &self.types, &self.consts, c, d).is_some() {
                            // Every live consumer unwraps `i` directly.
                            continue;
                        }
                        match d {
                            Demand::UnderTrue(s) => {
                                let c_conj = Conj::from_value(&self.insts, c);
                                let td = Demand::UnderTrue(s.union(c_conj));
                                let nc = subst_val(&self.insts, &self.types, &self.consts, c, d);
                                let nt = subst_val(&self.insts, &self.types, &self.consts, t, td);
                                let nf = subst_val(&self.insts, &self.types, &self.consts, f, d);
                                if (nc, nt, nf) != (c, t, f) {
                                    self.insts[i as usize].op = Op::Select(nc, nt, nf);
                                    changed = true;
                                }
                            }
                            Demand::UnderFalse(_) => {
                                let nc = subst_val(&self.insts, &self.types, &self.consts, c, d);
                                let nt = subst_val(&self.insts, &self.types, &self.consts, t, d);
                                let nf = subst_val(&self.insts, &self.types, &self.consts, f, d);
                                if (nc, nt, nf) != (c, t, f) {
                                    self.insts[i as usize].op = Op::Select(nc, nt, nf);
                                    changed = true;
                                }
                            }
                            Demand::Any => {
                                let c_conj = Conj::from_value(&self.insts, c);
                                let nt = if c_conj.len > 0 {
                                    subst_val(
                                        &self.insts,
                                        &self.types,
                                        &self.consts,
                                        t,
                                        Demand::UnderTrue(c_conj),
                                    )
                                } else {
                                    t
                                };
                                let nf = match c {
                                    V::Inst(cid) => subst_val(
                                        &self.insts,
                                        &self.types,
                                        &self.consts,
                                        f,
                                        Demand::UnderFalse(cid),
                                    ),
                                    _ => f,
                                };
                                if (nt, nf) != (t, f) {
                                    self.insts[i as usize].op = Op::Select(c, nt, nf);
                                    changed = true;
                                }
                            }
                            Demand::Unused => {}
                        }
                    }
                    Op::Bin(Bin::And, a, b)
                        if matches!(
                            self.types[self.insts[i as usize].ty.0 as usize],
                            TypeDef::Int(1)
                        ) =>
                    {
                        let (a_is_first, first, second) = if a <= b {
                            (true, a, b)
                        } else {
                            (false, b, a)
                        };
                        let f_conj = Conj::from_value(&self.insts, first);
                        let second_d = match d {
                            Demand::UnderTrue(s) => Demand::UnderTrue(s.union(f_conj)),
                            Demand::Any if f_conj.len > 0 => Demand::UnderTrue(f_conj),
                            _ => d,
                        };
                        let nfirst = match d {
                            Demand::UnderTrue(_) | Demand::UnderFalse(_) => {
                                subst_val(&self.insts, &self.types, &self.consts, first, d)
                            }
                            _ => first,
                        };
                        let nsecond = match second_d {
                            Demand::UnderTrue(_) | Demand::UnderFalse(_) => {
                                subst_val(&self.insts, &self.types, &self.consts, second, second_d)
                            }
                            _ => second,
                        };
                        let (na, nb) = if a_is_first {
                            (nfirst, nsecond)
                        } else {
                            (nsecond, nfirst)
                        };
                        if (na, nb) != (a, b) {
                            self.insts[i as usize].op = Op::Bin(Bin::And, na, nb);
                            changed = true;
                        }
                    }
                    _ => {
                        if !matches!(d, Demand::UnderTrue(_) | Demand::UnderFalse(_))
                            || !can_propagate(&self.insts, &self.types, &self.funcs, &effects, i)
                        {
                            continue;
                        }
                        let mut op = self.insts[i as usize].op.clone();
                        let mut inst_changed = false;
                        map_operands(&mut op, |v| {
                            let nv = subst_val(&self.insts, &self.types, &self.consts, v, d);
                            if nv != v {
                                inst_changed = true;
                            }
                            nv
                        });
                        if inst_changed {
                            self.insts[i as usize].op = op;
                            changed = true;
                        }
                    }
                }
            }
        }
        changed
    }

    /// [`FOLD`]: a branch on a constant goes one way. The side not taken
    /// loses the branching block's values at its joins, and so do the joins
    /// of blocks that nothing reaches any more. Returns whether a branch
    /// changed.
    fn prune(&mut self) -> bool {
        let mut changed = false;
        for b in 0..self.blocks.len() {
            let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
                continue;
            };
            // Both sides one block: two edges into it, left as they are.
            if t == f {
                continue;
            }
            let Some((_, k)) = self.int_k(c) else {
                continue;
            };
            let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
            self.blocks[b].term = Some(Term::Br(taken));
            changed = true;
            for n in 0..self.blocks[not].phis.len() {
                let p = self.blocks[not].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from != b);
                }
            }
        }
        if !changed {
            return false;
        }
        let reached = self.reached();
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| reached[from]);
                }
            }
        }
        true
    }

    /// [`FOLD`]: simplifies the reachable CFG by folding same-target
    /// conditional branches (`CondBr(_, t, t)` -> `Br(t)`), threading empty
    /// phi-free trampolines into phi-free targets, and coalescing
    /// single-predecessor unconditional chains (`a: Br(b)` into `a`).
    ///
    /// Keeping fallthrough blocks unified exposes cross-block [`LOADS`] reuse
    /// and [`BARRIERS`] coalescing on the next round and trims DXIL blocks.
    fn simplify_cfg(&mut self) -> bool {
        let n = self.blocks.len();
        if n <= 1 {
            return false;
        }
        let mut reached = self.reached();
        let mut pred_count = vec![0usize; n];
        for b in 0..n {
            if !reached[b] {
                continue;
            }
            for &s in successors(self.blocks[b].term).iter() {
                pred_count[s] += 1;
            }
        }
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut any_changed = false;
        let mut any_phi_replaced = false;

        loop {
            let mut round = false;

            // 1. Fold `CondBr(_, t, t)` -> `Br(t)` when every phi in `t`
            // agrees on a single incoming value for `b`.
            for b in 0..n {
                if !reached[b] {
                    continue;
                }
                let Some(Term::CondBr(_, t, f)) = self.blocks[b].term else {
                    continue;
                };
                if t != f {
                    continue;
                }
                let mut can_fold = true;
                for &p in &self.blocks[t].phis {
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        can_fold = false;
                        break;
                    };
                    let mut vals = incoming
                        .iter()
                        .filter(|&&(_, from)| from == b)
                        .map(|&(v, _)| resolve(&repl, v));
                    if let Some(first) = vals.next()
                        && !vals.all(|v| v == first)
                    {
                        can_fold = false;
                        break;
                    }
                }
                if !can_fold {
                    continue;
                }
                for &p in &self.blocks[t].phis {
                    if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                        let mut kept_one = false;
                        incoming.retain(|&(_, from)| {
                            if from == b {
                                if kept_one {
                                    return false;
                                }
                                kept_one = true;
                            }
                            true
                        });
                    }
                }
                self.blocks[b].term = Some(Term::Br(t));
                pred_count[t] -= 1;
                round = true;
                any_changed = true;
            }

            // 2. Coalesce single-predecessor unconditional fallthrough `a -> b`
            // first so chains stay anchored at their head block without an
            // extra predecessor scan.
            for a in 0..n {
                if !reached[a] {
                    continue;
                }
                while let Some(Term::Br(b)) = self.blocks[a].term {
                    if b == 0 || b == a || pred_count[b] != 1 {
                        break;
                    }
                    let mut phi_vals: Vec<(u32, V)> = Vec::new();
                    let mut ok = true;
                    for &p in &self.blocks[b].phis {
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            ok = false;
                            break;
                        };
                        let mut from_a = incoming
                            .iter()
                            .filter(|&&(_, from)| from == a)
                            .map(|&(v, _)| resolve(&repl, v));
                        let Some(first) = from_a.next() else {
                            ok = false;
                            break;
                        };
                        if !from_a.all(|v| v == first) {
                            ok = false;
                            break;
                        }
                        if let V::Inst(id) = first
                            && self.blocks[b].phis.contains(&id)
                        {
                            ok = false;
                            break;
                        }
                        phi_vals.push((p, first));
                    }
                    if !ok {
                        break;
                    }
                    for (p, v) in phi_vals {
                        repl[p as usize] = Some(v);
                        any_phi_replaced = true;
                    }
                    let b_body = std::mem::take(&mut self.blocks[b].body);
                    let b_term = self.blocks[b].term.take();
                    self.blocks[b].phis.clear();
                    self.blocks[a].body.extend(b_body);
                    self.blocks[a].term = b_term;
                    reached[b] = false;
                    pred_count[b] = 0;

                    let succs = successors(b_term);
                    for (idx, &s) in succs.iter().enumerate() {
                        if succs[..idx].contains(&s) {
                            continue;
                        }
                        for &q in &self.blocks[s].phis {
                            if let Op::Phi(incoming) = &mut self.insts[q as usize].op {
                                for (_, from) in incoming.iter_mut() {
                                    if *from == b {
                                        *from = a;
                                    }
                                }
                            }
                        }
                    }
                    round = true;
                    any_changed = true;
                }
            }

            // 3. Thread jumps through empty phi-free trampolines (`e: Br(t)`)
            // into phi-free targets `t` (`e != 0`, `t != e`).
            for e in 1..n {
                if !reached[e] {
                    continue;
                }
                if !self.blocks[e].phis.is_empty() || !self.blocks[e].body.is_empty() {
                    continue;
                }
                let Some(Term::Br(t)) = self.blocks[e].term else {
                    continue;
                };
                if t == e || !self.blocks[t].phis.is_empty() {
                    continue;
                }
                for p in 0..n {
                    if !reached[p] || p == e {
                        continue;
                    }
                    match self.blocks[p].term {
                        Some(Term::Br(dst)) if dst == e => {
                            self.blocks[p].term = Some(Term::Br(t));
                            pred_count[e] -= 1;
                            pred_count[t] += 1;
                        }
                        Some(Term::CondBr(c, mut a, mut b)) if a == e || b == e => {
                            if a == e {
                                a = t;
                                pred_count[e] -= 1;
                                pred_count[t] += 1;
                            }
                            if b == e {
                                b = t;
                                pred_count[e] -= 1;
                                pred_count[t] += 1;
                            }
                            self.blocks[p].term = Some(Term::CondBr(c, a, b));
                        }
                        _ => {}
                    }
                }
                debug_assert_eq!(pred_count[e], 0);
                reached[e] = false;
                self.blocks[e].term = None;
                pred_count[t] -= 1;
                round = true;
                any_changed = true;
            }

            if !round {
                break;
            }
        }

        if any_phi_replaced {
            for b in 0..n {
                if !reached[b] {
                    continue;
                }
                if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                    self.blocks[b].term = Some(Term::CondBr(resolve(&repl, c), t, f));
                }
            }
            let (blocks, insts) = (&self.blocks, &mut self.insts);
            for (b, blk) in blocks.iter().enumerate() {
                if !reached[b] {
                    continue;
                }
                for &i in blk.phis.iter().chain(&blk.body) {
                    map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
                }
            }
        }

        any_changed
    }

    /// Whether instruction `i` must stay whatever reads it.
    fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    /// Removes dead instructions and phis from reachable blocks and empties
    /// unreachable blocks (leaving function/global tables to [`Self::drop_dead`]).
    fn drop_dead_insts(&mut self) {
        let effects = self.effects();
        let reached = self.reached();
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if self.has_effect(&effects, i) {
                    mark(&mut live, &mut work, V::Inst(i));
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if reached[b] {
                blk.body.retain(|&i| live[i as usize]);
                blk.phis.retain(|&i| live[i as usize]);
            } else {
                blk.body.clear();
                blk.phis.clear();
            }
        }
    }

    /// [`DEAD`]: keeps the instructions with an effect, the branch
    /// conditions, and what they read, transitively; the rest leave their
    /// blocks. Blocks no branch reaches are emptied (they are not written).
    fn drop_dead(&mut self) {
        self.drop_dead_insts();
        self.drop_unused_functions();
        self.drop_unused_globals();
    }

    /// See [`Usage`]: over the blocks reached from the entry.
    pub(crate) fn usage(&self) -> Usage {
        let mut u = Usage::default();
        let reached = self.reached();
        let wide = |ty: Ty| self.types[ty.0 as usize] == TypeDef::Int(64);
        // The first field of a handle's annotation: its kind, with the UAV
        // bit; the second: the component type and count.
        let annotation = |h: V| -> Option<(i64, i64)> {
            let V::Inst(a) = h else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            if self.funcs[*f as usize].name != "dx.op.annotateHandle" {
                return None;
            }
            let V::Const(props) = *args.get(2)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
                return None;
            };
            match (
                &self.consts[fields[0] as usize].1,
                &self.consts[fields[1] as usize].1,
            ) {
                (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
                _ => None,
            }
        };
        for (_, blk) in self.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &i in blk.phis.iter().chain(&blk.body) {
                let inst = &self.insts[i as usize];
                u.int64 |= wide(inst.ty);
                for_each_operand(&inst.op, |v| u.int64 |= wide(self.type_of(v)));
                let Op::Call(f, args) = &inst.op else {
                    continue;
                };
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                if name.starts_with("wave") || name.starts_with("quad") {
                    u.wave_ops = true;
                } else if name == "createHandleFromHeap" {
                    match args.get(2).and_then(|&s| self.int_k(s)) {
                        Some((_, 0)) => u.heap_views = true,
                        _ => u.heap_samplers = true,
                    }
                } else if name == "annotateHandle" {
                    u.rovs |= annotation(V::Inst(i)).is_some_and(|(kind, _)| kind & 0x2000 != 0);
                } else if name.starts_with("atomic") && name.ends_with(".i64") {
                    u.atomic64 = true;
                } else if name == "allocateRayQuery" || name.starts_with("rayQuery_") {
                    u.raytracing_tier_1_1 = true;
                } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                    u.typed_uav_loads |= args.get(1).and_then(|&h| annotation(h)).is_none_or(
                        |(kind, components)| kind & 0x1000 != 0 && components >> 8 & 0xff > 1,
                    );
                }
            }
        }
        u
    }

    /// The DXIL validator rejects globals whose last use was removed, including
    /// group-shared exchange slots in unreachable blocks.
    fn drop_unused_globals(&mut self) {
        if self.globals.is_empty() {
            return;
        }
        let mut used = vec![false; self.globals.len()];
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Global(g) = v {
                        used[g as usize] = true;
                    }
                });
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Global(g)) = md {
                used[*g as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.globals.retain(|_| {
            old += 1;
            used[old - 1]
        });
        let renumber = |v: V| match v {
            V::Global(g) if used[g as usize] => V::Global(new[g as usize]),
            v => v,
        };
        for inst in &mut self.insts {
            map_operands(&mut inst.op, renumber);
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, v) = md {
                *v = renumber(*v);
            }
        }
    }

    /// Declarations no remaining call names leave the module (the validator
    /// refuses an external function nothing uses); the others keep their
    /// order, so `main` stays function 0.
    fn drop_unused_functions(&mut self) {
        let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Op::Call(f, _) = self.insts[i as usize].op {
                    used[f as usize] = true;
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                used[*f as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.funcs.retain(|_| {
            old += 1;
            used[old - 1]
        });
        self.func_ids = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i as u32))
            .collect();
        // Instructions that left their block keep a stale number: nothing
        // reads them again.
        for inst in &mut self.insts {
            if let Op::Call(f, _) = &mut inst.op
                && used[*f as usize]
            {
                *f = new[*f as usize];
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                *f = new[*f as usize];
            }
        }
    }
}

#[cfg(test)]
mod tests;
