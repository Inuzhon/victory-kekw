use super::*;

pub(crate) fn has_valu_modifiers(v: &crate::gfx10::Valu) -> bool {
    v.neg != 0
        || v.abs != 0
        || v.neg_hi != 0
        || v.opsel != 0
        || v.opsel_hi != 0
        || v.clamp
        || v.omod != 0
        || v.sdwa.is_some()
        || v.dpp.is_some()
}

pub(crate) fn uniform_unit(val: Value, tz: u32) -> AddrExpr {
    let known_zero = if tz >= 32 {
        u32::MAX
    } else if tz == 0 {
        0
    } else {
        (1u32 << tz) - 1
    };
    AddrExpr {
        offset: 0,
        uniforms: vec![(val, 1)],
        uniform_tz: tz,
        tid: [0; 3],
        console_lane: 0,
        known_zero,
        max_val: None,
    }
}

pub(crate) fn console_lane_sym() -> SymVal {
    SymVal::Linear(AddrExpr {
        offset: 0,
        uniforms: Vec::new(),
        uniform_tz: 32,
        tid: [0; 3],
        console_lane: 1,
        known_zero: !63,
        max_val: Some(63),
    })
}

pub(crate) fn known_zero_of(s: &SymVal) -> u32 {
    match s {
        SymVal::Const(c) => !c,
        SymVal::Linear(e) => e.known_zero,
        SymVal::MbcntLoZero | SymVal::MbcntHiZero => !63,
    }
}

pub(crate) fn max_u24_bound(s: &SymVal, signed: bool) -> Option<u64> {
    let limit = if signed { 1u64 << 23 } else { 1u64 << 24 };
    let v = match s {
        SymVal::Const(c) => u64::from(*c),
        SymVal::Linear(e) => e.max_val?,
        SymVal::MbcntLoZero | SymVal::MbcntHiZero => 63,
    };
    (v < limit).then_some(v)
}

pub(crate) fn merge_uniforms(a: &[(Value, u32)], b: &[(Value, u32)]) -> Option<Vec<(Value, u32)>> {
    let mut out: Vec<(Value, u32)> = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].0.0.cmp(&b[j].0.0) {
            std::cmp::Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                let sum = a[i].1.checked_add(b[j].1)?;
                out.push((a[i].0, sum));
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    Some(out)
}

pub(crate) fn tz_mask(tz: u32) -> u32 {
    if tz >= 32 {
        u32::MAX
    } else if tz == 0 {
        0
    } else {
        (1u32 << tz) - 1
    }
}

pub(crate) fn sym_add(a: SymVal, b: SymVal) -> Option<SymVal> {
    match (a, b) {
        (SymVal::Const(x), SymVal::Const(y)) => Some(SymVal::Const(x.wrapping_add(y))),
        (SymVal::Linear(mut e), SymVal::Const(c)) | (SymVal::Const(c), SymVal::Linear(mut e)) => {
            if u64::from(c) >= MAX_OFFSET {
                return None;
            }
            let off = e.offset.checked_add(u64::from(c))?;
            if off >= MAX_OFFSET {
                return None;
            }
            let tz = e.known_zero.trailing_ones().min(c.trailing_zeros());
            e.offset = off;
            e.known_zero = tz_mask(tz);
            e.max_val = e
                .max_val
                .and_then(|m| m.checked_add(u64::from(c)))
                .filter(|&m| m <= u64::from(u32::MAX));
            Some(SymVal::Linear(e))
        }
        (SymVal::Linear(ea), SymVal::Linear(eb)) => {
            let off = ea.offset.checked_add(eb.offset)?;
            if off >= MAX_OFFSET {
                return None;
            }
            let uniforms = merge_uniforms(&ea.uniforms, &eb.uniforms)?;
            let uniform_tz = ea.uniform_tz.min(eb.uniform_tz);
            let mut tid = [0u64; 3];
            for d in 0..3 {
                tid[d] = ea.tid[d].checked_add(eb.tid[d])?;
                if tid[d] >= MAX_OFFSET {
                    return None;
                }
            }
            let console_lane = ea.console_lane.checked_add(eb.console_lane)?;
            if console_lane >= MAX_OFFSET {
                return None;
            }
            let tz = ea.known_zero.trailing_ones().min(eb.known_zero.trailing_ones());
            let max_val = match (ea.max_val, eb.max_val) {
                (Some(ma), Some(mb)) => ma.checked_add(mb).filter(|&m| m <= u64::from(u32::MAX)),
                _ => None,
            };
            Some(SymVal::Linear(AddrExpr {
                offset: off,
                uniforms,
                uniform_tz,
                tid,
                console_lane,
                known_zero: tz_mask(tz),
                max_val,
            }))
        }
        _ => None,
    }
}

pub(crate) fn sym_shl(x: SymVal, shift: SymVal) -> Option<SymVal> {
    let SymVal::Const(raw) = shift else {
        return None;
    };
    let s = raw & 31;
    match x {
        SymVal::Const(c) => Some(SymVal::Const(c.wrapping_shl(s))),
        SymVal::Linear(mut e) => {
            if s > 20 {
                return None;
            }
            let factor_u64 = 1u64 << s;
            let factor_u32 = u32::try_from(factor_u64).ok()?;
            let off = e.offset.checked_mul(factor_u64)?;
            if off >= MAX_OFFSET {
                return None;
            }
            for (_, coeff) in &mut e.uniforms {
                *coeff = coeff.checked_mul(factor_u32)?;
            }
            e.uniform_tz = if e.uniforms.is_empty() {
                32
            } else {
                e.uniform_tz.saturating_add(s).min(32)
            };
            for c in &mut e.tid {
                *c = c.checked_mul(factor_u64)?;
                if *c >= MAX_OFFSET {
                    return None;
                }
            }
            e.console_lane = e.console_lane.checked_mul(factor_u64)?;
            if e.console_lane >= MAX_OFFSET {
                return None;
            }
            e.offset = off;
            e.known_zero = e.known_zero.wrapping_shl(s) | tz_mask(s);
            e.max_val = e
                .max_val
                .and_then(|m| m.checked_mul(factor_u64))
                .filter(|&m| m <= u64::from(u32::MAX));
            Some(SymVal::Linear(e))
        }
        _ => None,
    }
}

pub(crate) fn sym_mul(a: SymVal, b: SymVal) -> Option<SymVal> {
    match (a, b) {
        (SymVal::Const(x), SymVal::Const(y)) => Some(SymVal::Const(x.wrapping_mul(y))),
        (SymVal::Linear(mut e), SymVal::Const(k)) | (SymVal::Const(k), SymVal::Linear(mut e)) => {
            if k == 0 {
                return Some(SymVal::Const(0));
            }
            let k64 = u64::from(k);
            if k64 >= MAX_OFFSET {
                return None;
            }
            let off = e.offset.checked_mul(k64)?;
            if off >= MAX_OFFSET {
                return None;
            }
            for (_, coeff) in &mut e.uniforms {
                *coeff = coeff.checked_mul(k)?;
            }
            e.uniform_tz = if e.uniforms.is_empty() {
                32
            } else {
                e.uniform_tz.saturating_add(k.trailing_zeros()).min(32)
            };
            for c in &mut e.tid {
                *c = c.checked_mul(k64)?;
                if *c >= MAX_OFFSET {
                    return None;
                }
            }
            e.console_lane = e.console_lane.checked_mul(k64)?;
            if e.console_lane >= MAX_OFFSET {
                return None;
            }
            e.offset = off;
            let tz = e
                .known_zero
                .trailing_ones()
                .saturating_add(k.trailing_zeros())
                .min(32);
            e.known_zero = tz_mask(tz);
            e.max_val = e
                .max_val
                .and_then(|m| m.checked_mul(k64))
                .filter(|&m| m <= u64::from(u32::MAX));
            Some(SymVal::Linear(e))
        }
        _ => None,
    }
}

pub(crate) fn sym_mul24(a: SymVal, b: SymVal, signed: bool) -> Option<SymVal> {
    max_u24_bound(&a, signed)?;
    max_u24_bound(&b, signed)?;
    sym_mul(a, b)
}

pub(crate) fn sym_and(a: SymVal, b: SymVal) -> Option<SymVal> {
    match (a, b) {
        (SymVal::Const(x), SymVal::Const(y)) => Some(SymVal::Const(x & y)),
        (SymVal::Linear(e), SymVal::Const(mask)) | (SymVal::Const(mask), SymVal::Linear(e)) => {
            let active = !e.known_zero;
            ((mask & active) == active).then_some(SymVal::Linear(e))
        }
        _ => None,
    }
}

pub(crate) fn sym_or(a: SymVal, b: SymVal) -> Option<SymVal> {
    if let (SymVal::Const(x), SymVal::Const(y)) = (&a, &b) {
        return Some(SymVal::Const(x | y));
    }
    let active_a = !known_zero_of(&a);
    let active_b = !known_zero_of(&b);
    if (active_a & active_b) != 0 {
        return None;
    }
    let SymVal::Linear(mut e) = sym_add(a, b)? else {
        return None;
    };
    e.known_zero = !(active_a | active_b);
    Some(SymVal::Linear(e))
}

/// Computes blocks reachable from entry using only group-uniform scalar branches and `all` blocks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_uniform_cfg(
    p: &Program,
    st: &Structured,
    all: &[bool],
    def_inst: &HashMap<Value, (usize, usize)>,
    reg_inputs: &HashMap<Value, InputKind>,
    waterfall_loads: &HashSet<(usize, usize)>,
    scalar: &HashMap<(usize, usize), Address>,
    writes_memory: bool,
) -> Vec<bool> {
    let n = p.blocks.len();
    let mut bad_branch = vec![false; n];
    for (b, block) in p.blocks.iter().enumerate().take(st.exits.len()) {
        if !all[b] {
            continue;
        }
        if let LaneExit::Branch {
            taken,
            not_taken,
            when,
        } = st.exits[b]
        {
            let scalar_or_wide = st.wide.contains(&b)
                || st
                    .bools
                    .support(when)
                    .iter()
                    .all(|a| matches!(a, Atom::Uniform(_)))
                || (all[taken] && all[not_taken]);
            if scalar_or_wide {
                bad_branch[b] = !is_uniform_branch(
                    p,
                    st,
                    all,
                    def_inst,
                    reg_inputs,
                    waterfall_loads,
                    scalar,
                    writes_memory,
                    block,
                );
            }
        }
    }

    // Propagate conservatively: any block downstream of a non-group-uniform scalar/wide branch
    // is marked non-uniform.
    let mut non_uniform = vec![false; n];
    let mut queue = VecDeque::new();
    for b in 0..n {
        if bad_branch[b]
            && let LaneExit::Branch {
                taken, not_taken, ..
            } = st.exits[b]
        {
            for t in [taken, not_taken] {
                if !non_uniform[t] {
                    non_uniform[t] = true;
                    queue.push_back(t);
                }
            }
        }
    }
    while let Some(b) = queue.pop_front() {
        for t in p.blocks[b].exit.successors() {
            if !non_uniform[t] {
                non_uniform[t] = true;
                queue.push_back(t);
            }
        }
    }
    all.iter().enumerate().map(|(b, &a)| a && !non_uniform[b]).collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn is_uniform_branch(
    p: &Program,
    st: &Structured,
    all: &[bool],
    def_inst: &HashMap<Value, (usize, usize)>,
    reg_inputs: &HashMap<Value, InputKind>,
    waterfall_loads: &HashSet<(usize, usize)>,
    scalar: &HashMap<(usize, usize), Address>,
    writes_memory: bool,
    block: &Block,
) -> bool {
    let Some(last) = block.insts.last() else {
        return false;
    };
    if !last.name().starts_with("s_cbranch_scc") {
        return false;
    }
    let Some(scc) = last.read(Reg::Scc) else {
        return false;
    };
    let all_true = vec![true; p.blocks.len()];
    let def_phi = HashMap::new();
    let mut seen = HashSet::new();
    is_group_uniform_val(
        p,
        st,
        all,
        &all_true,
        def_inst,
        &def_phi,
        waterfall_loads,
        scalar,
        writes_memory,
        reg_inputs,
        scc,
        &mut seen,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn is_group_uniform_val(
    p: &Program,
    st: &Structured,
    all: &[bool],
    uniform_cfg: &[bool],
    def_inst: &HashMap<Value, (usize, usize)>,
    def_phi: &HashMap<Value, (usize, usize)>,
    waterfall_loads: &HashSet<(usize, usize)>,
    scalar: &HashMap<(usize, usize), Address>,
    writes_memory: bool,
    reg_inputs: &HashMap<Value, InputKind>,
    v: Value,
    seen: &mut HashSet<Value>,
) -> bool {
    if let Some(&kind) = reg_inputs.get(&v) {
        return kind == InputKind::GroupUniform;
    }
    if !seen.insert(v) {
        return true;
    }

    if let Some(&(b, pi)) = def_phi.get(&v) {
        if !all[b] || !uniform_cfg[b] {
            return false;
        }
        if !p.blocks[b].preds.iter().all(|&q| all[q] && uniform_cfg[q]) {
            return false;
        }
        return p.blocks[b].phis[pi].args.iter().all(|&a| {
            is_group_uniform_val(
                p,
                st,
                all,
                uniform_cfg,
                def_inst,
                def_phi,
                waterfall_loads,
                scalar,
                writes_memory,
                reg_inputs,
                a,
                seen,
            )
        });
    }

    let Some(&(b, i)) = def_inst.get(&v) else {
        return false;
    };
    if !all[b] || !uniform_cfg[b] || st.guards[b][i].is_some() || waterfall_loads.contains(&(b, i)) {
        return false;
    }
    let inst = &p.blocks[b].insts[i];
    let name = inst.name();
    let check_op = |op: &Operand, seen: &mut HashSet<Value>| -> bool {
        match *op {
            Operand::Const(c) => inline(c).is_some(),
            Operand::Literal(_) => true,
            Operand::Scalar { code, .. } if code == NULL => true,
            Operand::Scalar { code, dwords } => {
                if (106..PARKED).contains(&code) {
                    return false;
                }
                (0..dwords).all(|k| {
                    inst.read(Reg::S(code + k)).is_some_and(|rv| {
                        is_group_uniform_val(
                            p,
                            st,
                            all,
                            uniform_cfg,
                            def_inst,
                            def_phi,
                            waterfall_loads,
                            scalar,
                            writes_memory,
                            reg_inputs,
                            rv,
                            seen,
                        )
                    })
                })
            }
            Operand::Vector { reg, dwords } => (0..dwords).all(|k| {
                inst.read(Reg::V(reg + u16::from(k))).is_some_and(|rv| {
                    is_group_uniform_val(
                        p,
                        st,
                        all,
                        uniform_cfg,
                        def_inst,
                        def_phi,
                        waterfall_loads,
                        scalar,
                        writes_memory,
                        reg_inputs,
                        rv,
                        seen,
                    )
                })
            }),
            Operand::Attr { .. } => false,
        }
    };

    match &inst.fields {
        Fields::Sop { src, .. } => {
            if matches!(
                name,
                "s_memtime" | "s_memrealtime" | "s_getreg_b32" | "s_getpc_b64" | "s_sendmsg"
            ) || name.contains("readfirstlane")
                || name.contains("readlane")
            {
                return false;
            }
            if src.iter().any(|op| {
                matches!(*op, Operand::Attr { .. })
                    || matches!(*op, Operand::Const(c) if inline(c).is_none() && c != 253)
            }) {
                return false;
            }
            inst.reads.iter().all(|&(r, rv)| match r {
                Reg::S(c) if (106..PARKED).contains(&c) => false,
                Reg::Scc | Reg::S(_) | Reg::V(_) => is_group_uniform_val(
                    p,
                    st,
                    all,
                    uniform_cfg,
                    def_inst,
                    def_phi,
                    waterfall_loads,
                    scalar,
                    writes_memory,
                    reg_inputs,
                    rv,
                    seen,
                ),
            })
        }
        Fields::Smem {
            base,
            soffset,
            cache,
            ..
        } => {
            let immutable_source = scalar.get(&(b, i)).is_some_and(|a| {
                a.param == CODE || (a.param != MEMORY && a.dynamic.is_none() && !writes_memory)
            });
            name.starts_with("s_load_dword")
                && !cache.glc
                && !cache.slc
                && immutable_source
                && check_op(base, seen)
                && check_op(soffset, seen)
        }
        Fields::Valu(valu) => {
            let is_primary_dst = match valu.dst {
                Some(Operand::Vector { reg, dwords }) => {
                    (0..dwords).any(|k| inst.write(Reg::V(reg + u16::from(k))) == Some(v))
                }
                Some(Operand::Scalar { code, dwords }) => {
                    (0..dwords).any(|k| inst.write(Reg::S(code + k)) == Some(v))
                }
                _ => false,
            };
            let safe_valu = matches!(
                name,
                "v_mov_b32"
                    | "v_add_nc_u32"
                    | "v_add_u32"
                    | "v_add_co_u32"
                    | "v_add3_u32"
                    | "v_sub_nc_u32"
                    | "v_subrev_nc_u32"
                    | "v_sub_co_u32"
                    | "v_subrev_co_u32"
                    | "v_mul_lo_u32"
                    | "v_mul_hi_u32"
                    | "v_mul_hi_i32"
                    | "v_mul_u32_u24"
                    | "v_mul_i32_i24"
                    | "v_mad_u32_u24"
                    | "v_mad_i32_i24"
                    | "v_lshlrev_b32"
                    | "v_lshrrev_b32"
                    | "v_ashrrev_i32"
                    | "v_lshl_add_u32"
                    | "v_add_lshl_u32"
                    | "v_lshl_or_b32"
                    | "v_and_b32"
                    | "v_or_b32"
                    | "v_xor_b32"
                    | "v_and_or_b32"
                    | "v_or3_b32"
                    | "v_xor3_b32"
                    | "v_xad_u32"
                    | "v_bfe_u32"
                    | "v_bfe_i32"
                    | "v_bfi_b32"
                    | "v_bfrev_b32"
                    | "v_bcnt_u32_b32"
                    | "v_min_u32"
                    | "v_max_u32"
                    | "v_min_i32"
                    | "v_max_i32"
                    | "v_min3_u32"
                    | "v_max3_u32"
                    | "v_min3_i32"
                    | "v_max3_i32"
                    | "v_med3_u32"
                    | "v_med3_i32"
                    | "v_alignbit_b32"
                    | "v_alignbyte_b32"
            );
            if has_valu_modifiers(valu) || !safe_valu || !is_primary_dst {
                return false;
            }
            let bad_read = inst.reads.iter().any(|&(r, _)| match r {
                Reg::Scc => true,
                Reg::S(c) => (106..PARKED).contains(&c) && c != EXEC && c != EXEC + 1,
                _ => false,
            });
            !bad_read && valu.src.iter().all(|op| check_op(op, seen))
        }
        _ => false,
    }
}

pub(crate) fn uniform_result_tz(inst: &Inst, v: Value) -> u32 {
    let const_op = |op: &Operand| match *op {
        Operand::Const(c) => inline(c),
        Operand::Literal(x) => Some(x),
        Operand::Scalar { code, .. } if code == NULL => Some(0),
        _ => None,
    };
    match (inst.name(), &inst.fields) {
        (
            "s_and_b32",
            Fields::Sop {
                dst: Some(Operand::Scalar { code, dwords: 1 }),
                src,
                ..
            },
        ) if inst.write(Reg::S(*code)) == Some(v) => src
            .iter()
            .filter_map(const_op)
            .map(u32::trailing_zeros)
            .max()
            .unwrap_or(0),
        ("v_and_b32", Fields::Valu(valu))
            if matches!(
                valu.dst,
                Some(Operand::Vector { reg, dwords: 1 }) if inst.write(Reg::V(reg)) == Some(v)
            ) =>
        {
            valu.src
                .iter()
                .filter_map(const_op)
                .map(u32::trailing_zeros)
                .max()
                .unwrap_or(0)
        }
        (
            "s_lshl_b32",
            Fields::Sop {
                dst: Some(Operand::Scalar { code, dwords: 1 }),
                src,
                ..
            },
        ) if inst.write(Reg::S(*code)) == Some(v) => {
            src.get(1).and_then(const_op).map_or(0, |s| s & 31)
        }
        ("v_lshlrev_b32", Fields::Valu(valu))
            if matches!(
                valu.dst,
                Some(Operand::Vector { reg, dwords: 1 }) if inst.write(Reg::V(reg)) == Some(v)
            ) =>
        {
            valu.src.first().and_then(const_op).map_or(0, |s| s & 31)
        }
        _ => 0,
    }
}
