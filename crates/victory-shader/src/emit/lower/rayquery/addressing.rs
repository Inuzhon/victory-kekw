use super::*;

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

/// Matches `addr = (blas_base << 8) + ((tri_ptr >> 3) << 6) + off` (or `(blas_base << 8) + off`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn match_blas_tri_addr(
    ir: &IrIndex<'_>,
    st: &crate::structure::Structured,
    addr_lo: Value,
    _addr_hi: Value,
    inst_off: i16,
    blas_bases: &HashSet<Value>,
    tri_ptrs: &HashSet<Value>,
    load_cond: &[(Bool, bool)],
    meets: &mut crate::structure::Meets,
) -> Option<TriNodeOff> {
    if blas_bases.is_empty() {
        return None;
    }
    let is_blas_shl8 = |start: Value, meets: &mut crate::structure::Meets| -> bool {
        let mut seen = HashSet::new();
        let mut work = vec![start];
        while let Some(x) = work.pop() {
            if !seen.insert(x) || seen.len() > 16 {
                continue;
            }
            let (ov, new_ok) = guarded_vgpr_split(ir, st, x, load_cond, meets);
            if let Some(o) = ov {
                work.push(o);
            }
            if !new_ok {
                continue;
            }
            let Some(&s) = ir.def_inst.get(&x) else { continue };
            let si = ir.inst(s);
            if si.name() == "v_mov_b32"
                && let Fields::Valu(mv) = &si.fields
                && mv.src.len() == 1
                && let Some(ms) = read_op(si, &mv.src[0])
            {
                work.push(ms);
                continue;
            }
            if si.name() == "v_lshlrev_b64"
                && let Fields::Valu(sv) = &si.fields
                && sv.src.len() >= 2
                && const_u32(&sv.src[0]) == Some(8)
                && read_op_word(si, &sv.src[1], 0)
                    .is_some_and(|bv| in_set_guarded(ir, st, bv, blas_bases, load_cond, meets))
            {
                return true;
            }
        }
        false
    };

    let is_tri_node_base = |v: Value, meets: &mut crate::structure::Meets| -> bool {
        let v = ir.strip_mov(v);
        let Some(&s) = ir.def_inst.get(&v) else { return false };
        let si = ir.inst(s);
        if !matches!(si.name(), "v_add_co_u32" | "v_add_nc_u32") {
            return false;
        }
        let Fields::Valu(sv) = &si.fields else { return false };
        if sv.src.len() < 2 {
            return false;
        }
        let (Some(sa), Some(sb)) = (read_op(si, &sv.src[0]), read_op(si, &sv.src[1])) else {
            return false;
        };
        (is_blas_shl8(sa, meets) && match_node_byte_offset(ir, st, sb, tri_ptrs, load_cond, meets))
            || (is_blas_shl8(sb, meets) && match_node_byte_offset(ir, st, sa, tri_ptrs, load_cond, meets))
    };

    let is_mul12 = |v: Value| -> bool {
        let v = ir.strip_mov(v);
        let Some(&s) = ir.def_inst.get(&v) else { return false };
        let si = ir.inst(s);
        matches!(si.name(), "v_mul_u32_u24" | "v_mul_lo_u32")
            && matches!(&si.fields, Fields::Valu(sv) if sv.src.len() >= 2 && (const_u32(&sv.src[0]) == Some(12) || const_u32(&sv.src[1]) == Some(12)))
    };

    let mut seen = HashSet::new();
    let mut work = vec![(addr_lo, inst_off.max(0) as u32)];
    while let Some((base_lo, off)) = work.pop() {
        if !seen.insert((base_lo, off)) || seen.len() > 24 {
            continue;
        }
        let (ov, new_ok) = guarded_vgpr_split(ir, st, base_lo, load_cond, meets);
        if let Some(o) = ov {
            work.push((o, off));
        }
        if !new_ok {
            continue;
        }
        // Case 0: Direct BLAS header load `(blas_base << 8) + off` (e.g. offset 60).
        if is_blas_shl8(base_lo, meets) {
            return Some(TriNodeOff::BlasHeader(off));
        }

        let Some(&site) = ir.def_inst.get(&base_lo) else { continue };
        let inst = ir.inst(site);
        if let Some((next, k)) = peel_const_byte_offset_step(inst) {
            work.push((next, off + k));
        }
        if inst.name() == "v_mov_b32"
            && let Fields::Valu(val) = &inst.fields
            && val.src.len() == 1
            && let Some(s) = read_op(inst, &val.src[0])
        {
            work.push((s, off));
            continue;
        }
        if !matches!(inst.name(), "v_add_co_u32" | "v_add_nc_u32") {
            continue;
        }
        let Fields::Valu(v) = &inst.fields else { continue };
        if v.src.len() < 2 {
            continue;
        }
        let (Some(a), Some(b)) = (read_op(inst, &v.src[0]), read_op(inst, &v.src[1])) else {
            continue;
        };

        // Case C: `v_add_co_u32(v_mul_u32_u24(12, vtx_idx), tri_node_base)` (triangle vertex fetch).
        if off == 0
            && ((is_mul12(a) && is_tri_node_base(b, meets))
                || (is_mul12(b) && is_tri_node_base(a, meets)))
        {
            return Some(TriNodeOff::VertexDynamic);
        }

        for (x, y) in [(a, b), (b, a)] {
            if !is_blas_shl8(x, meets) {
                continue;
            }
            // Case A: `y` is directly `((tri_ptr >> 3) << 6)` -> fixed byte offset `off`!
            if match_node_byte_offset(ir, st, y, tri_ptrs, load_cond, meets) {
                return Some(TriNodeOff::Fixed(off));
            }
            // Case B: `y` is `v_add_co_u32(subtri_off, (tri_ptr >> 3) << 6)` where
            //         `subtri_off` is `v_cndmask(52, v_lshl_add_u32(subtri, 2, 52), ...)` or `v_lshl_add_u32(subtri, 2, 52)`!
            let y = ir.strip_mov(y);
            if let Some(&ys) = ir.def_inst.get(&y) {
                let yi = ir.inst(ys);
                if matches!(yi.name(), "v_add_co_u32" | "v_add_nc_u32")
                    && let Fields::Valu(yv) = &yi.fields
                    && yv.src.len() >= 2
                    && let (Some(ya), Some(yb)) = (read_op(yi, &yv.src[0]), read_op(yi, &yv.src[1]))
                {
                    for (p1, p2) in [(ya, yb), (yb, ya)] {
                        if match_node_byte_offset(ir, st, p1, tri_ptrs, load_cond, meets)
                            && is_prim_id_subtri_offset(ir, p2)
                        {
                            return Some(TriNodeOff::PrimIdDynamic);
                        }
                    }
                }
            }
        }
    }
    None
}

/// Checks if `v` is the primitive-index sub-triangle byte offset (`52 + 4 * (tri & 7)`
/// or `cndmask(52, 52 + 4 * subtri, 2 > subtri)`).
pub(crate) fn is_prim_id_subtri_offset(ir: &IrIndex<'_>, v: Value) -> bool {
    let v = ir.strip_mov(v);
    let Some(&s) = ir.def_inst.get(&v) else { return false };
    let inst = ir.inst(s);
    match (inst.name(), &inst.fields) {
        ("v_lshl_add_u32", Fields::Valu(val))
            if val.src.len() >= 3
                && const_u32(&val.src[1]) == Some(2)
                && const_u32(&val.src[2]) == Some(52) =>
        {
            true
        }
        ("v_cndmask_b32", Fields::Valu(val)) if val.src.len() >= 2 => {
            if const_u32(&val.src[0]) == Some(52)
                && let Some(r) = read_op(inst, &val.src[1])
            {
                return is_prim_id_subtri_offset(ir, r);
            }
            if const_u32(&val.src[1]) == Some(52)
                && let Some(r) = read_op(inst, &val.src[0])
            {
                return is_prim_id_subtri_offset(ir, r);
            }
            false
        }
        _ => false,
    }
}

/// Checks if `blas_base_val` explicitly flows into the address of any
/// `global_load_*` inside `allowed_blocks` that is NOT already in
/// `handled_loads` (e.g. vertex position or quantization scale fetch in
/// `CS_RaytraceVBuffer`).
pub(crate) fn blas_base_has_unhandled_load(
    ir: &IrIndex<'_>,
    start: Value,
    handled_loads: &HashSet<Site>,
    allowed_blocks: &HashSet<usize>,
) -> bool {
    let mut seen = HashSet::new();
    let mut work = vec![start];
    while let Some(v) = work.pop() {
        if !seen.insert(v) {
            continue;
        }
        if let Some(uses) = ir.inst_uses.get(&v) {
            for &u in uses {
                if !allowed_blocks.contains(&u.0) {
                    continue;
                }
                let ui = ir.inst(u);
                // Ignore implicit old-dst VGPR reads (register reuse under guard)!
                let explicitly_read = ui
                    .reads
                    .iter()
                    .any(|&(reg, rv)| rv == v && is_explicit_read(ui, reg));
                if !explicitly_read {
                    continue;
                }
                if ui.name().starts_with("global_load_") {
                    if !handled_loads.contains(&u) {
                        if std::env::var("VICTORY_HW_RT_WHY").ok().as_deref() == Some("2") {
                            eprintln!(
                                "  HWRT-WHY2 unhandled BLAS load at B{}:{} ({:#x}) {}",
                                u.0, u.1, ui.machine.offset, ui.name()
                            );
                        }
                        return true;
                    }
                    continue;
                }
                // Only propagate pointer taint through integer/address-calculation/copy ops
                // (never through floating-point math when a dead address register merges with
                // a float on a disjoint control-flow path!).
                let is_addr_op = matches!(
                    ui.name(),
                    "v_mov_b32"
                        | "v_cndmask_b32"
                        | "v_lshlrev_b64"
                        | "v_lshrrev_b64"
                        | "v_lshlrev_b32"
                        | "v_lshrrev_b32"
                        | "v_add_co_u32"
                        | "v_add_co_ci_u32"
                        | "v_add_nc_u32"
                        | "v_sub_co_u32"
                        | "v_sub_co_ci_u32"
                        | "v_sub_nc_u32"
                        | "v_add3_u32"
                        | "v_lshl_add_u32"
                        | "v_or_b32"
                        | "v_and_b32"
                        | "v_xor_b32"
                        | "v_and_or_b32"
                        | "v_or3_b32"
                        | "v_bfi_b32"
                        | "v_bfe_u32"
                );
                if !is_addr_op {
                    continue;
                }
                // Only propagate through vector data outputs (never scalar VCC/SCC carries!).
                for &(wreg, w) in &ui.writes {
                    if matches!(wreg, Reg::V(_)) {
                        work.push(w);
                    }
                }
            }
        }
        if let Some(puses) = ir.phi_uses.get(&v) {
            for &(pb, pi) in puses {
                if allowed_blocks.contains(&pb) && matches!(ir.p.blocks[pb].phis[pi].reg, Reg::V(_)) {
                    work.push(ir.p.blocks[pb].phis[pi].value);
                }
            }
        }
    }
    false
}

/// Marks pre-loop TLAS+48 root load and LDS stack-init `ds_write_b32` /
/// `v_mbcnt_lo_u32_b32` as dead when all their uses lie inside `loop_blocks`
/// (eliminating `SLOT_MEMORY`, LDS, and wave64 `v_mbcnt` from lifted shaders!).
pub(crate) fn collect_dead_preloop_sites(
    ir: &IrIndex<'_>,
    tlas: &TlasInfo,
    header: usize,
    loop_blocks: &HashSet<usize>,
    dead_sites: &mut Vec<Site>,
) {
    // 1. Pre-loop `global_load_dword [TLAS + 48]` feeding `cur_node` PHI in `header`.
    for &lo_v in &tlas.tlas_lo_vals {
        let Some(uses) = ir.inst_uses.get(&lo_v) else { continue };
        for &u in uses {
            if loop_blocks.contains(&u.0) {
                continue;
            }
            let ui = ir.inst(u);
            if ui.name() == "s_or_b32"
                && let Fields::Sop { src, .. } = &ui.fields
                && src.iter().any(|o| const_u32(o) == Some(48))
                && let Some(or_w) = primary_write(ui)
            {
                // Follow `or_w` -> `v_mov_b32` -> `global_load_dword`!
                let mut cand = vec![or_w];
                let mut ci = 0;
                while ci < cand.len() {
                    let cv = cand[ci];
                    ci += 1;
                    if let Some(u2s) = ir.inst_uses.get(&cv) {
                        for &u2 in u2s {
                            if loop_blocks.contains(&u2.0) {
                                continue;
                            }
                            let u2i = ir.inst(u2);
                            if u2i.name() == "v_mov_b32"
                                && let Some(w2) = primary_write(u2i)
                                && !cand.contains(&w2)
                            {
                                cand.push(w2);
                            } else if u2i.name() == "global_load_dword"
                                && let Some(root_val) = primary_write(u2i)
                                && only_feeds_loop(ir, root_val, loop_blocks)
                            {
                                dead_sites.push(u2);
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Pre-loop `ds_write_b32 v_sp, -1` and `v_mbcnt_lo_u32_b32` feeding `header` stack-ptr PHI!
    //    Look at all `header` PHIs whose entry value comes from `v_lshlrev_b32(..., 2, v_mbcnt)`!
    for phi in &ir.p.blocks[header].phis {
        let Some(entry_v) = ir.header_phi_entry_val(phi.value, loop_blocks) else {
            continue;
        };
        let sp = ir.strip_mov(entry_v);
        let Some(&shl_site) = ir.def_inst.get(&sp) else { continue };
        let shl_inst = ir.inst(shl_site);
        if shl_inst.name() != "v_lshlrev_b32" {
            continue;
        }
        let Fields::Valu(sv) = &shl_inst.fields else { continue };
        if sv.src.len() < 2 || const_u32(&sv.src[0]) != Some(2) {
            continue;
        }
        let Some(mb_v) = read_op(shl_inst, &sv.src[1]) else { continue };
        let Some(&mb_site) = ir.def_inst.get(&mb_v) else { continue };
        let mb_name = ir.inst(mb_site).name();
        // Wave32: `v_mbcnt_lo_u32_b32`; Wave64: `v_mbcnt_lo_u32_b32` -> `v_mbcnt_hi_u32_b32`.
        let mb_lo_pair = if mb_name == "v_mbcnt_lo_u32_b32" {
            None
        } else if mb_name == "v_mbcnt_hi_u32_b32" {
            if let Fields::Valu(mv) = &ir.inst(mb_site).fields
                && let Some(lo_op) = mv.src.get(1)
                && let Some(lo_v) = read_op(ir.inst(mb_site), lo_op)
                && let Some(&lo_site) = ir.def_inst.get(&lo_v)
                && ir.inst(lo_site).name() == "v_mbcnt_lo_u32_b32"
            {
                Some((lo_v, lo_site))
            } else {
                continue;
            }
        } else {
            continue;
        };
        // Helper: returns true if `v` has NO explicit instruction use outside `allowed_site` / `loop_blocks`
        // (ignoring implicit old-dst VGPR reads from guarded register reuse!).
        let only_explicitly_used_by = |v: Value, allowed_site: Site| -> bool {
            let inst_ok = ir.inst_uses.get(&v).is_none_or(|us| {
                us.iter().all(|&s| {
                    if s == allowed_site || loop_blocks.contains(&s.0) {
                        return true;
                    }
                    let ui = ir.inst(s);
                    !ui.reads
                        .iter()
                        .any(|&(reg, rv)| rv == v && is_explicit_read(ui, reg))
                })
            });
            if !inst_ok {
                return false;
            }
            // Only allow PHI uses inside `loop_blocks` (or no PHI uses at all).
            ir.phi_uses
                .get(&v)
                .is_none_or(|ps| ps.iter().all(|&(pb, _)| loop_blocks.contains(&pb)))
        };

        // Check all uses of `sp` outside `loop_blocks`: if they are ONLY `ds_write_b32 sp, -1`
        // (and copies into `header`), mark the `ds_write_b32` dead!
        let mut ds_writes = Vec::new();
        let mut all_dead = true;
        if let Some(uses) = ir.inst_uses.get(&sp) {
            for &u in uses {
                if loop_blocks.contains(&u.0) {
                    continue;
                }
                let ui = ir.inst(u);
                if !ui
                    .reads
                    .iter()
                    .any(|&(reg, rv)| rv == sp && is_explicit_read(ui, reg))
                {
                    continue;
                }
                if ui.name() == "ds_write_b32"
                    && let Fields::Ds { data, .. } = &ui.fields
                    && data.first().and_then(|d| read_op(ui, d)).and_then(|dv| ir.const_val(dv)) == Some(u32::MAX)
                {
                    ds_writes.push(u);
                } else if ui.name() == "v_mov_b32"
                    && let Some(w) = primary_write(ui)
                    && only_feeds_loop(ir, w, loop_blocks)
                {
                    // Plain copy into the loop header.
                } else {
                    all_dead = false;
                }
            }
        }
        if all_dead && !ds_writes.is_empty() {
            dead_sites.extend(ds_writes);
            // Also check if `mb_v` has no other explicit uses outside `shl_site`!
            if only_explicitly_used_by(mb_v, shl_site) {
                dead_sites.push(mb_site);
                dead_sites.push(shl_site);
                if let Some((lo_v, lo_site)) = mb_lo_pair
                    && only_explicitly_used_by(lo_v, mb_site)
                {
                    dead_sites.push(lo_site);
                }
            }
        }
    }
}

/// Eliminates dead Template B pre-loop `v_writelane_b32` (wave-stack init) and
/// `v_mbcnt_lo/hi_u32_b32` instructions whose results are only used inside lifted loops.
pub(crate) fn collect_dead_preloop_bvh32_sites(
    ir: &IrIndex<'_>,
    preloop_regs: &[Value],
    all_lifted_blocks: &HashSet<usize>,
    dead_sites: &mut HashMap<Site, u32>,
) {
    let mut visited = HashSet::new();
    let mut work: Vec<Value> = preloop_regs.to_vec();
    while let Some(v) = work.pop() {
        if !visited.insert(v) {
            continue;
        }
        let Some(&site) = ir.def_inst.get(&v) else {
            continue;
        };
        if all_lifted_blocks.contains(&site.0) {
            continue;
        }
        let inst = ir.inst(site);
        let name = inst.name();
        if !matches!(name, "v_writelane_b32" | "v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32") {
            continue;
        }
        // Only eliminate if every explicit use of `v` is inside `all_lifted_blocks` or an already-dead site!
        let only_dead = ir.inst_uses.get(&v).is_none_or(|us| {
            us.iter().all(|&u| {
                if all_lifted_blocks.contains(&u.0) || dead_sites.contains_key(&u) {
                    return true;
                }
                let ui = ir.inst(u);
                !ui.reads
                    .iter()
                    .any(|&(reg, rv)| rv == v && is_explicit_read(ui, reg))
            })
        }) && ir.phi_uses.get(&v).is_none_or(|ps| {
            ps.iter().all(|&(pb, _)| all_lifted_blocks.contains(&pb))
        });
        if only_dead {
            dead_sites.insert(site, 0);
            // For `v_writelane_b32` chain (`14 -> 13 -> 12`) or `v_mbcnt_hi -> v_mbcnt_lo`, follow inputs!
            for &(_, rv) in &inst.reads {
                work.push(rv);
            }
        }
    }
}

/// Returns true if every explicit transitive use of `start` is inside `loop_blocks`.
pub(crate) fn only_feeds_loop(ir: &IrIndex<'_>, start: Value, loop_blocks: &HashSet<usize>) -> bool {
    let mut seen = HashSet::new();
    let mut work = vec![start];
    while let Some(v) = work.pop() {
        if !seen.insert(v) {
            continue;
        }
        if let Some(uses) = ir.inst_uses.get(&v) {
            for &u in uses {
                if loop_blocks.contains(&u.0) {
                    continue;
                }
                let ui = ir.inst(u);
                if !ui
                    .reads
                    .iter()
                    .any(|&(reg, rv)| rv == v && is_explicit_read(ui, reg))
                {
                    continue;
                }
                if ui.name() == "v_mov_b32"
                    && let Some(w) = primary_write(ui)
                {
                    work.push(w);
                } else {
                    return false;
                }
            }
        }
        if let Some(puses) = ir.phi_uses.get(&v) {
            for &(pb, _) in puses {
                if !loop_blocks.contains(&pb) {
                    return false;
                }
            }
        }
    }
    true
}
