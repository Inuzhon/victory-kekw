use super::super::*;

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
