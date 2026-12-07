use super::*;

impl<'a> AddrCtx<'a> {
pub(crate) fn new(
    p: &'a Program,
    st: &'a Structured,
    io: &'a Io,
    res: &'a Resources,
    cs: ComputeIo,
    all: &'a [bool],
) -> Self {
    let n = p.blocks.len();
    let order = reverse_postorder(&p.blocks);
    let mut rpo_index = vec![usize::MAX; n];
    for (idx, &b) in order.iter().enumerate() {
        rpo_index[b] = idx;
    }
    let idom = idoms(&p.blocks, &order, &rpo_index);

    let mut def_inst = HashMap::new();
    let mut def_phi = HashMap::new();
    for (b, block) in p.blocks.iter().enumerate() {
        for (pi, phi) in block.phis.iter().enumerate() {
            def_phi.insert(phi.value, (b, pi));
        }
        for (ii, inst) in block.insts.iter().enumerate() {
            for &(_, v) in &inst.writes {
                def_inst.insert(v, (b, ii));
            }
        }
    }

    let writes_memory = p.blocks.iter().flat_map(|b| &b.insts).any(|inst| {
        let n = inst.name();
        match inst.fields {
            Fields::Buffer { .. } | Fields::Image { .. } => {
                n.contains("store") || n.contains("atomic")
            }
            Fields::Flat { .. } => !n.starts_with("global_load_"),
            Fields::Smem { .. } => n.contains("store") || n.contains("atomic"),
            _ => false,
        }
    });

    let io_map: HashMap<Value, Input> = io.inputs.iter().copied().collect();
    let user_sgprs = cs.user_sgprs();
    let mut reg_inputs = HashMap::new();
    for &(reg, val) in &p.inputs {
        let kind = match io_map.get(&val).copied() {
            Some(Input::ThreadIdInGroup(c)) if c < 3 => InputKind::Tid(usize::from(c)),
            Some(Input::GroupId(_)) => InputKind::GroupUniform,
            Some(_) => InputKind::NonUniform,
            None => match reg {
                Reg::S(c) if c < user_sgprs => InputKind::GroupUniform,
                _ => InputKind::NonUniform,
            },
        };
        reg_inputs.insert(val, kind);
    }

    let waterfall_loads: HashSet<(usize, usize)> = res.waterfall.loads.iter().copied().collect();
    let scalar: HashMap<(usize, usize), Address> = res.scalar.iter().copied().collect();
    let uniform_cfg = compute_uniform_cfg(
        p,
        st,
        all,
        &def_inst,
        &reg_inputs,
        &waterfall_loads,
        &scalar,
        writes_memory,
    );

    Self {
        p,
        st,
        all,
        cs,
        idom,
        uniform_cfg,
        def_inst,
        def_phi,
        waterfall_loads,
        scalar,
        writes_memory,
        reg_inputs,
        eval_memo: RefCell::new(HashMap::new()),
        use_lanes: std::cell::Cell::new(None),
    }
}

pub(crate) fn dominates(&self, a: usize, mut b: usize) -> bool {
    if self.idom.get(b).copied().unwrap_or(usize::MAX) == usize::MAX {
        return false;
    }
    loop {
        if a == b {
            return true;
        }
        let d = self.idom.get(b).copied().unwrap_or(usize::MAX);
        if d == b || d == usize::MAX {
            return false;
        }
        b = d;
    }
}

/// The address of DS instruction `inst` as `counter << shift` for a loop counter of
/// [`Self::strided_counter`]: its bits are those of the counter, moved up by `shift`,
/// and zeros below.
pub(crate) fn strided_addr(&self, inst: &Inst, _b: usize) -> Option<(Value, u32)> {
    let Fields::Ds {
        addr: Some(Operand::Vector { reg, dwords: 1 }),
        ..
    } = &inst.fields
    else {
        return None;
    };
    let v = inst.read(Reg::V(*reg))?;
    let (Some(root), bits) = self.counter_bits(v, 0)? else {
        return None;
    };
    let shift = bits.iter().position(|&b| b == 0)? as u32;
    bits.iter()
        .enumerate()
        .all(|(p, &b)| {
            if (p as u32) < shift {
                b == ZERO_BIT
            } else {
                u32::from(b) == p as u32 - shift
            }
        })
        .then_some((root, shift))
}

/// The bits of `v` as bits of one loop counter of [`Self::strided_counter`] (`bits[p]`:
/// which of its bits is bit `p`, [`ZERO_BIT`] for a zero), through moves, shifts, masks,
/// bit-field extracts and ORs of disjoint bits; `None` for anything else, and for a
/// value made under a guard the lanes looked at do not all hold.
pub(crate) fn counter_bits(&self, v: Value, depth: u32) -> Option<(Option<Value>, [u8; 32])> {
    type Bits = (Option<Value>, [u8; 32]);
    if depth > 32 {
        return None;
    }
    if self.strided_counter(v) {
        let mut bits = [0u8; 32];
        for (p, b) in bits.iter_mut().enumerate() {
            *b = p as u8;
        }
        return Some((Some(v), bits));
    }
    let &(def_b, def_i) = self.def_inst.get(&v)?;
    if self.st.guards[def_b][def_i].is_some_and(|g| !self.lanes_within(g)) {
        return None;
    }
    let inst = &self.p.blocks[def_b].insts[def_i];
    let Fields::Valu(x) = &inst.fields else {
        return None;
    };
    if has_valu_modifiers(x)
        || !matches!(x.dst, Some(Operand::Vector { reg, dwords: 1 }) if inst.write(Reg::V(reg)) == Some(v))
    {
        return None;
    }
    let konst = |k: usize| match x.src.get(k)? {
        Operand::Const(c) => inline(*c),
        Operand::Literal(c) => Some(*c),
        _ => None,
    };
    let of = |k: usize| -> Option<Bits> {
        match x.src.get(k)? {
            Operand::Vector { reg, dwords: 1 } => {
                self.counter_bits(inst.read(Reg::V(*reg))?, depth + 1)
            }
            _ if konst(k) == Some(0) => Some((None, [ZERO_BIT; 32])),
            _ => None,
        }
    };
    let moved = |(root, bits): Bits, by: i32| -> Bits {
        let mut out = [ZERO_BIT; 32];
        for (p, o) in out.iter_mut().enumerate() {
            let from = p as i32 - by;
            if (0..32).contains(&from) {
                *o = bits[from as usize];
            }
        }
        (root, out)
    };
    let masked = |(root, mut bits): Bits, mask: u32| -> Bits {
        for (p, b) in bits.iter_mut().enumerate() {
            if mask >> p & 1 == 0 {
                *b = ZERO_BIT;
            }
        }
        (root, bits)
    };
    let or = |a: Bits, b: Bits| -> Option<Bits> {
        let root = match (a.0, b.0) {
            (Some(x), Some(y)) if x != y => return None,
            (x, y) => x.or(y),
        };
        let mut out = [ZERO_BIT; 32];
        for (p, o) in out.iter_mut().enumerate() {
            *o = match (a.1[p], b.1[p]) {
                (ZERO_BIT, y) => y,
                (x, ZERO_BIT) => x,
                _ => return None,
            };
        }
        Some((root, out))
    };
    match inst.name() {
        "v_mov_b32" => of(0),
        "v_lshlrev_b32" => Some(moved(of(1)?, (konst(0)? & 31) as i32)),
        "v_lshrrev_b32" => Some(moved(of(1)?, -((konst(0)? & 31) as i32))),
        "v_and_b32" => match (konst(0), konst(1)) {
            (Some(m), _) => Some(masked(of(1)?, m)),
            (_, Some(m)) => Some(masked(of(0)?, m)),
            _ => None,
        },
        "v_bfe_u32" => {
            let (off, width) = (konst(1)? & 31, konst(2)? & 31);
            let mask = if width == 0 {
                0
            } else {
                u32::MAX >> (32 - width)
            };
            Some(masked(moved(of(0)?, -(off as i32)), mask))
        }
        "v_lshl_or_b32" => or(moved(of(0)?, (konst(1)? & 31) as i32), of(2)?),
        "v_and_or_b32" => or(masked(of(0)?, konst(1)?), of(2)?),
        "v_or_b32" => or(of(0)?, of(1)?),
        "v_or3_b32" => or(or(of(0)?, of(1)?)?, of(2)?),
        _ => None,
    }
}

/// Whether `v` is a loop counter that stays, for every thread, its linear index in the
/// group modulo the group size: a phi whose forward edges bring that index (plus a
/// multiple of the size) and whose back edges bring the phi plus a multiple of the size.
pub(crate) fn strided_counter(&self, v: Value) -> bool {
    let Some(&(b, pi)) = self.def_phi.get(&v) else {
        return false;
    };
    let [nx, ny, nz] = self.cs.threads.map(u64::from);
    let n = nx * ny * nz;
    if n == 0 || !n.is_power_of_two() {
        return false;
    }
    let block = &self.p.blocks[b];
    let phi = &block.phis[pi];
    let mut back = false;
    for (k, &q) in block.preds.iter().enumerate() {
        let Some(&a) = phi.args.get(k) else {
            return false;
        };
        if self.dominates(b, q) {
            // `a = v + step`, made where every lane on the way back runs it.
            let Some(&(db, di)) = self.def_inst.get(&a) else {
                return false;
            };
            if self.st.guards[db][di].is_some() || !self.dominates(db, q) {
                return false;
            }
            let inst = &self.p.blocks[db].insts[di];
            let Fields::Valu(x) = &inst.fields else {
                return false;
            };
            if has_valu_modifiers(x) || !matches!(inst.name(), "v_add_nc_u32" | "v_add_u32") {
                return false;
            }
            let reads = |k: usize| match x.src.get(k) {
                Some(Operand::Vector { reg, dwords: 1 }) => inst.read(Reg::V(*reg)),
                _ => None,
            };
            let konst = |k: usize| match x.src.get(k)? {
                Operand::Const(c) => inline(*c),
                Operand::Literal(c) => Some(*c),
                _ => None,
            };
            let step = match (reads(0), reads(1)) {
                (_, Some(r)) if r == v => konst(0),
                (Some(r), _) if r == v => konst(1),
                _ => None,
            };
            if !step.is_some_and(|s| u64::from(s) % n == 0) {
                return false;
            }
            back = true;
        } else {
            let mut visiting = HashSet::new();
            let mut hit_cycle = false;
            let Some(SymVal::Linear(e)) = self.eval_val(a, q, &mut visiting, &mut hit_cycle)
            else {
                return false;
            };
            let want = [1, nx, nx * ny];
            let strides_ok = (0..3).all(|c| self.cs.threads[c] <= 1 || e.tid[c] == want[c]);
            if !e.uniforms.is_empty() || e.console_lane != 0 || e.offset % n != 0 || !strides_ok
            {
                return false;
            }
        }
    }
    back
}

pub(crate) fn ds_write_data_const(&self, inst: &Inst, use_block: usize, slot: usize) -> Option<u32> {
    let Fields::Ds { data, .. } = &inst.fields else {
        return None;
    };
    let op = data.get(slot)?;
    let mut visiting = HashSet::new();
    let mut hit_cycle = false;
    match self.eval_operand(inst, op, use_block, &mut visiting, &mut hit_cycle)? {
        SymVal::Const(c) => Some(c),
        _ => None,
    }
}

pub(crate) fn ds_write_data_uniform(&self, inst: &Inst, use_block: usize, slot: usize) -> bool {
    let Fields::Ds { data, .. } = &inst.fields else {
        return false;
    };
    let Some(op) = data.get(slot) else {
        return false;
    };
    self.is_uniform_operand(inst, op, use_block)
}

pub(crate) fn is_uniform_operand(&self, inst: &Inst, op: &Operand, use_block: usize) -> bool {
    match *op {
        Operand::Const(c) => inline(c).is_some(),
        Operand::Literal(_) => true,
        Operand::Scalar { code, .. } if code == NULL => true,
        Operand::Scalar { code, dwords } => {
            if (106..PARKED).contains(&code) {
                return false;
            }
            (0..dwords).all(|k| {
                inst.read(Reg::S(code + k))
                    .is_some_and(|v| self.is_uniform_val_at(v, use_block))
            })
        }
        Operand::Vector { reg, dwords } => (0..dwords).all(|k| {
            inst.read(Reg::V(reg + u16::from(k)))
                .is_some_and(|v| self.is_uniform_val_at(v, use_block))
        }),
        Operand::Attr { .. } => false,
    }
}

pub(crate) fn is_uniform_val_at(&self, v: Value, use_block: usize) -> bool {
    let mut visiting = HashSet::new();
    let mut hit_cycle = false;
    if let Some(sym) = self.eval_val(v, use_block, &mut visiting, &mut hit_cycle) {
        match sym {
            SymVal::Const(_) => return true,
            SymVal::Linear(e) if e.tid == [0, 0, 0] && e.console_lane == 0 => return true,
            _ => {}
        }
    }
    if let Some(&(def_b, _)) = self.def_inst.get(&v).or_else(|| self.def_phi.get(&v))
        && !self.dominates(def_b, use_block)
    {
        return false;
    }
    let mut seen = HashSet::new();
    is_group_uniform_val(
        self.p,
        self.st,
        self.all,
        &self.uniform_cfg,
        &self.def_inst,
        &self.def_phi,
        &self.waterfall_loads,
        &self.scalar,
        self.writes_memory,
        &self.reg_inputs,
        v,
        &mut seen,
    )
}

pub(crate) fn resolve_ds_addr(
    &self,
    inst: &Inst,
    use_block: usize,
    ds_off: u64,
    width: u64,
) -> Option<ResolvedAddr> {
    let Fields::Ds { addr: Some(op), .. } = &inst.fields else {
        return None;
    };
    let mut visiting = HashSet::new();
    let mut hit_cycle = false;
    let sym = self.eval_operand(inst, op, use_block, &mut visiting, &mut hit_cycle)?;
    match sym {
        SymVal::Const(c) => {
            let off = u64::from(c).checked_add(ds_off)?;
            if off.checked_add(width)? > MAX_OFFSET {
                return None;
            }
            Some(ResolvedAddr {
                uniforms: Vec::new(),
                uniform_tz: 32,
                tid: [0; 3],
                console_lane: 0,
                off,
            })
        }
        SymVal::Linear(e) => {
            let off = e.offset.checked_add(ds_off)?;
            if off.checked_add(width)? > MAX_OFFSET {
                return None;
            }
            Some(ResolvedAddr {
                uniforms: e.uniforms,
                uniform_tz: e.uniform_tz,
                tid: e.tid,
                console_lane: e.console_lane,
                off,
            })
        }
        SymVal::MbcntLoZero | SymVal::MbcntHiZero => None,
    }
}

pub(crate) fn eval_operand(
    &self,
    inst: &Inst,
    op: &Operand,
    use_block: usize,
    visiting: &mut HashSet<Value>,
    hit_cycle: &mut bool,
) -> Option<SymVal> {
    match *op {
        Operand::Const(c) => inline(c).map(SymVal::Const),
        Operand::Literal(x) => Some(SymVal::Const(x)),
        Operand::Scalar { code, .. } if code == NULL => Some(SymVal::Const(0)),
        Operand::Scalar { code, dwords: 1 } if !(106..PARKED).contains(&code) => {
            let v = inst.read(Reg::S(code))?;
            self.eval_val(v, use_block, visiting, hit_cycle)
        }
        Operand::Vector { reg, dwords: 1 } => {
            let v = inst.read(Reg::V(reg))?;
            self.eval_val(v, use_block, visiting, hit_cycle)
        }
        _ => None,
    }
}

pub(crate) fn eval_val(
    &self,
    v: Value,
    use_block: usize,
    visiting: &mut HashSet<Value>,
    hit_cycle: &mut bool,
) -> Option<SymVal> {
    if let Some(&kind) = self.reg_inputs.get(&v) {
        return match kind {
            InputKind::Tid(c) => Some(self.tid_sym(c)),
            InputKind::GroupUniform => Some(SymVal::Linear(uniform_unit(v, 0))),
            InputKind::NonUniform => None,
        };
    }

    if let Some(&(def_b, pi)) = self.def_phi.get(&v) {
        if !self.uniform_block(def_b) || !self.dominates(def_b, use_block) {
            return None;
        }
        if let Some(cached) = self
            .eval_memo
            .borrow()
            .get(&(v, self.use_lanes.get()))
            .cloned()
        {
            return cached;
        }
        let phi = &self.p.blocks[def_b].phis[pi];
        if !self.p.blocks[def_b]
            .preds
            .iter()
            .all(|&q| self.uniform_block(q))
        {
            self.eval_memo
                .borrow_mut()
                .insert((v, self.use_lanes.get()), None);
            return None;
        }
        let mut seen = HashSet::new();
        let uniform_ok = phi.args.iter().all(|&a| {
            is_group_uniform_val(
                self.p,
                self.st,
                self.all,
                &self.uniform_cfg,
                &self.def_inst,
                &self.def_phi,
                &self.waterfall_loads,
                &self.scalar,
                self.writes_memory,
                &self.reg_inputs,
                a,
                &mut seen,
            )
        });
        let res = uniform_ok.then(|| SymVal::Linear(uniform_unit(v, 0)));
        self.eval_memo
            .borrow_mut()
            .insert((v, self.use_lanes.get()), res.clone());
        return res;
    }

    let &(def_b, def_i) = self.def_inst.get(&v)?;
    if !self.dominates(def_b, use_block)
        || self.st.guards[def_b][def_i].is_some_and(|g| !self.lanes_within(g))
        || self.waterfall_loads.contains(&(def_b, def_i))
    {
        return None;
    }
    if let Some(cached) = self
        .eval_memo
        .borrow()
        .get(&(v, self.use_lanes.get()))
        .cloned()
    {
        return cached;
    }
    if !visiting.insert(v) {
        *hit_cycle = true;
        return None;
    }

    let inst = &self.p.blocks[def_b].insts[def_i];
    let mut sub_cycle = false;
    let folded = self.eval_inst(inst, def_b, v, visiting, &mut sub_cycle);
    visiting.remove(&v);
    let res = if folded.is_some() {
        folded
    } else if self.uniform_block(def_b) {
        let mut seen = HashSet::new();
        if is_group_uniform_val(
            self.p,
            self.st,
            self.all,
            &self.uniform_cfg,
            &self.def_inst,
            &self.def_phi,
            &self.waterfall_loads,
            &self.scalar,
            self.writes_memory,
            &self.reg_inputs,
            v,
            &mut seen,
        ) {
            let tz = uniform_result_tz(inst, v);
            Some(SymVal::Linear(uniform_unit(v, tz)))
        } else {
            None
        }
    } else {
        None
    };
    if sub_cycle {
        *hit_cycle = true;
    } else {
        self.eval_memo
            .borrow_mut()
            .insert((v, self.use_lanes.get()), res.clone());
    }
    res
}

/// Whether every lane that runs the LDS instruction looked at also runs a vector
/// instruction guarded by `g`, so that it holds what that instruction wrote
/// (`meet` answers yes when it gives up, so this answers no then).
pub(crate) fn lanes_within(&self, g: crate::structure::Bool) -> bool {
    self.use_lanes
        .get()
        .is_some_and(|u| !self.st.bools.meet(&[(u, true), (g, false)]))
}

pub(crate) fn uniform_block(&self, b: usize) -> bool {
    self.all.get(b).copied().unwrap_or(false)
        && self.uniform_cfg.get(b).copied().unwrap_or(false)
}

pub(crate) fn tid_sym(&self, c: usize) -> SymVal {
    let count = u64::from(self.cs.threads[c]);
    if count <= 1 {
        return SymVal::Const(0);
    }
    let max_tid = self.cs.threads[c] - 1;
    let active_bits = u32::BITS - max_tid.leading_zeros();
    let active_mask = if active_bits == 32 {
        u32::MAX
    } else {
        (1u32 << active_bits) - 1
    };
    let mut tid = [0u64; 3];
    tid[c] = 1;
    SymVal::Linear(AddrExpr {
        offset: 0,
        uniforms: Vec::new(),
        uniform_tz: 32,
        tid,
        console_lane: 0,
        known_zero: !active_mask,
        max_val: Some(u64::from(max_tid)),
    })
}

pub(crate) fn eval_inst(
    &self,
    inst: &Inst,
    def_b: usize,
    val: Value,
    visiting: &mut HashSet<Value>,
    hit_cycle: &mut bool,
) -> Option<SymVal> {
    let name = inst.name();
    match &inst.fields {
        Fields::Sop { dst, src, imm } => {
            if !matches!(
                dst,
                Some(Operand::Scalar { code, dwords: 1 })
                    if inst.write(Reg::S(*code)) == Some(val)
            ) {
                return None;
            }
            let mut sop = |k: usize| {
                src.get(k)
                    .and_then(|op| self.eval_operand(inst, op, def_b, visiting, hit_cycle))
            };
            match name {
                "s_mov_b32" => sop(0),
                "s_movk_i32" => Some(SymVal::Const(i32::from(imm.unwrap_or(0) as i16) as u32)),
                "s_add_u32" | "s_add_i32" => sym_add(sop(0)?, sop(1)?),
                "s_addk_i32" => {
                    let a = self.eval_operand(inst, dst.as_ref()?, def_b, visiting, hit_cycle)?;
                    let b = SymVal::Const(i32::from(imm.unwrap_or(0) as i16) as u32);
                    sym_add(a, b)
                }
                "s_mul_i32" => sym_mul(sop(0)?, sop(1)?),
                "s_mulk_i32" => {
                    let a = self.eval_operand(inst, dst.as_ref()?, def_b, visiting, hit_cycle)?;
                    let b = SymVal::Const(i32::from(imm.unwrap_or(0) as i16) as u32);
                    sym_mul(a, b)
                }
                "s_lshl_b32" => sym_shl(sop(0)?, sop(1)?),
                "s_lshl1_add_u32" => sym_add(sym_shl(sop(0)?, SymVal::Const(1))?, sop(1)?),
                "s_lshl2_add_u32" => sym_add(sym_shl(sop(0)?, SymVal::Const(2))?, sop(1)?),
                "s_lshl3_add_u32" => sym_add(sym_shl(sop(0)?, SymVal::Const(3))?, sop(1)?),
                "s_lshl4_add_u32" => sym_add(sym_shl(sop(0)?, SymVal::Const(4))?, sop(1)?),
                "s_and_b32" => sym_and(sop(0)?, sop(1)?),
                "s_or_b32" => sym_or(sop(0)?, sop(1)?),
                _ => None,
            }
        }
        Fields::Valu(v) => {
            if has_valu_modifiers(v)
                || !matches!(
                    v.dst,
                    Some(Operand::Vector { reg, dwords: 1 })
                        if inst.write(Reg::V(reg)) == Some(val)
                )
            {
                return None;
            }
            let mut src = |k: usize| {
                v.src
                    .get(k)
                    .and_then(|op| self.eval_operand(inst, op, def_b, visiting, hit_cycle))
            };
            match name {
                "v_mov_b32" => src(0),
                "v_add_nc_u32" | "v_add_u32" | "v_add_co_u32" => sym_add(src(0)?, src(1)?),
                "v_add3_u32" => sym_add(sym_add(src(0)?, src(1)?)?, src(2)?),
                "v_mul_lo_u32" => sym_mul(src(0)?, src(1)?),
                "v_mul_u32_u24" | "v_mul_i32_i24" => {
                    let signed = name.ends_with("i24");
                    sym_mul24(src(0)?, src(1)?, signed)
                }
                "v_mad_u32_u24" | "v_mad_i32_i24" => {
                    let signed = name.ends_with("i24");
                    let prod = sym_mul24(src(0)?, src(1)?, signed)?;
                    sym_add(prod, src(2)?)
                }
                "v_lshlrev_b32" => sym_shl(src(1)?, src(0)?),
                "v_lshl_add_u32" => sym_add(sym_shl(src(0)?, src(1)?)?, src(2)?),
                "v_add_lshl_u32" => sym_shl(sym_add(src(0)?, src(1)?)?, src(2)?),
                "v_lshl_or_b32" => sym_or(sym_shl(src(0)?, src(1)?)?, src(2)?),
                "v_and_b32" => sym_and(src(0)?, src(1)?),
                "v_or_b32" => sym_or(src(0)?, src(1)?),
                "v_bfe_u32" => match (src(0)?, src(1)?, src(2)?) {
                    (x, SymVal::Const(0), SymVal::Const(w)) => {
                        let w = w & 31;
                        if w == 0 {
                            Some(SymVal::Const(0))
                        } else {
                            let mask = (1u32 << w) - 1;
                            sym_and(x, SymVal::Const(mask))
                        }
                    }
                    _ => None,
                },
                "v_mbcnt_lo_u32_b32" => match (src(0)?, src(1)?) {
                    (SymVal::Const(u32::MAX), SymVal::Const(0)) => Some(SymVal::MbcntLoZero),
                    (SymVal::Const(u32::MAX), SymVal::MbcntHiZero) => Some(console_lane_sym()),
                    _ => None,
                },
                "v_mbcnt_hi_u32_b32" => match (src(0)?, src(1)?) {
                    (SymVal::Const(u32::MAX), SymVal::Const(0)) => Some(SymVal::MbcntHiZero),
                    (SymVal::Const(u32::MAX), SymVal::MbcntLoZero) => Some(console_lane_sym()),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}
}
