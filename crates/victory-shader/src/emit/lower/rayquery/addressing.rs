use super::*;

mod blas;

pub(crate) use blas::*;

/// Matches `((ptr >> 3) << 6)` in either vector (`v_lshlrev_b64` + `v_lshrrev_b32`)
/// or scalar (`s_lshl_b64` + `s_lshr_b32`) form, stepping through BDD-reachable
/// guarded old-dst VGPR overwrites (e.g. disjoint `s_andn2` branches).
pub(crate) fn match_node_byte_offset(
    ir: &IrIndex<'_>,
    st: &crate::structure::Structured,
    start: Value,
    ptr_set: &HashSet<Value>,
    load_cond: &[(Bool, bool)],
    meets: &mut crate::structure::Meets,
) -> bool {
    let mut seen = HashSet::new();
    let mut work = vec![start];
    while let Some(v) = work.pop() {
        if !seen.insert(v) || seen.len() > 24 {
            continue;
        }
        let (old_v, new_ok) = guarded_vgpr_split(ir, st, v, load_cond, meets);
        if let Some(ov) = old_v {
            work.push(ov);
        }
        if !new_ok {
            continue;
        }
        let Some(&site) = ir.def_inst.get(&v) else {
            continue;
        };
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
            ("v_lshlrev_b64", Fields::Valu(val))
                if val.src.len() >= 2 && const_u32(&val.src[0]) == Some(6) =>
            {
                if let Some(src_lo0) = read_op_word(inst, &val.src[1], 0) {
                    let mut shr_seen = HashSet::new();
                    let mut shr_work = vec![src_lo0];
                    while let Some(src_lo) = shr_work.pop() {
                        if !shr_seen.insert(src_lo) || shr_seen.len() > 16 {
                            continue;
                        }
                        let (so, sn) = guarded_vgpr_split(ir, st, src_lo, load_cond, meets);
                        if let Some(ov) = so {
                            shr_work.push(ov);
                        }
                        if !sn {
                            continue;
                        }
                        if let Some(&shr_site) = ir.def_inst.get(&src_lo) {
                            let shr_inst = ir.inst(shr_site);
                            if shr_inst.name() == "v_mov_b32"
                                && let Fields::Valu(mv) = &shr_inst.fields
                                && mv.src.len() == 1
                                && let Some(ms) = read_op(shr_inst, &mv.src[0])
                            {
                                shr_work.push(ms);
                            } else if shr_inst.name() == "v_lshrrev_b32"
                                && let Fields::Valu(sv) = &shr_inst.fields
                                && sv.src.len() >= 2
                                && const_u32(&sv.src[0]) == Some(3)
                                && let Some(ptr) = read_op(shr_inst, &sv.src[1])
                                && in_set_guarded(ir, st, ptr, ptr_set, load_cond, meets)
                            {
                                return true;
                            }
                        }
                    }
                }
            }
            ("s_lshl_b64", Fields::Sop { src, .. })
                if src.len() >= 2 && const_u32(&src[1]) == Some(6) =>
            {
                if let Some(src_lo) = read_op_word(inst, &src[0], 0) {
                    let src_lo = ir.strip_mov(src_lo);
                    if let Some(&shr_site) = ir.def_inst.get(&src_lo) {
                        let shr_inst = ir.inst(shr_site);
                        if shr_inst.name() == "s_lshr_b32"
                            && let Fields::Sop { src: sv, .. } = &shr_inst.fields
                            && sv.len() >= 2
                            && const_u32(&sv[1]) == Some(3)
                            && let Some(ptr) = read_op(shr_inst, &sv[0])
                            && in_set_guarded(ir, st, ptr, ptr_set, load_cond, meets)
                        {
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// One step of stripping a small constant byte offset (`< 256`) added via
/// `v_or_b32`, `s_or_b32`, `v_add_co_u32`, `v_add_nc_u32`, or `s_add_u32`.
pub(crate) fn peel_const_byte_offset_step(inst: &Inst) -> Option<(Value, u32)> {
    match (inst.name(), &inst.fields) {
        ("v_or_b32" | "v_add_co_u32" | "v_add_nc_u32", Fields::Valu(val)) if val.src.len() >= 2 => {
            if let Some(k) = const_u32(&val.src[0])
                && k < 256
                && let Some(r) = read_op(inst, &val.src[1])
            {
                return Some((r, k));
            }
            if let Some(k) = const_u32(&val.src[1])
                && k < 256
                && let Some(r) = read_op(inst, &val.src[0])
            {
                return Some((r, k));
            }
        }
        ("s_or_b32" | "s_add_u32", Fields::Sop { src, .. }) if src.len() >= 2 => {
            if let Some(k) = const_u32(&src[0])
                && k < 256
                && let Some(r) = read_op(inst, &src[1])
            {
                return Some((r, k));
            }
            if let Some(k) = const_u32(&src[1])
                && k < 256
                && let Some(r) = read_op(inst, &src[0])
            {
                return Some((r, k));
            }
        }
        _ => {}
    }
    None
}

/// Strips small constant byte offsets (`< 256`) added via `v_or_b32`, `s_or_b32`,
/// or `v_add_co_u32`/`v_add_nc_u32`/`s_add_u32`.
pub(crate) fn strip_const_byte_offset(ir: &IrIndex<'_>, mut v: Value, initial_off: i16) -> (Value, u32) {
    let mut off = initial_off.max(0) as u32;
    for _ in 0..4 {
        v = ir.strip_mov(v);
        let Some(&site) = ir.def_inst.get(&v) else {
            break;
        };
        if let Some((next, k)) = peel_const_byte_offset_step(ir.inst(site)) {
            off += k;
            v = next;
            continue;
        }
        break;
    }
    (v, off)
}

/// Matches a TLAS base value (possibly plus a small constant byte offset `< 256`),
/// stepping through `mov` and BDD-reachable guarded old-dst VGPR overwrites.
pub(crate) fn match_tlas_base_with_off(
    ir: &IrIndex<'_>,
    st: &crate::structure::Structured,
    start: Value,
    tlas_lo_vals: &HashSet<Value>,
    load_cond: &[(Bool, bool)],
    meets: &mut crate::structure::Meets,
) -> Option<u32> {
    let mut seen = HashSet::new();
    let mut work = vec![(start, 0u32)];
    while let Some((cur, off)) = work.pop() {
        if !seen.insert((cur, off)) || seen.len() > 24 {
            continue;
        }
        if tlas_lo_vals.contains(&cur) {
            return Some(off);
        }
        let (old_v, new_ok) = guarded_vgpr_split(ir, st, cur, load_cond, meets);
        if let Some(ov) = old_v {
            work.push((ov, off));
        }
        if !new_ok {
            continue;
        }
        if let Some(&site) = ir.def_inst.get(&cur) {
            let inst = ir.inst(site);
            if let Some((next, k)) = peel_const_byte_offset_step(inst) {
                work.push((next, off + k));
            } else if inst.name() == "v_mov_b32"
                && let Fields::Valu(val) = &inst.fields
                && val.src.len() == 1
                && let Some(s) = read_op(inst, &val.src[0])
            {
                work.push((s, off));
            } else if inst.name() == "s_mov_b32"
                && let Fields::Sop { src, .. } = &inst.fields
                && src.len() == 1
                && let Some(s) = read_op(inst, &src[0])
            {
                work.push((s, off));
            }
        }
    }
    None
}

/// Matches `addr = tlas_base + ((inst_ptr >> 3) << 6) + byte_off` (vector OR scalar),
/// tracing through PHI nodes inside `site_blocks` AND BDD-reachable guarded old-dst
/// VGPR overwrites (e.g. disjoint `s_andn2` branches).
#[allow(clippy::too_many_arguments)]
pub(crate) fn match_instance_addr(
    ir: &IrIndex<'_>,
    st: &crate::structure::Structured,
    addr_lo: Value,
    _addr_hi: Value,
    inst_off: i16,
    tlas: &TlasInfo,
    inst_ptrs: &HashSet<Value>,
    site_blocks: &HashSet<usize>,
    load_cond: &[(Bool, bool)],
    meets: &mut crate::structure::Meets,
) -> Option<u32> {
    let off0 = inst_off.max(0) as u32;
    let mut seen = HashSet::new();
    let mut work = vec![(addr_lo, off0)];
    while let Some((cur, off)) = work.pop() {
        if !seen.insert((cur, off)) || seen.len() > 32 {
            continue;
        }
        let (old_v, new_ok) = guarded_vgpr_split(ir, st, cur, load_cond, meets);
        if let Some(ov) = old_v {
            work.push((ov, off));
        }
        if !new_ok {
            continue;
        }
        if let Some(&site) = ir.def_inst.get(&cur) {
            let inst = ir.inst(site);
            if let Some((next, k)) = peel_const_byte_offset_step(inst) {
                work.push((next, off + k));
            }
            match (inst.name(), &inst.fields) {
                ("v_mov_b32", Fields::Valu(val)) if val.src.len() == 1 => {
                    if let Some(s) = read_op(inst, &val.src[0]) {
                        work.push((s, off));
                    }
                    continue;
                }
                ("s_mov_b32", Fields::Sop { src, .. }) if src.len() == 1 => {
                    if let Some(s) = read_op(inst, &src[0]) {
                        work.push((s, off));
                    }
                    continue;
                }
                _ => {}
            }
            let pair = match (inst.name(), &inst.fields) {
                ("v_add_co_u32" | "v_add_nc_u32", Fields::Valu(v)) if v.src.len() >= 2 => {
                    read_op(inst, &v.src[0]).zip(read_op(inst, &v.src[1]))
                }
                ("s_add_u32", Fields::Sop { src, .. }) if src.len() >= 2 => {
                    read_op(inst, &src[0]).zip(read_op(inst, &src[1]))
                }
                _ => None,
            };
            if let Some((a, b)) = pair {
                for (x, y) in [(a, b), (b, a)] {
                    if match_node_byte_offset(ir, st, x, inst_ptrs, load_cond, meets)
                        && let Some(extra) = match_tlas_base_with_off(
                            ir,
                            st,
                            y,
                            &tlas.tlas_lo_vals,
                            load_cond,
                            meets,
                        )
                    {
                        return Some(off + extra);
                    }
                }
            }
        } else if let Some(&(pb, pi)) = ir.def_phi.get(&cur)
            && site_blocks.contains(&pb)
        {
            for &arg in &ir.p.blocks[pb].phis[pi].args {
                work.push((arg, off));
            }
        }
    }
    None
}
