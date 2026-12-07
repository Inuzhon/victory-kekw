use super::*;

/// [`LdsOrder`] of `p`: the program cut at its `s_barrier`s into pieces joined by the edges
/// between blocks; an access is ordered when a plain write stands in a piece it can reach or
/// be reached from (or it is a plain write that can reach itself or another access).
pub(crate) fn lds_order(p: &crate::ir::Program, st: &Structured) -> LdsOrder {
    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Read,
        Write,
        Atomic,
    }
    let n = st.exits.len().min(p.blocks.len());
    // pieces: per block, the barriers' places; piece k of block b lies after its k-th barrier
    let mut first = vec![0usize; n + 1];
    for b in 0..n {
        let barriers = p.blocks[b].insts.iter().filter(|i| i.name() == "s_barrier").count();
        first[b + 1] = first[b] + barriers + 1;
    }
    let pieces = first[n];
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); pieces];
    let mut accesses: Vec<Vec<(usize, usize, Kind)>> = vec![Vec::new(); pieces];
    for b in 0..n {
        let mut k = first[b];
        for (i, inst) in p.blocks[b].insts.iter().enumerate() {
            let name = inst.name();
            if name == "s_barrier" {
                k += 1;
                continue;
            }
            if !matches!(inst.fields, Fields::Ds { gds: false, .. }) || name.starts_with("ds_swizzle") || name.contains("permute") {
                continue;
            }
            let kind = if name.starts_with("ds_read") {
                Kind::Read
            } else if name.starts_with("ds_write") {
                Kind::Write
            } else {
                Kind::Atomic
            };
            accesses[k].push((b, i, kind));
        }
        let last = first[b + 1] - 1;
        let to: Vec<usize> = match st.exits[b] {
            LaneExit::Jump(t) => vec![t],
            LaneExit::Branch { taken, not_taken, .. } => vec![taken, not_taken],
            LaneExit::End => Vec::new(),
            // (anywhere: every access stays ordered)
            LaneExit::Indirect => return LdsOrder::default(),
        };
        succ[last].extend(to.into_iter().filter(|&t| t < n).map(|t| first[t]));
    }
    let mut pred: Vec<Vec<usize>> = vec![Vec::new(); pieces];
    for (a, s) in succ.iter().enumerate() {
        for &t in s {
            pred[t].push(a);
        }
    }
    // the pieces reachable from each (`next`) and reaching it, itself only on a cycle
    let reach = |edges: &Vec<Vec<usize>>, from: usize| -> Vec<bool> {
        let mut seen = vec![false; pieces];
        let mut stack = edges[from].clone();
        while let Some(x) = stack.pop() {
            if !seen[x] {
                seen[x] = true;
                stack.extend(edges[x].iter().copied());
            }
        }
        seen
    };
    let mut out = LdsOrder::default();
    for k in 0..pieces {
        if accesses[k].is_empty() {
            continue;
        }
        let (fwd, bwd) = (reach(&succ, k), reach(&pred, k));
        let near: Vec<&(usize, usize, Kind)> = (0..pieces)
            .filter(|&x| x == k || fwd[x] || bwd[x])
            .flat_map(|x| accesses[x].iter())
            .collect();
        let writes = near.iter().any(|a| a.2 == Kind::Write);
        let atomics = near.iter().any(|a| a.2 == Kind::Atomic);
        // (on a cycle, and nothing but atomics in it and in what leads to it)
        if fwd[k] && (0..pieces).filter(|&x| x == k || bwd[x]).flat_map(|x| accesses[x].iter()).all(|a| a.2 == Kind::Atomic) {
            out.looped.extend(accesses[k].iter().map(|a| (a.0, a.1)));
        }
        for &(b, i, kind) in &accesses[k] {
            let ordered = match kind {
                Kind::Read | Kind::Atomic => writes,
                Kind::Write => fwd[k] || near.iter().any(|a| (a.0, a.1) != (b, i)),
            };
            if !ordered {
                out.unordered.insert((b, i));
                if kind == Kind::Read && atomics {
                    out.unstable.insert((b, i));
                }
            }
        }
    }
    out
}

/// LDS accesses of a console wave run as two host waves, where some sit in blocks that only
/// some lanes run (`all` is [`all_lane_blocks`]): per IR block, whether the host waves meet (a
/// group barrier) at its start and before its exit (`Err` with the specific [`crate::emit::lds::Refusal`]
/// if barriers cannot keep order).
/// Delegates to [`crate::emit::lds::analyze`] for hazard/disjointness/lane-privacy proof.
pub(crate) fn lds_analyze(
    p: &crate::ir::Program,
    st: &Structured,
    io: &crate::io::Io,
    res: &crate::resource::Resources,
    cs: crate::native::ComputeIo,
    all: &[bool],
    unordered: &HashSet<(usize, usize)>,
) -> Result<Vec<(bool, bool)>, crate::emit::lds::Refusal> {
    crate::emit::lds::analyze(p, st, io, res, cs, all, unordered)
}

/// The value an LDS dword must start with for the atomic `name` to accumulate into it (`min`
/// of everything with `u32::MAX`, `max` with `0`, ...): `None` for an operation that is not
/// such an accumulation.
pub(crate) fn accumulator_identity(name: &str) -> Option<u32> {
    Some(match name.replace("_rtn", "").as_str() {
        "ds_min_u32" | "ds_and_b32" => u32::MAX,
        "ds_max_u32" | "ds_add_u32" | "ds_or_b32" | "ds_xor_b32" => 0,
        "ds_min_i32" => 0x7FFF_FFFF,
        "ds_max_i32" => 0x8000_0000,
        _ => return None,
    })
}

/// The LDS dwords (below `dwords`, the program's own) that the program initialises for
/// accumulation, with their starting value: a dword every write to which is a `ds_write_b32`
/// or `ds_write2_b32` of one constant at a constant address, and every atomic on which
/// accumulates with that constant as identity (at least one).
///
/// Ported from `fxceless/victory-fork` commit `a918163` (GPL-3.0): tile compute programs have
/// thread 0 store starting min/max after per-pixel early returns before every thread runs
/// `ds_min_u32`/`ds_max_u32`. When thread 0 returns early, atomics combine with uninitialised
/// LDS (causing flickering dark patches in water tiles). Hoisting those constant stores to
/// program entry behind a group barrier ensures every lane sees the identity value.
pub(crate) fn lds_init_hoists(p: &Program, dwords: u32) -> Vec<(u32, u32)> {
    let constant = |insts: &[Inst], i: usize, x: Value| -> Option<u32> {
        let d = insts[..i]
            .iter()
            .rposition(|j| j.writes.iter().any(|w| w.1 == x))?;
        let Fields::Valu(f) = &insts[d].fields else {
            return None;
        };
        let plain = insts[d].name() == "v_mov_b32"
            && f.abs == 0
            && f.neg == 0
            && !f.clamp
            && f.omod == 0
            && f.opsel == 0
            && f.sdwa.is_none()
            && f.dpp.is_none()
            && insts[d + 1..i]
                .iter()
                .all(|j| j.write(Reg::S(EXEC)).is_none() && j.write(Reg::S(EXEC + 1)).is_none());
        if !plain {
            return None;
        }
        match f.src.first()? {
            Operand::Const(c) => crate::resource::inline(*c),
            Operand::Literal(k) => Some(*k),
            _ => None,
        }
    };
    let operand = |insts: &[Inst], i: usize, o: Option<&Operand>| -> Option<u32> {
        let &Operand::Vector { reg, .. } = o? else {
            return None;
        };
        constant(insts, i, insts[i].read(Reg::V(reg))?)
    };
    let mut stores: std::collections::BTreeMap<u32, Vec<u32>> = std::collections::BTreeMap::new();
    let mut atomics: std::collections::BTreeMap<u32, Vec<u32>> = std::collections::BTreeMap::new();
    for block in &p.blocks {
        let insts = &block.insts;
        for (i, inst) in insts.iter().enumerate() {
            let Fields::Ds {
                addr,
                data,
                offset0,
                offset1,
                gds,
                ..
            } = &inst.fields
            else {
                continue;
            };
            let name = inst.name();
            if *gds
                || name.starts_with("ds_swizzle")
                || name.contains("permute")
                || name.starts_with("ds_read")
            {
                continue;
            }
            let Some(base) = operand(insts, i, addr.as_ref()) else {
                return Vec::new();
            };
            let single = u32::from(*offset0) | u32::from(*offset1) << 8;
            let dword = |bytes: u32| base.wrapping_add(bytes) / 4;
            match name {
                "ds_write_b32" | "ds_write2_b32" => {
                    let at: &[u32] = if name == "ds_write_b32" {
                        &[single]
                    } else {
                        &[u32::from(*offset0) * 4, u32::from(*offset1) * 4]
                    };
                    for (n, &bytes) in at.iter().enumerate() {
                        let Some(k) = operand(insts, i, data.get(n)) else {
                            return Vec::new();
                        };
                        stores.entry(dword(bytes)).or_default().push(k);
                    }
                }
                _ => {
                    let Some(identity) = accumulator_identity(name) else {
                        return Vec::new();
                    };
                    atomics.entry(dword(single)).or_default().push(identity);
                }
            }
        }
    }
    stores
        .into_iter()
        .filter_map(|(dword, values)| {
            let k = values[0];
            let ids = atomics.get(&dword)?;
            (dword < dwords && values.iter().all(|&v| v == k) && ids.iter().all(|&v| v == k))
                .then_some((dword, k))
        })
        .collect()
}


/// LDS accesses of a console wave run as two host waves, where some sit in blocks that only
/// some lanes run (`all` is [`all_lane_blocks`]): per IR block, whether the host waves meet (a
/// group barrier) at its start and before its exit. `None` if barriers cannot keep the
/// console's order.
///
/// The console runs the wave's lanes in step, so an LDS write is seen by every later read. Two
/// host waves keep that order if they meet between any two accesses of which one writes. A
/// barrier must be run by every thread, so it cannot stand in a lane branch's region; but
/// every way into and out of such a region passes a block all lanes run, and the waves meet
/// LDS accesses (block, instruction) whose order against the other lanes of their console wave
/// does not count, and of those the reads that may see an LDS atomic of another lane
/// ([`with_pair_meetings`] only).
#[derive(Default)]
pub(crate) struct LdsOrder {
    /// No plain write (`ds_write*`) can stand between them and another access without a group
    /// barrier (`s_barrier`) between: what they read was written before the last barrier, or
    /// is changed by atomics only, whose order among the lanes is any the console may take
    /// between its waves too (the triangle clip's relocation pass: a compare-exchange loop
    /// over the list a first pass wrote). They need no meeting of the host waves.
    pub(crate) unordered: HashSet<(usize, usize)>,
    /// Of `unordered`, the reads near an LDS atomic: the two halves of a console wave may see
    /// different values there ([`lane_uniform`] does not take them as alike).
    pub(crate) unstable: HashSet<(usize, usize)>,
    /// LDS atomics in a loop that no plain LDS write or read leads into or stands in: they get
    /// no meeting of the host waves ([`loop_atomics_on`]), with or without
    /// [`with_pair_meetings`].
    ///
    /// A meeting is a group barrier, and the host waves take a loop each on its own
    /// (`crate::structure::structure_wide_host`, or lane by lane): one that makes fewer rounds
    /// stands at the barrier behind the loop while the others stand at the one inside it, the
    /// host lets them all go on, and the first reads what the others have not written yet.
    /// Seen in `CS_SortRayTiles` (the cloud pass, 256 threads, the game, build 1.0.2.1; captures
    /// cloud3 and cloud4, RTX 4070 SUPER): its counting and its scattering loop take 15
    /// entries a thread, the last threads none; the host waves of those read the bins' counts
    /// while the others still counted, the places they worked out overlapped, and of the 1,068
    /// tiles of the sorted class 971 were left (644: 605), the others written over or never
    /// moved. A tile that is not in the list gets no ray: a square of clear sky in a cloud,
    /// 8 by 4 of the clouds' pixels, until a later frame traces it (seen for a second or two
    /// after a cut, when no earlier frame's cloud stands in).
    ///
    /// Without the meeting the atomic's order against the accesses around the loop is kept by
    /// their own meetings and the title's barriers: what comes before the loop is asked for
    /// here (nothing but atomics, back to a barrier), and what comes behind it meets first,
    /// which every thread does only once its loop is done.
    pub(crate) looped: HashSet<(usize, usize)>,
}
