use super::*;

impl<'a> Lower<'a> {
pub(super) fn wave_wide(&mut self, b: usize, when: Bool) -> Result<V, Why> {
    const WHY: Why = "a wave-wide branch where not every lane runs";
    let any = self.x.st.wave_any.get(b).copied().flatten().ok_or("a wave-wide branch on a scalar condition")?;
    if self.x.st.host_wide.contains(&b) {
        // A loop's branch each host wave takes for itself: the host wave's own answer.
        // Its lanes then leave the loop together and are one wave behind it. A host wave
        // whose lanes are all done goes on while the other half of its console wave
        // still loops: the console would run the loop's code with those lanes off, which
        // changes nothing of theirs.
        let c = self.cur;
        let mine = self.boolean(when, c)?;
        let i1t = self.s.t.i1;
        self.s.flags |= flags::WAVE_OPS;
        let (name, code) = if any { ("waveAnyTrue", 113) } else { ("waveAllTrue", 114) };
        return Ok(self.s.op(c, name, Attr::NoUnwind, i1t, code, &[mine]));
    }
    if self.exchange.is_none() && self.halves.is_none() && self.console_lanes && self.mask_data == MaskData::Console {
        // The host's waves are the console's: the wave's own answer. The lanes that are
        // elsewhere have no bit set, as on the console, so "some lane" needs no one but
        // the lanes here, and "every lane's bit is clear" is true of the others anyway.
        let c = self.cur;
        let mut mine = self.boolean(when, c)?;
        if let Some(active) = self.partial_active {
            mine = if any {
                self.s.m.bin(c, Bin::And, mine, active)
            } else {
                let t = self.s.m.bool(true);
                let off = self.s.m.bin(c, Bin::Xor, active, t);
                self.s.m.bin(c, Bin::Or, mine, off)
            };
        }
        let i1t = self.s.t.i1;
        self.s.flags |= flags::WAVE_OPS;
        let (name, code) = if any { ("waveAnyTrue", 113) } else { ("waveAllTrue", 114) };
        return Ok(self.s.op(c, name, Attr::NoUnwind, i1t, code, &[mine]));
    }
    if self.local || !self.exchange.as_ref().is_some_and(|e| !e.1) {
        return Err(WHY);
    }
    if !self.all_lanes(b) {
        need(b);
        return Err(WHY);
    }
    let c = self.cur;
    let mine = self.boolean(when, c)?;
    // what the halves exchange is "some lane speaks against" either way (for `any`:
    // some lane's `when` holds; else: some lane's does not), so a half with no lane says
    // nothing
    let mut set = if any {
        mine
    } else {
        let t = self.s.m.bool(true);
        self.s.m.bin(c, Bin::Xor, mine, t)
    };
    if let Some(active) = self.partial_active {
        set = self.s.m.bin(c, Bin::And, set, active);
    }
    let (i1t, i32t) = (self.s.t.i1, self.s.t.i32);
    let some = self.s.op(c, "waveAnyTrue", Attr::NoUnwind, i1t, 113, &[set]);
    self.s.flags |= flags::WAVE_OPS;
    let some = self.s.m.cast(c, Cast::ZExt, some, i32t);
    let (lo, hi) = self.exchange_halves(c, some)?;
    let c = self.cur;
    let both = self.s.m.bin(c, Bin::Or, lo, hi);
    let z = self.s.m.i32(0);
    Ok(self.s.m.cmp(c, if any { pred::NE } else { pred::EQ }, both, z))
}

/// Whether every lane runs IR block `b` (always true without `exchange`).
pub(super) fn all_lanes(&self, b: usize) -> bool {
    self.exchange.as_ref().is_none_or(|(_, _, all)| all.get(b).copied().unwrap_or(false))
}

/// This lane's bit of the mask `lo`, `hi` (wave64).
pub(super) fn lane_bit(&mut self, at: usize, lo: V, hi: Option<V>) -> V {
    self.s.flags |= flags::WAVE_OPS;
    let lane = if self.exchange.is_some() || self.halves.is_some() {
        self.console_lane()
    } else {
        self.s.op(at, "waveGetLaneIndex", Attr::ReadOnly, self.s.t.i32, 111, &[])
    };
    let (k31, k32, one, z) = (
        self.s.m.i32(31),
        self.s.m.i32(32),
        self.s.m.i32(1),
        self.s.m.i32(0),
    );
    let word = match hi {
        Some(hi) => {
            let low = self.s.m.cmp(at, pred::IULT, lane, k32);
            self.s.m.select(at, low, lo, hi)
        }
        None => lo,
    };
    let sh = self.s.m.bin(at, Bin::And, lane, k31);
    let t = self.s.m.bin(at, Bin::LShr, word, sh);
    let t = self.s.m.bin(at, Bin::And, t, one);
    self.s.m.cmp(at, pred::NE, t, z)
}

/// The value of the high dword of the wave64 register pair whose low
/// dword holds `lo` (none in wave32).
pub(super) fn pair_high(&self, lo: Value) -> Option<Value> {
    if !self.x.native.wave64 {
        return None;
    }
    let p = self.x.p;
    let pick = |reg: Reg| match reg {
        Reg::S(c) => Some(Reg::S(c + 1)),
        _ => None,
    };
    if let Some(&(reg, _)) = p.inputs.iter().find(|i| i.1 == lo) {
        let h = pick(reg)?;
        return p.inputs.iter().find(|i| i.0 == h).map(|i| i.1);
    }
    if let Some(&(b, i)) = self.phi_at.get(&lo) {
        let h = pick(p.blocks[b].phis[i].reg)?;
        return p.blocks[b]
            .phis
            .iter()
            .find(|q| q.reg == h)
            .map(|q| q.value);
    }
    let b = *self.def_block.get(&lo)?;
    let inst = p.blocks[b]
        .insts
        .iter()
        .find(|i| i.writes.iter().any(|w| w.1 == lo))?;
    let &(reg, _) = inst.writes.iter().find(|w| w.1 == lo)?;
    inst.write(pick(reg)?)
}

/// Code that depends on the lane layout: wave operations, and in compute
/// the console's wave size (lanes are thread ids in group order there).
/// Pixel lanes match only within a quad.
pub(super) fn cross_lane(&mut self, quad: bool) -> Result<(), Why> {
    if self.s.mesh.is_some() {
        // shortcut: no wave size for mesh shaders in SM 6.6, so host
        // lanes cannot follow the console's; emulate through group-shared
        // memory if mesh programs turn out to need these.
        return Err("a cross-lane operation in a mesh shader");
    }
    if self.s.pixel
        && quad
        && !quad_divergent_on()
        && !all_lane_blocks(self.x.st).is_some_and(|all| all[self.cur_ir])
    {
        return Err("a pixel quad read inside divergent control flow");
    }
    if self.s.threads.is_none() && !(quad && self.s.pixel) {
        return Err("a cross-lane operation outside compute");
    }
    debug_assert!(self.s.threads.is_none() || self.console_lanes);
    self.s.flags |= flags::WAVE_OPS;
    Ok(())
}

/// Component `c` of the thread id in the group. With console lanes, the
/// thread is relabelled so that its host lane is its console lane: the
/// flat id is the wave's first lane's, rounded down to the wave size,
/// plus the lane index. (A bijection while each host wave holds a
/// wave-aligned run of flat ids, as the console's waves do.)
pub(super) fn thread_id(&mut self, c: u8) -> Val {
    if !self.console_lanes {
        return self.compute_id("threadIdInGroup.i32", 95, c);
    }
    let [x, y, _] = self.s.threads.expect("compute");
    let e = self.s.entry;
    let f = self.console_thread();
    self.s.flags |= flags::WAVE_OPS;
    let (xk, yk, xy) = (self.s.m.i32(x), self.s.m.i32(y), self.s.m.i32(x * y));
    Val::I32(match c {
        0 => self.s.m.bin(e, Bin::URem, f, xk),
        1 => {
            let t = self.s.m.bin(e, Bin::UDiv, f, xk);
            self.s.m.bin(e, Bin::URem, t, yk)
        }
        _ => self.s.m.bin(e, Bin::UDiv, f, xy),
    })
}

/// Mesh: the counts and the primitives no lane exports. The console's
/// counts come from one lane's allocation request, which DXIL cannot
/// express (one call, dominating every output write).
// shortcut: the counts are the declared maxima and each lane first culls
// its primitive (all indices 0, zero area), so primitives past the
// program's count are culled and vertices past it unused; this costs
// the host the unused vertex and primitive slots. Pass the program's own
// counts if that shows in frame time.
pub(super) fn mesh_prologue(&mut self, mut mesh: super::shader::Mesh) -> Result<(), Why> {
    let threads = self.s.threads.expect("mesh")[0];
    if mesh.topology != 2 {
        return Err("a mesh shader not drawing triangles");
    }
    if threads > 128 || mesh.max_vertices > 256 || mesh.max_primitives > 256 {
        return Err("a mesh shader beyond the host's limits");
    }
    // D3D12 caps the outputs of the declared maxima at 32 KiB. Lane n
    // writes only vertex n and primitive n, so maxima past the lanes are
    // never reached: they come down to the lane count when the outputs
    // do not fit.
    use super::container::{MESH_OUTPUT_LIMIT, mesh_output_bytes};
    let (outputs, prims) = (&self.s.outputs, &self.s.prims);
    let fits = |m: super::shader::Mesh| {
        mesh_output_bytes(outputs, prims, m.max_vertices, m.max_primitives) <= MESH_OUTPUT_LIMIT
    };
    if !fits(mesh) {
        mesh.max_vertices = mesh.max_vertices.min(threads);
        mesh.max_primitives = mesh.max_primitives.min(threads);
        // shortcut: outputs past the cap even at the lane count are
        // still emitted with the lower maxima (drivers take them);
        // refuse them here if one hangs.
        // Experiment (`VICTORY_MESH_OUTPUT_STRICT=1`): they are refused.
        if !fits(mesh) && std::env::var_os("VICTORY_MESH_OUTPUT_STRICT").is_some() {
            return Err("a mesh shader whose outputs pass the host's 32 KiB");
        }
        self.s.mesh = Some(mesh);
    }
    let e = self.s.entry;
    let void = self.s.t.void;
    let (v, p) = (
        self.s.m.i32(mesh.max_vertices),
        self.s.m.i32(mesh.max_primitives),
    );
    self.s
        .op(e, "setMeshOutputCounts", Attr::NoUnwind, void, 168, &[v, p]);
    let flat = self.mesh_thread();
    let z = self.s.m.i32(0);
    // Every primitive of the declared count starts culled, also those
    // past the lanes (a count of 256 with 128 lanes): lane n culls
    // primitives n, n + lanes, ... The host draws all it was promised,
    // and one never written has whatever indices its memory held: long
    // triangles over the whole target, each pixel of them shaded.
    let passes = mesh.max_primitives.div_ceil(threads.max(1));
    for pass in 0..passes {
        let index = if pass == 0 {
            flat
        } else {
            let past = self.s.m.i32(pass * threads);
            self.s.m.bin(self.cur, Bin::Add, flat, past)
        };
        let guard = ((pass + 1) * threads > mesh.max_primitives)
            .then(|| self.s.m.cmp(self.cur, pred::IULT, index, p));
        let at = self.begin_guarded(guard);
        self.s.op(
            self.cur,
            "emitIndices",
            Attr::NoUnwind,
            void,
            169,
            &[index, z, z, z],
        );
        self.end_guarded(at, &[]);
    }
    Ok(())
}

/// Mesh: the thread's index in the group, which is its vertex and
/// primitive index.
pub(super) fn mesh_thread(&mut self) -> V {
    if let Some(f) = self.flat {
        return f;
    }
    let e = self.s.entry;
    let f = self.s.op(
        e,
        "flattenedThreadIdInGroup.i32",
        Attr::ReadNone,
        self.s.t.i32,
        96,
        &[],
    );
    self.flat = Some(f);
    f
}

/// The console wave size.
pub(super) fn wave(&self) -> u32 {
    if self.x.native.wave64 { 64 } else { 32 }
}

pub(super) fn lane_index(&mut self) -> V {
    if self.s.mesh.is_some() {
        // The console's lane: mesh code reads no other lanes, so host
        // waves need not match the console's.
        let f = self.mesh_thread();
        let m = self.s.m.i32(self.wave() - 1);
        return self.s.m.bin(self.s.entry, Bin::And, f, m);
    }
    self.s.op(
        self.cur,
        "waveGetLaneIndex",
        Attr::ReadOnly,
        self.s.t.i32,
        111,
        &[],
    )
}

/// `x` of lane `src` (in this lane's quad) through quad reads, whose
/// lane must be a constant.
pub(super) fn quad_pick(&mut self, x: V, src: V) -> V {
    self.s.flags |= flags::WAVE_OPS;
    let c = self.cur;
    let three = self.s.m.i32(3);
    let q = self.s.m.bin(c, Bin::And, src, three);
    let mut r = x;
    for n in 0..4 {
        let kn = self.s.m.i32(n);
        let read = self.s.op(
            c,
            "quadReadLaneAt.i32",
            Attr::NoUnwind,
            self.s.t.i32,
            122,
            &[x, kn],
        );
        let is = self.s.m.cmp(c, pred::EQ, q, kn);
        r = self.s.m.select(c, is, read, r);
    }
    r
}

/// Whether a quad-local read takes its lane with the host's quad
/// operations: in a pixel program always. Lanes of a quad the primitive
/// does not cover, or that were discarded, are helpers on the host;
/// wave reads leave those out (AMD gives 0 from them), quad reads are
/// what reaches them.
pub(super) fn helpers_read(&self, quad: bool) -> bool {
    quad && self.s.pixel
}

/// `x` of the lane of this lane's quad that `lanes` names for each of
/// the quad's four, by the host's quad operations.
pub(super) fn quad_read(&mut self, x: V, lanes: [u8; 4]) -> V {
    self.s.flags |= flags::WAVE_OPS;
    let c = self.cur;
    let i32t = self.s.t.i32;
    if lanes == [0, 1, 2, 3] {
        return x;
    }
    // One lane for all.
    if lanes.iter().all(|&l| l == lanes[0]) {
        let n = self.s.m.i32(lanes[0].into());
        let r = self.s.op(
            c,
            "quadReadLaneAt.i32",
            Attr::NoUnwind,
            i32t,
            122,
            &[x, n],
        );
        return self.quad_read_guarded(x, r, lanes);
    }
    // Else each lane's own, its neighbour across in x (1) or y (2), or
    // the diagonal one (3).
    let across = |i: usize| i as u8 ^ lanes[i];
    let mut r = None;
    for by in 0..4u8 {
        if !(0..4).any(|i| across(i) == by) {
            continue;
        }
        let read = if by == 0 {
            x
        } else {
            // QuadReadAcrossX, Y, Diagonal.
            let kind = self.s.m.i8(by - 1);
            self.s
                .op(c, "quadOp.i32", Attr::NoUnwind, i32t, 123, &[x, kind])
        };
        r = Some(match r {
            None => read,
            Some(r) => {
                let mut here = self.s.m.bool(false);
                let lane = self.lane_index();
                let three = self.s.m.i32(3);
                let at = self.s.m.bin(c, Bin::And, lane, three);
                for i in (0..4).filter(|&i| across(i) == by) {
                    let k = self.s.m.i32(i as u32);
                    let is = self.s.m.cmp(c, pred::EQ, at, k);
                    here = self.s.m.bin(c, Bin::Or, here, is);
                }
                self.s.m.select(c, here, read, r)
            }
        });
    }
    let r = r.unwrap_or(x);
    self.quad_read_guarded(x, r, lanes)
}

/// In divergent control flow ([`quad_divergent_on`]), `r` (the quad read of `x`) where the
/// lane it reads runs this code on the host, else this lane's own `x`. A lane of the quad that
/// took the other way gives the host's leftover there: as a derivative's other half that was
/// a garbage normal or mip, and the bloom spread the bright or NaN pixels over the screen
/// (the sun's glare). Its own value makes that derivative 0. A helper lane is not in the
/// host's ballot, so a read of one in such code takes its own value too.
pub(super) fn quad_read_guarded(&mut self, x: V, r: V, lanes: [u8; 4]) -> V {
    if !self.s.pixel || all_lane_blocks(self.x.st).is_some_and(|all| all[self.cur_ir]) {
        return r;
    }
    let c = self.cur;
    let i32t = self.s.t.i32;
    let host_lane = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
    let (three, one, not3) = (self.s.m.i32(3), self.s.m.i32(1), self.s.m.i32(!3));
    let pattern = lanes.iter().enumerate().fold(0u32, |p, (i, &l)| p | u32::from(l) << (2 * i));
    let pattern = self.s.m.i32(pattern);
    let pos = self.s.m.bin(c, Bin::And, host_lane, three);
    let sh = self.s.m.bin(c, Bin::Shl, pos, one);
    let pick = self.s.m.bin(c, Bin::LShr, pattern, sh);
    let pick = self.s.m.bin(c, Bin::And, pick, three);
    let base = self.s.m.bin(c, Bin::And, host_lane, not3);
    let src = self.s.m.bin(c, Bin::Or, base, pick);
    let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
    let yes = self.s.m.bool(true);
    let ballot = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[yes]);
    let (lo, hi) = (self.s.m.extract(c, ballot, 0), self.s.m.extract(c, ballot, 1));
    let ok = self.lane_bit_of(c, src, lo, hi);
    self.s.m.select(c, ok, r, x)
}

/// `x` in the first lane of this host wave where `guard` holds, and whether it has such a
/// lane: the console reads the first lane of EXEC, and a lane that got here with EXEC clear
/// (a guard, not a branch) is not one. With none, `x` of the wave's first lane here.
///
/// A helper lane of a pixel shader takes its own value: the console's whole-quad mode has
/// helper lanes in EXEC, so a waterfall loop serves them too, and the host's wave operations
/// leave them out. Once only helper lanes are left in such a loop none of them ever matched:
/// they ran to the iteration limit, and left with no sample for their quad's derivatives,
/// along every triangle's edges (upstream #908, the fix of #1733 for this tree's form).
pub(super) fn first_lane(&mut self, x: V, guard: Option<V>) -> (V, V) {
    let (first, any) = self.first_live_lane(x, guard);
    if !self.s.pixel || !super::helper_own() {
        return (first, any);
    }
    let helper = self.helper_lane();
    let c = self.cur;
    let yes = self.s.m.bool(true);
    (self.s.m.select(c, helper, x, first), self.s.m.select(c, helper, yes, any))
}

/// Whether this lane of a pixel shader is a helper lane.
pub(super) fn helper_lane(&mut self) -> V {
    let i1t = self.s.t.i1;
    self.s.op(self.cur, "isHelperLane.i1", Attr::ReadOnly, i1t, 221, &[])
}

pub(super) fn first_live_lane(&mut self, x: V, guard: Option<V>) -> (V, V) {
    let c = self.cur;
    let i32t = self.s.t.i32;
    self.s.flags |= flags::WAVE_OPS;
    let first = self.s.op(c, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[x]);
    let Some(g) = guard else {
        return (first, self.s.m.bool(true));
    };
    let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
    let r = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[g]);
    let (lo, hi) = (self.s.m.extract(c, r, 0), self.s.m.extract(c, r, 1));
    let (z, k32) = (self.s.m.i32(0), self.s.m.i32(32));
    // FirstbitLo (dx.op 32): the lowest set bit
    let flo = self.s.op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[lo]);
    let fhi = self.s.op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[hi]);
    let fhi = self.s.m.bin(c, Bin::Add, fhi, k32);
    let in_lo = self.s.m.cmp(c, pred::NE, lo, z);
    let in_hi = self.s.m.cmp(c, pred::NE, hi, z);
    let any = self.s.m.bin(c, Bin::Or, in_lo, in_hi);
    let lane = self.s.m.select(c, in_lo, flo, fhi);
    // no lane in EXEC: read this lane (one that is here); the read is not used
    let me = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
    let lane = self.s.m.select(c, any, lane, me);
    let at = self.read_lane(x, lane);
    (self.s.m.select(c, any, at, first), any)
}

/// Bit `lane` (host wave lane index 0..63) of the host ballot `lo`, `hi`.
pub(super) fn lane_bit_of(&mut self, at: usize, lane: V, lo: V, hi: V) -> V {
    let (k31, k32, one, z) = (
        self.s.m.i32(31),
        self.s.m.i32(32),
        self.s.m.i32(1),
        self.s.m.i32(0),
    );
    let low = self.s.m.cmp(at, pred::IULT, lane, k32);
    let word = self.s.m.select(at, low, lo, hi);
    let sh = self.s.m.bin(at, Bin::And, lane, k31);
    let t = self.s.m.bin(at, Bin::LShr, word, sh);
    let t = self.s.m.bin(at, Bin::And, t, one);
    self.s.m.cmp(at, pred::NE, t, z)
}

/// Whether `src` is active under the current `EXEC` mask (`guard` for
/// straight-line narrowing, plus the host wave's live lanes for
/// branch-structurised control flow). For pixel quad ops (only lowered in
/// convergent blocks where `all_lane_blocks` holds), returns `None` when
/// `guard` is `None` so WQM helper lanes remain active (`waveActiveBallot`
/// excludes helper lanes in DXIL).
pub(super) fn src_lane_active(
    &mut self,
    src: V,
    guard: Option<V>,
    mesh_quad: bool,
    quad_lanes: Option<[u8; 4]>,
) -> Option<V> {
    let c = self.cur;
    if self.s.pixel {
        let g = guard?;
        let (one, zero) = (self.s.m.i32(1), self.s.m.i32(0));
        let active_i32 = self.s.m.select(c, g, one, zero);
        let picked = match quad_lanes {
            Some(lanes) => self.quad_read(active_i32, lanes),
            None => self.quad_pick(active_i32, src),
        };
        return Some(self.s.m.cmp(c, pred::NE, picked, zero));
    }
    let bit = guard.unwrap_or_else(|| self.s.m.bool(true));
    let i32t = self.s.t.i32;
    let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
    let ballot = self
        .s
        .op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[bit]);
    self.s.flags |= flags::WAVE_OPS;
    let (lo, hi) = (
        self.s.m.extract(c, ballot, 0),
        self.s.m.extract(c, ballot, 1),
    );
    let ballot_lane = if mesh_quad {
        let host_lane = self
            .s
            .op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let (not3, three) = (self.s.m.i32(!3), self.s.m.i32(3));
        let base = self.s.m.bin(c, Bin::And, host_lane, not3);
        let q = self.s.m.bin(c, Bin::And, src, three);
        self.s.m.bin(c, Bin::Or, base, q)
    } else {
        src
    };
    Some(self.lane_bit_of(c, ballot_lane, lo, hi))
}

pub(super) fn read_lane(&mut self, x: V, lane: V) -> V {
    self.s.op(
        self.cur,
        "waveReadLaneAt.i32",
        Attr::NoUnwind,
        self.s.t.i32,
        117,
        &[x, lane],
    )
}

/// The float value of a register value.
/// The value an image store at `inst` writes to all four channels from
/// VGPRs `reg..reg + 4`, if it is one word assembled from bit fields
/// (through plain `v_mov_b32` copies): see the store's notes.
pub(super) fn packed_word(&self, inst: &Inst, reg: u16) -> Option<Value> {
    let writer = |v: Value| {
        self.x.p.blocks.iter().flat_map(|b| &b.insts).find(|i| i.writes.iter().any(|w| w.1 == v))
    };
    // Through copies to the value first computed.
    let source = |mut v: Value| {
        for _ in 0..8 {
            let Some(w) = writer(v) else { return v };
            let Fields::Valu(f) = &w.fields else { return v };
            match (w.name(), f.src.first()) {
                ("v_mov_b32", Some(&Operand::Vector { reg, .. })) => match w.read(Reg::V(reg)) {
                    Some(from) => v = from,
                    None => return v,
                },
                _ => return v,
            }
        }
        v
    };
    let first = source(inst.read(Reg::V(reg))?);
    for k in 1..4u16 {
        if source(inst.read(Reg::V(reg + k))?) != first {
            return None;
        }
    }
    const ASSEMBLY: [&str; 7] =
        ["v_or_b32", "v_or3_b32", "v_lshl_or_b32", "v_and_or_b32", "v_bfi_b32", "v_perm_b32", "v_alignbit_b32"];
    ASSEMBLY.contains(&writer(first)?.name()).then_some(first)
}

pub(super) fn float_of(&mut self, v: Value) -> Result<V, Why> {
    if let Some(&f) = self.floats.get(&v) {
        return Ok(f);
    }
    let x = self.i32_of(v)?;
    Ok(self.as_float(x))
}

/// The values of VGPRs `reg..reg + n` as `inst` reads them.
pub(super) fn vgprs(&mut self, inst: &Inst, op: &Operand, n: u8) -> Result<Vec<V>, Why> {
    let Operand::Vector { reg, .. } = *op else {
        return Err("a vector operand");
    };
    (0..n)
        .map(|k| {
            let v = inst.read(Reg::V(reg + u16::from(k))).ok_or("an unread operand")?;
            self.i32_of(v)
        })
        .collect()
}

/// An LDS write (instruction `i` of block `b`) that is the thread group's set-up of its
/// shared memory: constants to a constant address, under `v_cmpx_eq_u32 exec, 0, <the
/// thread's place in its group>`, so by the group's first thread alone. Gives that
/// thread's test and (byte address, constant) per dword written.
///
/// The console runs it only if the first thread's lane still runs there: a group whose
/// first thread has left (its pixel is not water, say) starts from what the group before
/// it left in LDS, which on the console is the neighbouring tile's sane values and on a
/// PC card is anything. Seen in `water_shading:CS_TransmissionVolumetrics_Tiled`
/// (the game, build 1.0.2.1, capture water3, RTX 4070 SUPER): it keeps the tile's least and
/// greatest depth in LDS, set to "none yet" by thread (0,0) after the lanes off the water
/// have left; of 124 tiles whose first pixel was not water 71 wrote nothing (dark slabs
/// on the water along the horizon and beside rocks, plants and hulls), of 3,250 others
/// none. Here the first thread always sets it up (`VICTORY_LDS_FIRST_INIT=0`: as the
/// console, only if its lane runs): the tile then works from its own depths alone.
pub(super) fn first_thread_init(
    &mut self,
    b: usize,
    i: usize,
    addr: Option<&Operand>,
    data: &[Operand],
    elements: &[(u32, u32)],
) -> Option<(V, Vec<(u32, u32)>)> {
    if std::env::var("VICTORY_LDS_FIRST_INIT").is_ok_and(|v| v.trim() == "0") {
        return None;
    }
    let StageIo::Cs(cs) = self.x.native.io else { return None };
    let p = self.x.p;
    let insts = &p.blocks[b].insts;
    // the compare that left EXEC as it is at the write
    let j = (0..i).rev().find(|&j| insts[j].write(Reg::S(EXEC)).is_some())?;
    let Fields::Valu(cmp) = &insts[j].fields else { return None };
    if insts[j].name() != "v_cmpx_eq_u32" {
        return None;
    }
    let place = match cmp.src.as_slice() {
        [Operand::Const(128), Operand::Vector { reg, .. }] | [Operand::Vector { reg, .. }, Operand::Const(128)] => {
            insts[j].read(Reg::V(*reg))?
        }
        _ => return None,
    };
    // ... of the thread's place: its x, or x | y (| z), as the program entered with them
    let input = |v: Value| p.inputs.iter().find(|i| i.1 == v).and_then(|i| match i.0 {
        Reg::V(c @ 0..=2) => u8::try_from(c).ok(),
        _ => None,
    });
    let mut parts: Vec<u8> = Vec::new();
    let mut open = vec![place];
    while let Some(v) = open.pop() {
        if let Some(c) = input(v) {
            parts.push(c);
            continue;
        }
        let made = p.blocks.iter().flat_map(|blk| &blk.insts).find(|k| k.writes.iter().any(|w| w.1 == v))?;
        let Fields::Valu(or) = &made.fields else { return None };
        if made.name() != "v_or_b32" || or.sdwa.is_some() || or.dpp.is_some() {
            return None;
        }
        for op in &or.src {
            let Operand::Vector { reg, .. } = op else { return None };
            open.push(made.read(Reg::V(*reg))?);
        }
        if parts.len() + open.len() > 3 {
            return None;
        }
    }
    // (every dimension of the group that has more than one thread is tested)
    if (0..3u8).any(|c| cs.threads[usize::from(c)] > 1 && !parts.contains(&c)) {
        return None;
    }
    // the address and what is written: constants moved in since the compare
    let constant = |op: &Operand| -> Option<u32> {
        let Operand::Vector { reg, .. } = *op else { return None };
        let k = (j + 1..i).rev().find(|&k| insts[k].write(Reg::V(reg)).is_some())?;
        let Fields::Valu(mov) = &insts[k].fields else { return None };
        if insts[k].name() != "v_mov_b32" || mov.sdwa.is_some() || mov.dpp.is_some() {
            return None;
        }
        match mov.src.as_slice() {
            [Operand::Const(c)] => crate::resource::inline(*c),
            [Operand::Literal(x)] => Some(*x),
            _ => None,
        }
    };
    let at = constant(addr?)?;
    let mut out = Vec::new();
    for (e, &(off, w)) in elements.iter().enumerate() {
        if w != 1 {
            return None;
        }
        let bytes = at.checked_add(off)?;
        if bytes % 4 != 0 || bytes / 4 >= cs.lds_bytes() / 4 {
            return None;
        }
        out.push((bytes, constant(data.get(e)?)?));
    }
    // the first thread: every coordinate is 0, so its index in the group is
    let flat = if self.console_lanes {
        self.s.flags |= flags::WAVE_OPS;
        self.console_thread()
    } else {
        let (e, i32t) = (self.s.entry, self.s.t.i32);
        self.s.op(e, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[])
    };
    let (c, zero) = (self.cur, self.s.m.i32(0));
    Some((self.s.m.cmp(c, pred::EQ, flat, zero), out))
}

pub(super) fn lane(&mut self, inst: &Inst, value: Option<bool>) {
    let b = self.s.m.bool(value == Some(true));
    self.lane_bits_for(inst, b);
}

pub(super) fn lane_bits_for(&mut self, inst: &Inst, r: V) {
    let Fields::Valu(v) = &inst.fields else {
        return;
    };
    let code = if inst.name().starts_with("v_cmpx") {
        Some(EXEC)
    } else {
        match v.dst {
            Some(Operand::Scalar { code, .. }) => Some(code),
            _ => None,
        }
    };
    if let Some(lo) = code.and_then(|c| inst.write(Reg::S(c))) {
        self.lane_bits.insert(lo, r);
    }
    for &(_, w) in &inst.writes {
        self.vals
            .entry(w)
            .or_insert(Val::Missing("a lane mask read as data"));
    }
}

/// `x` (an f16 in the low bits) as the low half of VGPR `reg`: 16-bit
/// results keep the register's high half (GFX10).
pub(super) fn low_half(&mut self, inst: &Inst, reg: u16, x: V) -> V {
    let c = self.cur;
    let old = match inst.read(Reg::V(reg)).map(|o| self.i32_of(o)) {
        Some(Ok(o)) => o,
        _ => self.s.m.i32(0),
    };
    let (high, low) = (self.s.m.i32(0xFFFF_0000), self.s.m.i32(0xFFFF));
    let old = self.s.m.bin(c, Bin::And, old, high);
    let x = self.s.m.bin(c, Bin::And, x, low);
    self.s.m.bin(c, Bin::Or, old, x)
}
}
