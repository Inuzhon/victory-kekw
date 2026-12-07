use super::super::*;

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
