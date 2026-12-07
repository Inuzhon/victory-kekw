use super::*;

/// Computes the exact set of SSA values that are genuinely read by live
/// instructions outside `loop_blocks`, using `Structured`'s BDD (`st.bools`) to:
/// 1. Prune dead implicit old-dst VGPR reads on guarded overwrites whose results
///    are never observed by inactive lanes (recording `!def_g` on `old_v`!); and
/// 2. Prune impossible incoming PHI edges (e.g. `s_andn2` else-branch reads
///    after a merge PHI whose `then` arm ran the BVH loop!).
pub(crate) fn compute_live_outside(
    ir: &IrIndex<'_>,
    st: &crate::structure::Structured,
    loop_blocks: &HashSet<usize>,
    other_skipped: &HashSet<usize>,
    other_dead_sites: &HashSet<Site>,
    other_seeds: &[(Value, usize)],
) -> HashSet<Value> {
    let mut obs: HashMap<Value, ObsState> = HashMap::new();
    let mut work: Vec<Value> = Vec::new();
    let mut meets = crate::structure::Meets::default();

    let mark = |obs: &mut HashMap<Value, ObsState>, work: &mut Vec<Value>, val: Value, cs: ClauseSet| {
        match obs.get_mut(&val) {
            None => {
                obs.insert(val, ObsState::single(cs));
                work.push(val);
            }
            Some(prev) => {
                if prev.merge_clause(cs) {
                    work.push(val);
                }
            }
        }
    };

    // 1. Seed with genuine explicit data reads of reachable instructions outside
    //    `loop_blocks` and `other_skipped`, PLUS entry inputs of other lifted queries!
    for &(sv, sb) in other_seeds {
        if !loop_blocks.contains(&sb) && ir.rpo[sb] != usize::MAX {
            mark(&mut obs, &mut work, sv, ClauseSet::from_pair(st.reach[sb], Bool::TRUE));
        }
    }
    for (b, block) in ir.p.blocks.iter().enumerate() {
        if loop_blocks.contains(&b) || other_skipped.contains(&b) || ir.rpo[b] == usize::MAX {
            continue;
        }
        let reach = st.reach[b];
        for (i, inst) in block.insts.iter().enumerate() {
            if other_dead_sites.contains(&(b, i)) {
                continue;
            }
            if matches!(inst.name(), "s_mov_b32" | "s_mov_b64")
                && inst.writes.iter().all(|&(r, _)| matches!(r, Reg::S(c) if c == EXEC || c == EXEC + 1))
            {
                continue;
            }
            let guard = st.guards[b][i].unwrap_or(Bool::TRUE);
            let cs = ClauseSet::from_pair(reach, guard);
            for &(reg, val) in &inst.reads {
                if matches!(reg, Reg::S(c) if c == EXEC || c == EXEC + 1) || reg == Reg::Scc {
                    continue;
                }
                if is_lane_mask_only_read(st, inst, reg, val) {
                    continue;
                }
                if is_explicit_read(inst, reg) {
                    mark(&mut obs, &mut work, val, cs.clone());
                }
            }
        }
    }

    // 2. Fixed-point backward propagation through:
    //    (a) PHIs outside `loop_blocks` (checking BDD satisfiability of each
    //        disjunct of `v_obs` against the incoming edge condition!), and
    //    (b) Guarded overwrites outside `loop_blocks` whose written value CAN be
    //        observed when the instruction's guard is FALSE (attaching `!def_g`!).
    while let Some(v) = work.pop() {
        let Some(v_obs) = obs.get(&v).cloned() else { continue };
        if ir.def_block.get(&v).is_some_and(|b| loop_blocks.contains(b)) {
            continue;
        }
        if let Some(&(pb, pi)) = ir.def_phi.get(&v) {
            let block = &ir.p.blocks[pb];
            let phi = &block.phis[pi];
            // Skip pure lane-mask PHIs (tracked by `Structured::phi_masks`).
            if st.masks.contains_key(&v) || st.highs.contains_key(&v) {
                continue;
            }
            for (&pred, &arg) in block.preds.iter().zip(&phi.args) {
                if ir.rpo[pred] == usize::MAX {
                    continue;
                }
                let mut edge_extra = Vec::with_capacity(2);
                if st.reach[pred] != Bool::TRUE {
                    edge_extra.push((st.reach[pred], true));
                }
                match st.exits[pred] {
                    LaneExit::Branch { when, taken, not_taken } if taken == pb && not_taken != pb => {
                        if when != Bool::TRUE {
                            edge_extra.push((when, true));
                        }
                    }
                    LaneExit::Branch { when, taken, not_taken } if not_taken == pb && taken != pb => {
                        edge_extra.push((when, false));
                    }
                    _ => {}
                }
                let forward = ir.rpo[pred] < ir.rpo[pb];
                match &v_obs {
                    ObsState::Any => {
                        if edge_extra.is_empty() || st.bools.meet_seen(&edge_extra, &mut meets) {
                            mark(&mut obs, &mut work, arg, ClauseSet(edge_extra));
                        }
                    }
                    ObsState::Disj(sets) => {
                        for cs in sets {
                            if !cs.meets_with(st, &edge_extra, &mut meets) {
                                continue;
                            }
                            let prop = if forward {
                                cs.clone()
                            } else {
                                ClauseSet(edge_extra.clone())
                            };
                            mark(&mut obs, &mut work, arg, prop);
                        }
                    }
                }
            }
        } else if let Some(&site) = ir.def_inst.get(&v) {
            // Only guarded instructions preserve an implicit old-dst VGPR!
            let Some(def_g) = st.guards[site.0][site.1] else {
                continue;
            };
            let inst = ir.inst(site);
            let mut old_vals = Vec::new();
            for &(wreg, wval) in &inst.writes {
                if wval == v
                    && let Some(old_v) = inst.read(wreg)
                    && !is_explicit_read(inst, wreg)
                {
                    old_vals.push(old_v);
                }
            }
            if old_vals.is_empty() {
                continue;
            }
            match &v_obs {
                ObsState::Any => {
                    let cs = ClauseSet(vec![(def_g, false)]);
                    for old_v in old_vals {
                        mark(&mut obs, &mut work, old_v, cs.clone());
                    }
                }
                ObsState::Disj(sets) => {
                    for cs in sets {
                        if !cs.meets_with(st, &[(def_g, false)], &mut meets) {
                            continue;
                        }
                        let next_cs = cs.with_lit(def_g, false);
                        for &old_v in &old_vals {
                            mark(&mut obs, &mut work, old_v, next_cs.clone());
                        }
                    }
                }
            }
        }
    }

    obs.into_keys().collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_live_outs(
    ir: &IrIndex<'_>,
    st: &crate::structure::Structured,
    header: usize,
    _latch: usize,
    _exit: usize,
    loop_blocks: &HashSet<usize>,
    other_skipped: &HashSet<usize>,
    other_dead_sites: &HashSet<Site>,
    other_seeds: &[(Value, usize)],
    tmax_phi: Option<Value>,
    tri: &TriHitInfo,
) -> Result<
    (
        Vec<(Value, LiveOutKind, Option<Value>)>,
        Vec<Accumulator>,
        HashSet<Value>,
        HashSet<Value>,
    ),
    String,
> {
    let p = ir.p;
    let live_outside = compute_live_outside(
        ir,
        st,
        loop_blocks,
        other_skipped,
        other_dead_sites,
        other_seeds,
    );

    // Collect EVERY SSA value defined inside `loop_blocks` that is referenced
    // anywhere outside `loop_blocks` (genuine reads go through full classification;
    // dead PHI-only args get `LiveOutKind::DeadZero` so `fill_phis` stays happy!).
    let mut live_out_vals: BTreeSet<Value> = BTreeSet::new();
    let mut dead_phi_args: BTreeSet<Value> = BTreeSet::new();
    for &b in loop_blocks {
        for phi in &p.blocks[b].phis {
            if matches!(phi.reg, Reg::S(c) if c == EXEC || c == EXEC + 1) {
                continue;
            }
            if live_outside.contains(&phi.value) {
                live_out_vals.insert(phi.value);
            } else if is_used_outside(ir, phi.value, loop_blocks) {
                dead_phi_args.insert(phi.value);
            }
        }
        for inst in &p.blocks[b].insts {
            for &(r, w) in &inst.writes {
                if matches!(r, Reg::S(c) if c == EXEC || c == EXEC + 1) || r == Reg::Scc {
                    continue;
                }
                if live_outside.contains(&w) {
                    live_out_vals.insert(w);
                } else if is_used_outside(ir, w, loop_blocks) {
                    dead_phi_args.insert(w);
                }
            }
        }
    }

    // Build sets of values inside `loop_blocks` corresponding to each known
    // committed state slot (starting from its header PHI and following copies/PHIs
    // inside `loop_blocks` that preserve that register down to `latch`).
    let mut live_outs: Vec<(Value, LiveOutKind, Option<Value>)> = Vec::new();
    let mut accumulators: Vec<Accumulator> = Vec::new();
    let mut acc_by_phi: HashMap<Value, usize> = HashMap::new();
    let mut committed_inst_vals: HashSet<Value> = HashSet::new();
    let mut committed_tri_vals: HashSet<Value> = HashSet::new();

    // Map EVERY back-edge value (from any predecessor of `header` inside `loop_blocks`) -> `header_phi`.
    let back_edge_indices: Vec<usize> = p.blocks[header]
        .preds
        .iter()
        .enumerate()
        .filter(|&(_, q)| loop_blocks.contains(q))
        .map(|(i, _)| i)
        .collect();
    if back_edge_indices.is_empty() {
        return Err("no back-edge pred in header preds".to_owned());
    }
    let mut back_to_header_phi: HashMap<Value, Value> = HashMap::new();
    for phi in &p.blocks[header].phis {
        for &bi in &back_edge_indices {
            back_to_header_phi.insert(phi.args[bi], phi.value);
        }
        back_to_header_phi.insert(phi.value, phi.value);
    }

    // Identify iteration-overflow flag & counter values:
    //  - `v_cndmask_b32(..., 0, -1, ...)`
    //  - `s_add_i32 s_iter, s_iter, 1`
    //  - `v_add_nc_u32 v_iter, 1, v_iter` (Template B per-lane iteration counter!)
    let is_iter_inst = |v: Value| -> bool {
        let vs = ir.strip_mov(v);
        let Some(&site) = ir.def_inst.get(&vs) else {
            return false;
        };
        let inst = ir.inst(site);
        if inst.name() == "v_cndmask_b32"
            && let Fields::Valu(val) = &inst.fields
            && val.src.len() >= 2
            && const_u32(&val.src[0]) == Some(0)
            && const_u32(&val.src[1]) == Some(u32::MAX)
        {
            return true;
        }
        if inst.name() == "s_add_i32"
            && let Fields::Sop { src, .. } = &inst.fields
            && src.len() >= 2
            && const_u32(&src[1]) == Some(1)
        {
            return true;
        }
        if inst.name() == "v_add_nc_u32"
            && let Fields::Valu(val) = &inst.fields
            && val.src.len() >= 2
            && (const_u32(&val.src[0]) == Some(1) || const_u32(&val.src[1]) == Some(1))
        {
            return true;
        }
        false
    };
    let cb_site_set: HashSet<Site> = tri
        .callback
        .as_ref()
        .map(|cb| callback_sites(p, cb).into_iter().collect())
        .unwrap_or_default();
    let mut iter_counter_phis: HashSet<Value> = HashSet::new();
    for phi in &p.blocks[header].phis {
        if back_edge_indices
            .iter()
            .any(|&bi| is_iter_inst(phi.args[bi]))
        {
            iter_counter_phis.insert(phi.value);
        }
    }
    // Also detect loop-carried iteration counters whose back-edge passes through
    // inner-loop / box-join merge PHIs (`v_add_nc_u32 v_iter, 1, v_iter` or
    // `s_add_i32 s_iter, s_iter, 1` outside callback, reading & feeding the same header PHI)!
    for &b in loop_blocks {
        for (i, inst) in p.blocks[b].insts.iter().enumerate() {
            if cb_site_set.contains(&(b, i)) {
                continue;
            }
            let src_val = match (inst.name(), &inst.fields) {
                ("v_add_nc_u32", Fields::Valu(val)) if val.src.len() >= 2 => {
                    if const_u32(&val.src[0]) == Some(1) {
                        read_op(inst, &val.src[1])
                    } else if const_u32(&val.src[1]) == Some(1) {
                        read_op(inst, &val.src[0])
                    } else {
                        None
                    }
                }
                ("s_add_i32", Fields::Sop { src, .. }) if src.len() >= 2 => {
                    if const_u32(&src[1]) == Some(1) {
                        read_op(inst, &src[0])
                    } else if const_u32(&src[0]) == Some(1) {
                        read_op(inst, &src[1])
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(sv) = src_val
                && let Some(w) = primary_write(inst)
                && let Some(hp) = ir.trace_to_header_phi(sv, header, loop_blocks)
                && find_updated_header_phi(ir, w, header, loop_blocks) == Some(hp)
            {
                iter_counter_phis.insert(hp);
            }
        }
    }

    for v in live_out_vals {
        // Resolve `v` to a header PHI if it's carried around the loop.
        let header_phi = back_to_header_phi
            .get(&v)
            .copied()
            .or_else(|| {
                // Check if `v` is a PHI at a merge inside `loop_blocks` that feeds a header PHI.
                find_updated_header_phi(ir, v, header, loop_blocks)
            });

        if is_iter_inst(v) || header_phi.is_some_and(|hp| iter_counter_phis.contains(&hp)) {
            live_outs.push((v, LiveOutKind::IterOverflowZero, None));
            continue;
        }

        if let Some(hp) = header_phi {
            if tmax_phi == Some(hp) {
                live_outs.push((v, LiveOutKind::CommittedRayT, Some(hp)));
                continue;
            }
            if tri.hit_tri_phi == Some(hp) {
                live_outs.push((v, LiveOutKind::CommittedHitSentinel, Some(hp)));
                committed_tri_vals.insert(v);
                continue;
            }
            if tri.hit_inst_phi == Some(hp) {
                live_outs.push((v, LiveOutKind::CommittedHitSentinel, Some(hp)));
                committed_inst_vals.insert(v);
                continue;
            }
            if tri.hit_u_phi == Some(hp) {
                live_outs.push((v, LiveOutKind::CommittedBaryU, Some(hp)));
                continue;
            }
            if tri.hit_v_phi == Some(hp) {
                live_outs.push((v, LiveOutKind::CommittedBaryV, Some(hp)));
                continue;
            }
            if tri.hit_ff_phi == Some(hp) {
                live_outs.push((v, LiveOutKind::CommittedFrontFace, Some(hp)));
                continue;
            }
            if tri.flags_phi == Some(hp)
                && is_only_implicit_old_dst_outside(ir, v, loop_blocks, other_skipped)
            {
                live_outs.push((v, LiveOutKind::DeadZero, None));
                continue;
            }
            // Otherwise, if there is a non-opaque callback, check if `hp` is a
            // user callback accumulator (modified inside `callback`!).
            if let Some(cb) = &tri.callback
                && let Some(next_val) = find_callback_accumulator_next(ir, hp, v, cb, loop_blocks)
            {
                let acc_idx = if let Some(&idx) = acc_by_phi.get(&hp) {
                    accumulators[idx].out_vals.push(v);
                    idx
                } else {
                    let idx = accumulators.len();
                    acc_by_phi.insert(hp, idx);
                    let in_loop_vals: Vec<Value> = expand_forward_in_loop(ir, hp, header, loop_blocks)
                        .into_iter()
                        .collect();
                    accumulators.push(Accumulator {
                        header_phi: hp,
                        in_loop_vals,
                        next_val,
                        out_vals: vec![v],
                    });
                    idx
                };
                live_outs.push((v, LiveOutKind::Accumulator(acc_idx), Some(hp)));
                continue;
            }
        }

        // Check if `v` is a scalar lane mask / EXEC-saved register only read by
        // `Structured` (e.g. `s_andn2_b32 s_active, s_active, exec`) — skip if
        // every outside use is in a `Structured` mask or `s_mov_b32 exec, ...`.
        if is_only_exec_or_dead_outside(ir, v, loop_blocks) {
            continue;
        }

        // Check if `v` is provably BVH-internal traversal scratch (its definitions
        // inside `loop_blocks` lie strictly outside `tri.hit_and_cb_blocks` — e.g.
        // wave-stack `v_writelane_b32` or box-sort scratch VGPRs that only appear
        // live outside because a post-loop register-allocated array slot like
        // `for (i=0..4) v_cndmask(arr[1], arr[1], x, i==1)` leaves its initial
        // register value uninitialized on iteration 0!).
        if is_pure_bvh_internal_scratch(ir, v, loop_blocks, &tri.hit_and_cb_blocks)
            || is_only_implicit_old_dst_outside(ir, v, loop_blocks, other_skipped)
        {
            live_outs.push((v, LiveOutKind::DeadZero, None));
            continue;
        }

        let def_desc = match ir.def_inst.get(&v) {
            Some(&s) => format!("B{}:{} ({})", s.0, s.1, ir.inst(s).name()),
            None => match ir.def_phi.get(&v) {
                Some(&(b, pi)) => format!("PHI B{b}:{pi} ({:?})", p.blocks[b].phis[pi].reg),
                None => "unknown".to_owned(),
            },
        };
        if std::env::var("VICTORY_HW_RT_WHY").ok().as_deref() == Some("2") {
            let mut udesc = Vec::new();
            if let Some(us) = ir.inst_uses.get(&v) {
                for &(ub, ui) in us {
                    if !loop_blocks.contains(&ub) && !other_skipped.contains(&ub) {
                        udesc.push(format!("inst B{ub}:{ui}({})", ir.inst((ub, ui)).name()));
                    }
                }
            }
            if let Some(ps) = ir.phi_uses.get(&v) {
                for &(pb, pi) in ps {
                    if !loop_blocks.contains(&pb) && !other_skipped.contains(&pb) {
                        udesc.push(format!("phi B{pb}:{pi}({:?})", p.blocks[pb].phis[pi].reg));
                    }
                }
            }
            eprintln!("  HWRT-WHY2 live-out {v:?} ({def_desc}) outside uses: {udesc:?}");
        }
        return Err(format!("unrecognized live-out value {v:?} ({def_desc})"));
    }

    // Also include any user callback accumulator that is read/written inside the
    // callback even if it wasn't live-out (just in case it's carried across
    // multiple `Proceed()` calls internally).
    if let Some(cb) = &tri.callback {
        let cb_sites_set: HashSet<Site> = callback_sites(p, cb).into_iter().collect();
        for phi in &p.blocks[header].phis {
            let hp = phi.value;
            if tmax_phi == Some(hp)
                || tri.hit_tri_phi == Some(hp)
                || tri.hit_inst_phi == Some(hp)
                || tri.hit_u_phi == Some(hp)
                || tri.hit_v_phi == Some(hp)
                || tri.hit_ff_phi == Some(hp)
                || tri.flags_phi == Some(hp)
                || acc_by_phi.contains_key(&hp)
                || matches!(phi.reg, Reg::S(_))
            {
                continue;
            }
            // Check if `hp` (or any in-loop copy / inner_header PHI of `hp`) is read inside `cb_sites_set`!
            let expanded = expand_forward_in_loop(ir, hp, header, loop_blocks);
            let read_in_cb = expanded.iter().any(|ev| {
                ir.inst_uses
                    .get(ev)
                    .is_some_and(|uses| uses.iter().any(|u| cb_sites_set.contains(u)))
            });
            if read_in_cb {
                for &bi in &back_edge_indices {
                    let back_val = phi.args[bi];
                    if let Some(next_val) = find_callback_accumulator_next(ir, hp, back_val, cb, loop_blocks) {
                        let idx = accumulators.len();
                        acc_by_phi.insert(hp, idx);
                        let in_loop_vals: Vec<Value> = expanded.into_iter().collect();
                        accumulators.push(Accumulator {
                            header_phi: hp,
                            in_loop_vals,
                            next_val,
                            out_vals: Vec::new(),
                        });
                        break;
                    }
                }
            }
        }
    }

    // Bind dead non-pruned SSA PHI args to 0 so `fill_phis` never sees missing values.
    for dv in dead_phi_args {
        live_outs.push((dv, LiveOutKind::DeadZero, None));
    }

    Ok((live_outs, accumulators, committed_inst_vals, committed_tri_vals))
}

/// Returns true if `start` (defined inside `loop_blocks`) is produced solely by
/// BVH-internal traversal instructions outside `hit_and_cb_blocks` (never written
/// inside triangle-hit commit or callback blocks), proving its value cannot carry
/// any HLSL `RayQuery` hit result or user callback state.
pub(crate) fn is_pure_bvh_internal_scratch(
    ir: &IrIndex<'_>,
    start: Value,
    loop_blocks: &HashSet<usize>,
    hit_and_cb_blocks: &HashSet<usize>,
) -> bool {
    let mut visited = HashSet::new();
    let mut work = vec![start];
    let mut saw_bvh_internal_def = false;
    while let Some(v) = work.pop() {
        if !visited.insert(v) {
            continue;
        }
        if let Some(&site) = ir.def_inst.get(&v) {
            if !loop_blocks.contains(&site.0) {
                // Incoming pre-loop value flowing into an in-loop PHI: harmless,
                // because any register clobbered inside the BVH traversal loop
                // cannot hold a live-across pre-loop variable!
                continue;
            }
            if hit_and_cb_blocks.contains(&site.0) {
                return false;
            }
            saw_bvh_internal_def = true;
        } else if let Some(&(pb, pi)) = ir.def_phi.get(&v) {
            if !loop_blocks.contains(&pb) {
                continue;
            }
            if hit_and_cb_blocks.contains(&pb) {
                return false;
            }
            for &arg in &ir.p.blocks[pb].phis[pi].args {
                work.push(arg);
            }
        }
    }
    saw_bvh_internal_def
}

/// Checks if `v` has any data use outside `loop_blocks`.
pub(crate) fn is_used_outside(ir: &IrIndex<'_>, v: Value, loop_blocks: &HashSet<usize>) -> bool {
    if let Some(uses) = ir.inst_uses.get(&v)
        && uses.iter().any(|&(b, _)| !loop_blocks.contains(&b))
    {
        return true;
    }
    if let Some(puses) = ir.phi_uses.get(&v)
        && puses.iter().any(|&(b, _)| !loop_blocks.contains(&b))
    {
        return true;
    }
    false
}

/// Returns true if all uses of `v` outside `loop_blocks` are dead EXEC restores
/// or dead PHIs (i.e. lane-mask bookkeeping only).
pub(crate) fn is_only_exec_or_dead_outside(
    ir: &IrIndex<'_>,
    v: Value,
    loop_blocks: &HashSet<usize>,
) -> bool {
    if let Some(uses) = ir.inst_uses.get(&v) {
        for &(b, i) in uses {
            if loop_blocks.contains(&b) {
                continue;
            }
            let inst = ir.inst((b, i));
            let is_exec_restore = matches!(inst.name(), "s_mov_b32" | "s_mov_b64")
                && inst.writes.iter().all(|&(r, _)| matches!(r, Reg::S(c) if c == EXEC || c == EXEC + 1));
            if !is_exec_restore {
                return false;
            }
        }
    }
    if let Some(puses) = ir.phi_uses.get(&v) {
        for &(b, pi) in puses {
            if loop_blocks.contains(&b) {
                continue;
            }
            let phi = &ir.p.blocks[b].phis[pi];
            // Check if that PHI itself has any real uses!
            if ir.inst_uses.contains_key(&phi.value) || ir.phi_uses.contains_key(&phi.value) {
                return false;
            }
        }
    }
    true
}

/// Given a header PHI `hp` and its loop-exit/back-edge value `out_v`, traces
/// `out_v` back into `callback` to find the SSA value computed inside the
/// callback that produces the updated accumulator.
pub(crate) fn find_callback_accumulator_next(
    ir: &IrIndex<'_>,
    hp: Value,
    out_v: Value,
    cb: &Callback,
    loop_blocks: &HashSet<usize>,
) -> Option<Value> {
    let cb_sites: HashSet<Site> = callback_sites(ir.p, cb).into_iter().collect();
    let cb_blocks: HashSet<usize> = match &cb.kind {
        CallbackKind::Blocks { blocks, .. } => blocks.iter().copied().collect(),
        CallbackKind::Inline { block, .. } => HashSet::from([*block]),
    };

    let mut visited = HashSet::new();
    let mut work = vec![out_v];
    let mut found = None;
    while let Some(v) = work.pop() {
        if !visited.insert(v) || v == hp {
            continue;
        }
        if let Some(&site) = ir.def_inst.get(&v) {
            if cb_sites.contains(&site) {
                found = Some(v);
                break;
            }
            // Follow `v_mov_b32` outside callback inside `loop_blocks`.
            if loop_blocks.contains(&site.0)
                && ir.inst(site).name() == "v_mov_b32"
                && let Fields::Valu(val) = &ir.inst(site).fields
                && val.src.len() == 1
                && let Some(src) = read_op(ir.inst(site), &val.src[0])
            {
                work.push(src);
            }
        } else if let Some(&(pb, pi)) = ir.def_phi.get(&v) {
            if cb_blocks.contains(&pb)
                && !matches!(cb.kind, CallbackKind::Inline { .. })
            {
                found = Some(v);
                break;
            }
            if loop_blocks.contains(&pb) {
                for &arg in &ir.p.blocks[pb].phis[pi].args {
                    if arg != hp {
                        work.push(arg);
                    }
                }
            }
        }
    }
    found
}

/// Returns true if every reachable use of `start` outside `loop_blocks ∪ other_skipped`
/// (following PHIs outside those blocks) is an implicit old-destination VGPR read
/// (`!is_explicit_read`), meaning the register is overwritten unconditionally before any
/// real read outside the loop.
pub(crate) fn is_only_implicit_old_dst_outside(
    ir: &IrIndex<'_>,
    start: Value,
    loop_blocks: &HashSet<usize>,
    other_skipped: &HashSet<usize>,
) -> bool {
    let mut seen = HashSet::new();
    let mut work = vec![start];
    while let Some(v) = work.pop() {
        if !seen.insert(v) {
            continue;
        }
        if let Some(us) = ir.inst_uses.get(&v) {
            for &u in us {
                if loop_blocks.contains(&u.0) || other_skipped.contains(&u.0) {
                    continue;
                }
                let ui = ir.inst(u);
                if ui
                    .reads
                    .iter()
                    .any(|&(reg, rv)| rv == v && is_explicit_read(ui, reg))
                {
                    return false;
                }
            }
        }
        if let Some(ps) = ir.phi_uses.get(&v) {
            for &(pb, pi) in ps {
                if loop_blocks.contains(&pb) || other_skipped.contains(&pb) {
                    continue;
                }
                work.push(ir.p.blocks[pb].phis[pi].value);
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn find_attr_loads(
    ir: &IrIndex<'_>,
    st: &crate::structure::Structured,
    sites: &[Site],
    tlas: &TlasInfo,
    inst_ptr_roots: &HashSet<Value>,
    tri_ptr_roots: &HashSet<Value>,
    candidate: bool,
    attr_loads: &mut Vec<(Site, AttrLoad)>,
    dead_sites: &mut Vec<Site>,
) -> Result<(), String> {
    // Expand `inst_ptr_roots` and `tri_ptr_roots` through `v_mov_b32` and PHIs in `sites`.
    let site_blocks: HashSet<usize> = sites.iter().map(|&(b, _)| b).collect();
    let inst_ptrs = expand_ptr_vals(ir, inst_ptr_roots, &site_blocks);
    let tri_ptrs = expand_ptr_vals(ir, tri_ptr_roots, &site_blocks);
    let mut meets = crate::structure::Meets::default();

    // Pass 1: Find all instance-node loads (`tlas_base + ((inst_ptr >> 3) << 6) + offset`).
    //         Track `[instance + 60]` results as `blas_base_vals`!
    let mut blas_base_loads: Vec<(Site, Value)> = Vec::new();
    let mut blas_base_vals: HashSet<Value> = HashSet::new();
    let mut handled_loads: HashSet<Site> = HashSet::new();

    for &site in sites {
        let inst = ir.inst(site);
        if !inst.name().starts_with("global_load_") {
            continue;
        }
        let Fields::Flat { addr: Some(addr_op), offset: inst_off, .. } = &inst.fields else {
            continue;
        };
        let Some(addr_lo) = read_op_word(inst, addr_op, 0) else { continue };
        let Some(addr_hi) = read_op_word(inst, addr_op, 1) else { continue };
        let load_cond = make_load_cond(st, site);

        if let Some(byte_off) = match_instance_addr(
            ir,
            st,
            addr_lo,
            addr_hi,
            *inst_off,
            tlas,
            &inst_ptrs,
            &site_blocks,
            &load_cond,
            &mut meets,
        ) {
            match (inst.name(), byte_off) {
                ("global_load_dword", 48) => {
                    attr_loads.push((site, AttrLoad { source: AttrSource::Single(0), candidate, kind: AttrKind::InstanceId }));
                    handled_loads.insert(site);
                }
                ("global_load_dword", 52) => {
                    attr_loads.push((site, AttrLoad { source: AttrSource::Single(0), candidate, kind: AttrKind::InstanceContribution }));
                    handled_loads.insert(site);
                }
                ("global_load_dword", 112) => {
                    attr_loads.push((site, AttrLoad { source: AttrSource::Single(0), candidate, kind: AttrKind::InstanceIndex }));
                    handled_loads.insert(site);
                }
                ("global_load_dword", 60) => {
                    if let Some(w) = primary_write(inst) {
                        blas_base_loads.push((site, w));
                        blas_base_vals.insert(w);
                    }
                    handled_loads.insert(site);
                }
                ("global_load_dwordx4", 0) => {
                    attr_loads.push((site, AttrLoad { source: AttrSource::Single(0), candidate, kind: AttrKind::ObjToWorldRow(0) }));
                    handled_loads.insert(site);
                }
                ("global_load_dwordx4", 16) => {
                    attr_loads.push((site, AttrLoad { source: AttrSource::Single(0), candidate, kind: AttrKind::ObjToWorldRow(1) }));
                    handled_loads.insert(site);
                }
                ("global_load_dwordx4", 32) => {
                    attr_loads.push((site, AttrLoad { source: AttrSource::Single(0), candidate, kind: AttrKind::ObjToWorldRow(2) }));
                    handled_loads.insert(site);
                }
                (op, off) => {
                    return Err(format!("unsupported instance node load {op} at offset {off}"));
                }
            }
        }
    }

    // Pass 2: Find all BLAS triangle-node loads (`(blas_base << 8) + ((tri_ptr >> 3) << 6) + offset`).
    //         Verify that EVERY use of every `blas_base` value is accounted for!
    let mut vertex_loads_by_block: BTreeMap<usize, Vec<Site>> = BTreeMap::new();
    for &site in sites {
        if handled_loads.contains(&site) {
            continue;
        }
        let inst = ir.inst(site);
        if !inst.name().starts_with("global_load_") {
            continue;
        }
        let Fields::Flat { addr: Some(addr_op), offset: inst_off, .. } = &inst.fields else {
            continue;
        };
        let Some(addr_lo) = read_op_word(inst, addr_op, 0) else { continue };
        let Some(addr_hi) = read_op_word(inst, addr_op, 1) else { continue };
        let load_cond = make_load_cond(st, site);

        if let Some(tri_off) = match_blas_tri_addr(
            ir,
            st,
            addr_lo,
            addr_hi,
            *inst_off,
            &blas_base_vals,
            &tri_ptrs,
            &load_cond,
            &mut meets,
        ) {
            match (inst.name(), tri_off) {
                ("global_load_dword", TriNodeOff::Fixed(48)) => {
                    attr_loads.push((site, AttrLoad { source: AttrSource::Single(0), candidate, kind: AttrKind::GeometryIndexShl8 }));
                    handled_loads.insert(site);
                }
                ("global_load_dword", TriNodeOff::Fixed(52) | TriNodeOff::PrimIdDynamic) => {
                    attr_loads.push((site, AttrLoad { source: AttrSource::Single(0), candidate, kind: AttrKind::PrimitiveIndex }));
                    handled_loads.insert(site);
                }
                ("global_load_dword", TriNodeOff::Fixed(60)) => {
                    // RDNA2 triangle_id word: identity rotation (I0=0, I1=1, I2=2) for all 4 sub-tris.
                    attr_loads.push((site, AttrLoad { source: AttrSource::Single(0), candidate, kind: AttrKind::ConstU32(0x0404_0404) }));
                    handled_loads.insert(site);
                }
                ("global_load_dword", TriNodeOff::BlasHeader(60)) => {
                    // RDNA2 BLAS vertex-quantization / OBB-rotation header word:
                    // `0x00ff_ffff` = unquantized (skip quant scale) & rotation 0 (identity).
                    attr_loads.push((site, AttrLoad { source: AttrSource::Single(0), candidate, kind: AttrKind::ConstU32(0x00ff_ffff) }));
                    handled_loads.insert(site);
                }
                ("global_load_dwordx3", TriNodeOff::VertexDynamic) => {
                    vertex_loads_by_block.entry(site.0).or_default().push(site);
                    handled_loads.insert(site);
                }
                (op, off) => {
                    return Err(format!("unsupported BLAS triangle node load {op} at {off:?}"));
                }
            }
        }
    }

    // Assign synthetic triangle vertices `(v0, v1, v2)` to any matched 3-vertex fetch block.
    for (_, v_sites) in vertex_loads_by_block {
        if v_sites.len() != 3 {
            return Err(format!(
                "expected 3 BLAS vertex loads in block B{}, found {}",
                v_sites[0].0,
                v_sites.len()
            ));
        }
        let roles = classify_tri_vertex_loads(ir, [v_sites[0], v_sites[1], v_sites[2]], &site_blocks);
        for (site, role) in v_sites.into_iter().zip(roles) {
            attr_loads.push((
                site,
                AttrLoad {
                    source: AttrSource::Single(0),
                    candidate,
                    kind: AttrKind::SynthTriVertex(role),
                },
            ));
        }
    }

    // Verify no `blas_base` value escapes into an unrecognized `global_load_*`.
    for (site, bv) in blas_base_loads {
        if blas_base_has_unhandled_load(ir, bv, &handled_loads, &site_blocks) {
            return Err(format!("BLAS base from B{}:{} feeds an unrecognized global_load (e.g. vertex fetch)", site.0, site.1));
        }
        dead_sites.push(site);
    }

    Ok(())
}

/// Phase 4: Recognizes post-loop committed attribute loads shared across 2+
/// lifted queries (e.g. Near TLAS hit vs Far TLAS fallback merging at `B_merge`),
/// creating a `MergedQuery` selector PHI in `B_merge` and lifting all downstream
/// instance/BLAS triangle attribute loads via dynamic query-handle dispatch.
pub(crate) fn find_merged_attr_loads(
    parts: &Parts<'_>,
    ir: &IrIndex<'_>,
    surviving: &[SurvivingMeta],
    plan: &mut Plan,
    why: bool,
) {
    let p = parts.p;
    let st = parts.st;

    // Build reverse maps from per-query committed sentinel values & TLAS shifted-base values.
    let mut inst_owner: HashMap<Value, usize> = HashMap::new();
    let mut inst_ambig: HashSet<Value> = HashSet::new();
    let mut tri_owner: HashMap<Value, usize> = HashMap::new();
    let mut tri_ambig: HashSet<Value> = HashSet::new();
    let mut tlas_shr8_owner: HashMap<Value, Vec<usize>> = HashMap::new();
    let mut tlas_lo_owner: HashMap<Value, Vec<usize>> = HashMap::new();

    for (qidx, meta) in surviving.iter().enumerate() {
        for &v in &meta.committed_inst_vals {
            if let Some(&prev) = inst_owner.get(&v)
                && prev != qidx
            {
                inst_ambig.insert(v);
            } else {
                inst_owner.insert(v, qidx);
            }
        }
        for &v in &meta.committed_tri_vals {
            if let Some(&prev) = tri_owner.get(&v)
                && prev != qidx
            {
                tri_ambig.insert(v);
            } else {
                tri_owner.insert(v, qidx);
            }
        }
        for &v in &meta.tlas_shr8_lo_vals {
            let e = tlas_shr8_owner.entry(v).or_default();
            if !e.contains(&qidx) {
                e.push(qidx);
            }
        }
        for &v in &meta.tlas_lo_vals {
            let e = tlas_lo_owner.entry(v).or_default();
            if !e.contains(&qidx) {
                e.push(qidx);
            }
        }
    }
    for v in inst_ambig {
        inst_owner.remove(&v);
    }
    for v in tri_ambig {
        tri_owner.remove(&v);
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Resolved {
        Query(usize),
        Zero,
        Unknown,
    }

    let resolve_unique_query = |start: Value,
                                owner: &HashMap<Value, usize>,
                                merge_block: usize,
                                max_rpo: usize|
     -> Resolved {
        let mut seen = HashSet::new();
        let mut work = vec![start];
        let mut found: Option<usize> = None;
        let mut saw_zero = false;
        while let Some(v) = work.pop() {
            if !seen.insert(v) {
                continue;
            }
            if seen.len() > 24 {
                return Resolved::Unknown;
            }
            if let Some(&qidx) = owner.get(&v) {
                if ir.rpo[plan.query_list[qidx].header] >= max_rpo {
                    return Resolved::Unknown;
                }
                match found {
                    None => found = Some(qidx),
                    Some(prev) if prev == qidx => {}
                    Some(_) => return Resolved::Unknown,
                }
                continue;
            }
            if let Some(&site) = ir.def_inst.get(&v) {
                let inst = ir.inst(site);
                let is_guarded = st.guards[site.0][site.1].is_some();
                if is_guarded
                    && let Some(old_v) = inst.writes.iter().find_map(|&(wr, wv)| {
                        if wv == v && matches!(wr, Reg::V(_)) {
                            inst.read(wr)
                        } else {
                            None
                        }
                    })
                {
                    work.push(old_v);
                }
                match (inst.name(), &inst.fields) {
                    ("v_mov_b32", Fields::Valu(val)) if val.src.len() == 1 => {
                        if const_u32(&val.src[0]) == Some(0) {
                            saw_zero = true;
                        } else if let Some(s) = read_op(inst, &val.src[0]) {
                            work.push(s);
                        } else {
                            return Resolved::Unknown;
                        }
                    }
                    ("s_mov_b32", Fields::Sop { src, .. }) if src.len() == 1 => {
                        if const_u32(&src[0]) == Some(0) {
                            saw_zero = true;
                        } else if let Some(s) = read_op(inst, &src[0]) {
                            work.push(s);
                        } else {
                            return Resolved::Unknown;
                        }
                    }
                    ("v_cndmask_b32", Fields::Valu(val)) if val.src.len() >= 2 => {
                        let mut handled = false;
                        if const_u32(&val.src[0]) == Some(0)
                            && let Some(s) = read_op(inst, &val.src[1])
                        {
                            saw_zero = true;
                            work.push(s);
                            handled = true;
                        } else if const_u32(&val.src[1]) == Some(0)
                            && let Some(s) = read_op(inst, &val.src[0])
                        {
                            saw_zero = true;
                            work.push(s);
                            handled = true;
                        }
                        if !handled {
                            return Resolved::Unknown;
                        }
                    }
                    _ => return Resolved::Unknown,
                }
            } else if let Some(&(pb, pi)) = ir.def_phi.get(&v) {
                if pb == merge_block || ir.rpo[pb] >= max_rpo {
                    return Resolved::Unknown;
                }
                for (&pr, &arg) in p.blocks[pb].preds.iter().zip(&p.blocks[pb].phis[pi].args) {
                    if ir.rpo[pr] != usize::MAX {
                        work.push(arg);
                    }
                }
            } else {
                return Resolved::Unknown;
            }
        }
        match (found, saw_zero) {
            (Some(q), _) => Resolved::Query(q),
            (None, true) => Resolved::Zero,
            (None, false) => Resolved::Unknown,
        }
    };

    let val_tlas_queries = |start: Value,
                            owner: &HashMap<Value, Vec<usize>>,
                            merge_block: usize,
                            max_rpo: usize|
     -> HashSet<usize> {
        let mut out = HashSet::new();
        let mut seen = HashSet::new();
        let mut work = vec![start];
        while let Some(v) = work.pop() {
            if !seen.insert(v) || seen.len() > 24 {
                continue;
            }
            if let Some(qs) = owner.get(&v) {
                for &q in qs {
                    if ir.rpo[plan.query_list[q].header] < max_rpo {
                        out.insert(q);
                    }
                }
                continue;
            }
            if let Some(&site) = ir.def_inst.get(&v) {
                let inst = ir.inst(site);
                if st.guards[site.0][site.1].is_some()
                    && let Some(old_v) = inst.writes.iter().find_map(|&(wr, wv)| {
                        if wv == v && matches!(wr, Reg::V(_)) {
                            inst.read(wr)
                        } else {
                            None
                        }
                    })
                {
                    work.push(old_v);
                }
                match (inst.name(), &inst.fields) {
                    ("v_mov_b32" | "v_readfirstlane_b32" | "v_readlane_b32", Fields::Valu(val))
                        if !val.src.is_empty() =>
                    {
                        if let Some(s) = read_op(inst, &val.src[0]) {
                            work.push(s);
                        }
                    }
                    ("s_mov_b32", Fields::Sop { src, .. }) if src.len() == 1 => {
                        if let Some(s) = read_op(inst, &src[0]) {
                            work.push(s);
                        }
                    }
                    _ => {}
                }
            } else if let Some(&(pb, pi)) = ir.def_phi.get(&v)
                && pb != merge_block
                && ir.rpo[pb] < max_rpo
            {
                for (&pr, &arg) in p.blocks[pb].preds.iter().zip(&p.blocks[pb].phis[pi].args) {
                    if ir.rpo[pr] != usize::MAX {
                        work.push(arg);
                    }
                }
            }
        }
        out
    };

    for b in 0..p.blocks.len() {
        let max_rpo = ir.rpo[b];
        if max_rpo == usize::MAX
            || plan.skipped_blocks.contains(&b)
            || plan.by_header.contains_key(&b)
            || p.blocks[b].preds.len() < 2
        {
            continue;
        }
        let blk = &p.blocks[b];

        // 1. Find all `hit_inst` PHIs in `b` merging >= 2 lifted queries, grouped by `pred_query`.
        let mut inst_groups: BTreeMap<Vec<Option<usize>>, Vec<Value>> = BTreeMap::new();
        for phi in &blk.phis {
            if !matches!(phi.reg, Reg::V(_)) {
                continue;
            }
            let mut pred_q = Vec::with_capacity(blk.preds.len());
            let mut distinct = BTreeSet::new();
            let mut ok = true;
            for (&pr, &arg) in blk.preds.iter().zip(&phi.args) {
                if ir.rpo[pr] == usize::MAX {
                    pred_q.push(None);
                    continue;
                }
                match resolve_unique_query(arg, &inst_owner, b, max_rpo) {
                    Resolved::Query(q) => {
                        distinct.insert(q);
                        pred_q.push(Some(q));
                    }
                    Resolved::Zero => pred_q.push(None),
                    Resolved::Unknown => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && distinct.len() >= 2 {
                inst_groups.entry(pred_q).or_default().push(phi.value);
            }
        }
        if inst_groups.is_empty() {
            continue;
        }

        for (pred_query, inst_vals) in inst_groups {
            let queries: Vec<usize> = pred_query
                .iter()
                .flatten()
                .copied()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let query_set: HashSet<usize> = queries.iter().copied().collect();

            // 2. Find matching `hit_tri` PHIs in `b` agreeing with `pred_query`.
            let mut tri_roots: HashSet<Value> = HashSet::new();
            for phi in &blk.phis {
                if !matches!(phi.reg, Reg::V(_)) {
                    continue;
                }
                let mut distinct = BTreeSet::new();
                let mut ok = true;
                for ((&pr, &arg), &expected) in
                    blk.preds.iter().zip(&phi.args).zip(&pred_query)
                {
                    if ir.rpo[pr] == usize::MAX {
                        continue;
                    }
                    match (resolve_unique_query(arg, &tri_owner, b, max_rpo), expected) {
                        (Resolved::Query(q), Some(eq)) if q == eq => {
                            distinct.insert(q);
                        }
                        (Resolved::Zero, _) => {}
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && distinct.len() >= 2 {
                    tri_roots.insert(phi.value);
                }
            }

            // 3. Find merged `tlas_shr8_lo` (or direct `tlas_lo`) PHIs in `b` covering >= 2 queries in `query_set`.
            let mut tlas_shr8_phis: Vec<Value> = Vec::new();
            let mut tlas_lo_phis: Vec<Value> = Vec::new();
            for phi in &blk.phis {
                if !matches!(phi.reg, Reg::V(_)) {
                    continue;
                }
                let mut shr_matched = HashSet::new();
                let mut lo_matched = HashSet::new();
                for ((&pr, &arg), &expected) in
                    blk.preds.iter().zip(&phi.args).zip(&pred_query)
                {
                    if ir.rpo[pr] == usize::MAX {
                        continue;
                    }
                    let Some(eq) = expected else { continue };
                    if val_tlas_queries(arg, &tlas_shr8_owner, b, max_rpo).contains(&eq) {
                        shr_matched.insert(eq);
                    }
                    if val_tlas_queries(arg, &tlas_lo_owner, b, max_rpo).contains(&eq) {
                        lo_matched.insert(eq);
                    }
                }
                if shr_matched.len() >= 2 && shr_matched.is_subset(&query_set) {
                    tlas_shr8_phis.push(phi.value);
                }
                if lo_matched.len() >= 2 && lo_matched.is_subset(&query_set) {
                    tlas_lo_phis.push(phi.value);
                }
            }

            // Expand `tlas_shr8_phis` forward to `v_lshlrev_b64(..., 8, ...)` / `s_lshl_b64(..., 8)`.
            let mut merged_tlas_lo_vals: HashSet<Value> = tlas_lo_phis.into_iter().collect();
            let mut shr_seen: HashSet<Value> = tlas_shr8_phis.iter().copied().collect();
            let mut shr_work: Vec<Value> = tlas_shr8_phis;
            while let Some(v) = shr_work.pop() {
                if let Some(uses) = ir.inst_uses.get(&v) {
                    for &u in uses {
                        if !ir.dominates(b, u.0)
                            || plan.skipped_blocks.contains(&u.0)
                            || plan.by_header.contains_key(&u.0)
                        {
                            continue;
                        }
                        let ui = ir.inst(u);
                        match (ui.name(), &ui.fields) {
                            ("v_mov_b32" | "s_mov_b32", _)
                                if ui.reads.iter().any(|&(r, rv)| rv == v && is_explicit_read(ui, r)) =>
                            {
                                if let Some(w) = primary_write(ui)
                                    && shr_seen.insert(w)
                                {
                                    shr_work.push(w);
                                }
                            }
                            (
                                "v_lshlrev_b64",
                                Fields::Valu(val),
                            ) if val.src.len() >= 2
                                && const_u32(&val.src[0]) == Some(8)
                                && read_op_word(ui, &val.src[1], 0) == Some(v) =>
                            {
                                if let Some(Operand::Vector { reg, .. }) = val.dst
                                    && let Some(w) = ui.write(Reg::V(reg))
                                {
                                    merged_tlas_lo_vals.insert(w);
                                }
                            }
                            (
                                "s_lshl_b64",
                                Fields::Sop {
                                    src,
                                    dst: Some(Operand::Scalar { code, .. }),
                                    ..
                                },
                            ) if src.len() >= 2
                                && const_u32(&src[1]) == Some(8)
                                && read_op_word(ui, &src[0], 0) == Some(v) =>
                            {
                                if let Some(w) = ui.write(Reg::S(*code)) {
                                    merged_tlas_lo_vals.insert(w);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if let Some(puses) = ir.phi_uses.get(&v) {
                    for &(pb, pi) in puses {
                        if ir.dominates(b, pb)
                            && !plan.skipped_blocks.contains(&pb)
                            && !plan.by_header.contains_key(&pb)
                        {
                            let pv = p.blocks[pb].phis[pi].value;
                            if shr_seen.insert(pv) {
                                shr_work.push(pv);
                            }
                        }
                    }
                }
            }
            // Expand `merged_tlas_lo_vals` through direct copies in dominated blocks.
            let mut lo_work: Vec<Value> = merged_tlas_lo_vals.iter().copied().collect();
            while let Some(v) = lo_work.pop() {
                if let Some(uses) = ir.inst_uses.get(&v) {
                    for &u in uses {
                        if !ir.dominates(b, u.0) {
                            continue;
                        }
                        let ui = ir.inst(u);
                        if matches!(ui.name(), "v_mov_b32" | "s_mov_b32")
                            && ui.reads.iter().any(|&(r, rv)| rv == v && is_explicit_read(ui, r))
                            && let Some(w) = primary_write(ui)
                            && merged_tlas_lo_vals.insert(w)
                        {
                            lo_work.push(w);
                        }
                    }
                }
            }
            if merged_tlas_lo_vals.is_empty() {
                continue;
            }

            // 4. Match all post-merge attribute loads in blocks dominated by `b`!
            let post_sites: Vec<Site> = (0..p.blocks.len())
                .filter(|&sb| {
                    ir.dominates(b, sb)
                        && !plan.skipped_blocks.contains(&sb)
                        && !plan.by_header.contains_key(&sb)
                })
                .flat_map(|sb| (0..p.blocks[sb].insts.len()).map(move |si| (sb, si)))
                .filter(|s| !plan.dead_sites.contains_key(s) && !plan.attr_loads.contains_key(s))
                .collect();

            let inst_roots: HashSet<Value> = inst_vals.into_iter().collect();
            let merged_tlas = TlasInfo {
                kind: TlasKind::Table((0, 0)),
                load_site: (b, 0),
                tlas_lo_vals: merged_tlas_lo_vals,
                tlas_shr8_lo_vals: HashSet::new(),
            };
            let mut merged_attrs = Vec::new();
            let mut merged_dead = Vec::new();
            match find_attr_loads(
                ir,
                st,
                &post_sites,
                &merged_tlas,
                &inst_roots,
                &tri_roots,
                false,
                &mut merged_attrs,
                &mut merged_dead,
            ) {
                Ok(()) if !merged_attrs.is_empty() || !merged_dead.is_empty() => {
                    let midx = plan.merged_queries.len();
                    if why {
                        eprintln!(
                            "HWRT-MERGE M{midx}: block=B{b} queries={queries:?} attrs={} dead={}",
                            merged_attrs.len(),
                            merged_dead.len(),
                        );
                    }
                    plan.merged_queries.push(MergedQuery {
                        merge_block: b,
                        queries,
                        pred_query,
                    });
                    plan.merged_by_block.entry(b).or_default().push(midx);
                    for ds in merged_dead {
                        plan.dead_sites.insert(ds, 0);
                    }
                    for (site, mut al) in merged_attrs {
                        al.source = AttrSource::Merged(midx);
                        plan.attr_loads.insert(site, al);
                    }
                }
                Ok(()) => {}
                Err(reason) => {
                    if why {
                        eprintln!("HWRT-MERGE-SKIP at B{b} queries={queries:?}: {reason}");
                    }
                }
            }
        }
    }
}

/// Builds the execution condition `(reach ∧ guard)` holding at `site`.
pub(crate) fn make_load_cond(st: &crate::structure::Structured, site: Site) -> Vec<(Bool, bool)> {
    let mut cond = Vec::with_capacity(2);
    let reach = st.reach[site.0];
    if reach != Bool::TRUE {
        cond.push((reach, true));
    }
    if let Some(g) = st.guards[site.0][site.1]
        && g != Bool::TRUE
        && g != reach
    {
        cond.push((g, true));
    }
    cond
}

/// If `v` is defined by a guarded VGPR instruction whose guard `def_g` can be
/// `false` when `load_cond` holds, returns `(Some(old_dst), new_can_reach)` where
/// `old_dst` is the pre-instruction VGPR value preserved for `!def_g` lanes and
/// `new_can_reach` is true iff `load_cond ∧ def_g` is satisfiable.
pub(crate) fn guarded_vgpr_split(
    ir: &IrIndex<'_>,
    st: &crate::structure::Structured,
    v: Value,
    load_cond: &[(Bool, bool)],
    meets: &mut crate::structure::Meets,
) -> (Option<Value>, bool) {
    let Some(&def_site) = ir.def_inst.get(&v) else {
        return (None, true);
    };
    let Some(def_g) = st.guards[def_site.0][def_site.1] else {
        return (None, true);
    };
    let inst = ir.inst(def_site);
    let old = inst.writes.iter().find_map(|&(wreg, wval)| {
        if wval == v && matches!(wreg, Reg::V(_)) {
            inst.read(wreg)
        } else {
            None
        }
    });
    let Some(old_v) = old else {
        return (None, true);
    };
    let mut c_false = load_cond.to_vec();
    c_false.push((def_g, false));
    if !st.bools.meet_seen(&c_false, meets) {
        return (None, true);
    }
    let mut c_true = load_cond.to_vec();
    c_true.push((def_g, true));
    let new_can_reach = st.bools.meet_seen(&c_true, meets);
    (Some(old_v), new_can_reach)
}

/// Returns true if `start` matches a member of `set` directly or via `mov` /
/// BDD-reachable guarded old-dst VGPR forwarding.
pub(crate) fn in_set_guarded(
    ir: &IrIndex<'_>,
    st: &crate::structure::Structured,
    start: Value,
    set: &HashSet<Value>,
    load_cond: &[(Bool, bool)],
    meets: &mut crate::structure::Meets,
) -> bool {
    let mut seen = HashSet::new();
    let mut work = vec![start];
    while let Some(cur) = work.pop() {
        if !seen.insert(cur) || seen.len() > 24 {
            continue;
        }
        if set.contains(&cur) {
            return true;
        }
        let (old_v, new_ok) = guarded_vgpr_split(ir, st, cur, load_cond, meets);
        if let Some(ov) = old_v {
            work.push(ov);
        }
        if !new_ok {
            continue;
        }
        if let Some(&site) = ir.def_inst.get(&cur) {
            let inst = ir.inst(site);
            match (inst.name(), &inst.fields) {
                ("v_mov_b32", Fields::Valu(val)) if val.src.len() == 1 => {
                    if let Some(s) = read_op(inst, &val.src[0]) {
                        work.push(s);
                    }
                }
                ("s_mov_b32", Fields::Sop { src, .. }) if src.len() == 1 => {
                    if let Some(s) = read_op(inst, &src[0]) {
                        work.push(s);
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// Classifies 3 `global_load_dwordx3` BLAS triangle-vertex loads into `(v0, v1, v2)`
/// roles (`0` = shared origin subtracted by `v_sub_f32`, `1` = first cross-product edge
/// `v1 - v0`, `2` = second cross-product edge `v2 - v0`).
pub(crate) fn classify_tri_vertex_loads(
    ir: &IrIndex<'_>,
    loads: [Site; 3],
    allowed_blocks: &HashSet<usize>,
) -> [u8; 3] {
    // Follow each load's `.x` (dword 0) through PHIs and scaling `v_mul_f32` to `v_sub_f32`.
    let mut sub_src1_count = [0usize; 3];
    let mut sub_dsts: [Vec<Value>; 3] = [Vec::new(), Vec::new(), Vec::new()];

    for (idx, &site) in loads.iter().enumerate() {
        let Some(w0) = primary_write(ir.inst(site)) else { continue };
        let mut seen = HashSet::new();
        let mut work = vec![w0];
        while let Some(v) = work.pop() {
            if !seen.insert(v) || seen.len() > 32 {
                continue;
            }
            if let Some(us) = ir.inst_uses.get(&v) {
                for &u in us {
                    if !allowed_blocks.contains(&u.0) {
                        continue;
                    }
                    let ui = ir.inst(u);
                    match (ui.name(), &ui.fields) {
                        ("v_sub_f32", Fields::Valu(val)) if val.src.len() >= 2 => {
                            if read_op(ui, &val.src[1]) == Some(v) {
                                sub_src1_count[idx] += 1;
                            } else if read_op(ui, &val.src[0]) == Some(v)
                                && let Some(dw) = primary_write(ui)
                            {
                                sub_dsts[idx].push(dw);
                            }
                        }
                        ("v_mul_f32" | "v_mov_b32", _) => {
                            if ui.reads.iter().any(|&(r, rv)| rv == v && is_explicit_read(ui, r))
                                && let Some(dw) = primary_write(ui)
                            {
                                work.push(dw);
                            }
                        }
                        _ => {}
                    }
                }
            }
            if let Some(ps) = ir.phi_uses.get(&v) {
                for &(pb, pi) in ps {
                    if allowed_blocks.contains(&pb) {
                        work.push(ir.p.blocks[pb].phis[pi].value);
                    }
                }
            }
        }
    }

    // `v0` is the vertex subtracted from both `v1` and `v2` (`sub_src1_count >= 2`).
    let Some(v0_idx) = (0..3).max_by_key(|&i| sub_src1_count[i]).filter(|&i| sub_src1_count[i] >= 2) else {
        // Fallback matching `CS_RaytraceVBuffer` standard emit order `(v1, v0, v2)`.
        return [1, 0, 2];
    };
    let others: Vec<usize> = (0..3).filter(|&i| i != v0_idx).collect();
    // Distinguish `v1` from `v2`: normalized `e1.x = (v1 - v0).x` feeds `src[0]` of
    // `v_mad_f32(..., neg: 4)` (`e1.x * e2.y - e1.y * e2.x`), whereas `e2.x` feeds `src[1]`.
    let feeds_mad_src0 = |idx: usize| -> bool {
        let mut seen = HashSet::new();
        let mut work = sub_dsts[idx].clone();
        while let Some(v) = work.pop() {
            if !seen.insert(v) || seen.len() > 24 {
                continue;
            }
            if let Some(us) = ir.inst_uses.get(&v) {
                for &u in us {
                    if !allowed_blocks.contains(&u.0) {
                        continue;
                    }
                    let ui = ir.inst(u);
                    match (ui.name(), &ui.fields) {
                        ("v_mad_f32", Fields::Valu(val))
                            if val.neg == 4
                                && val.src.len() >= 2
                                && read_op(ui, &val.src[0]) == Some(v) =>
                        {
                            return true;
                        }
                        ("v_mul_f32" | "v_mov_b32", _) => {
                            if ui.reads.iter().any(|&(r, rv)| rv == v && is_explicit_read(ui, r))
                                && let Some(dw) = primary_write(ui)
                            {
                                work.push(dw);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        false
    };
    let (v1_idx, v2_idx) = if feeds_mad_src0(others[0]) {
        (others[0], others[1])
    } else if feeds_mad_src0(others[1]) {
        (others[1], others[0])
    } else {
        (others[0], others[1])
    };
    let mut roles = [0u8; 3];
    roles[v0_idx] = 0;
    roles[v1_idx] = 1;
    roles[v2_idx] = 2;
    roles
}

pub(crate) fn expand_ptr_vals(ir: &IrIndex<'_>, roots: &HashSet<Value>, allowed_blocks: &HashSet<usize>) -> HashSet<Value> {
    let mut set = roots.clone();
    let mut work: Vec<Value> = roots.iter().copied().collect();
    while let Some(v) = work.pop() {
        if let Some(uses) = ir.inst_uses.get(&v) {
            for &u in uses {
                if !allowed_blocks.contains(&u.0) {
                    continue;
                }
                let ui = ir.inst(u);
                if matches!(ui.name(), "v_mov_b32" | "s_mov_b32")
                    && let Some(w) = primary_write(ui)
                    && set.insert(w)
                {
                    work.push(w);
                }
            }
        }
        if let Some(puses) = ir.phi_uses.get(&v) {
            for &(pb, pi) in puses {
                if allowed_blocks.contains(&pb) {
                    let pv = ir.p.blocks[pb].phis[pi].value;
                    if set.insert(pv) {
                        work.push(pv);
                    }
                }
            }
        }
    }
    set
}
