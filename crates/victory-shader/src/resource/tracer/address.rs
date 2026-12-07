use super::super::*;

impl<'a> Tracer<'a> {
/// The address of an access that traces to no root parameter (`why`
/// says how it failed): title memory at the address as it stands, in a
/// compute program or a geometry shader.
pub(crate) fn by_address(&self, why: &'static str) -> Result<Address, &'static str> {
    let raw = RAW.contains(&why) || (why == UNTRACKED_HIGH && raw_high());
    if matches!(self.stage, HwStage::Cs | HwStage::Gs) && raw {
        Ok(Address {
            param: MEMORY,
            offset: 0,
            dynamic: None,
            dynamic2: None,
        })
    } else {
        Err(why)
    }
}

/// A global memory address: an SGPR pair plus a VGPR offset, or a VGPR
/// pair.
pub(crate) fn flat_address(
    &self,
    inst: &Inst,
    addr: Option<&Operand>,
    saddr: Option<&Operand>,
    offset: i16,
    known: &[(Bool, bool)],
) -> Result<Address, &'static str> {
    let Some(&Operand::Vector { reg, .. }) = addr else {
        return Err("a global address not in VGPRs");
    };
    let off = offset as i32 as u32;
    match saddr {
        Some(&Operand::Scalar { code, .. }) if code != NULL => {
            let word = |k| Some(self.origin(inst.read(Reg::S(code + k))?));
            let (Some(lo), Some(hi)) = (word(0), word(1)) else {
                return Err("an address not in SGPRs");
            };
            let v = inst.read(Reg::V(reg)).ok_or("a global address")?;
            let mut extra = self.sum(self.vorigin(v, known), known);
            if extra.base.is_some() {
                return Err("an offset from a root parameter");
            }
            extra.offset = extra.offset.wrapping_add(off);
            self.address(lo, hi, extra, known)
        }
        _ => {
            let word = |k| inst.read(Reg::V(reg + k)).map(|v| self.vorigin(v, known));
            let (Some(lo), Some(hi)) = (word(0), word(1)) else {
                return Err("a global address");
            };
            self.address(
                lo,
                hi,
                Sum {
                    base: None,
                    offset: off,
                    dynamic: None,
                },
                known,
            )
        }
    }
}

/// The address `lo` and `hi` hold, plus `extra` (an instruction's
/// immediate and offset register).
pub(crate) fn address(
    &self,
    lo: Term,
    hi: Term,
    extra: Sum,
    known: &[(Bool, bool)],
) -> Result<Address, &'static str> {
    // The high half as the lanes that read through the address hold
    // it, where that is a constant or what a register held on entry
    // (the code clears a table address's high half inside a branch
    // and uses the address after the join).
    let hi = match self.live(hi) {
        t @ Term::Const(_) => t,
        Term::Value(v) if self.inputs[v.0 as usize].is_some() => Term::Value(v),
        _ => hi,
    };
    let s = self.sum(lo, known);
    let (dynamic, dynamic2) = match (s.dynamic, extra.dynamic) {
        (Some(a), Some(b)) => (Some(a), Some(b)),
        (a, b) => (a.or(b), None),
    };
    let base = s.base.ok_or_else(|| self.why_no_base(s.dynamic))?;
    if let Some(pc) = self.getpc(base) {
        if dynamic2.is_some() {
            return Err("an address with two computed terms");
        }
        // A table in the code: the base is the next instruction's offset.
        let high = pc.writes.get(1).map(|w| w.1);
        if !self.high_half(hi, high) && !high.is_some_and(|h| self.carried(hi, h, known)) {
            return Err(UNTRACKED_HIGH);
        }
        // A join of paths into tables in the code is the byte in the code
        // already: each path's `s_getpc_b64` counts as its own offset.
        let joined = s.dynamic.is_some_and(|d| self.code_join(d, known).is_some());
        let first = if joined { 0 } else { pc.machine.offset as u32 + 4 };
        return Ok(Address {
            param: CODE,
            offset: first.wrapping_add(s.offset).wrapping_add(extra.offset),
            dynamic,
            dynamic2: None,
        });
    }
    let reg = self.inputs[base.0 as usize].ok_or("an address not from a root parameter")?;
    let (param, _) = self
        .param_of(reg)
        .ok_or("an address not from a root parameter")?;
    let high = match self.layout[param].root {
        RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap => None,
        RootType::Descriptor => {
            let high = Reg::S(self.stage.user_sgpr(self.layout[param].user_data) + 1);
            let input = self.p.inputs.iter().find(|i| i.0 == high);
            Some(input.ok_or("a root descriptor without its high half")?.1)
        }
        _ => return Err("an address from a root parameter that is no address"),
    };
    // shortcut: with a computed term, a high half that adds anything to the
    // base's is taken as the carry of that term (offsets below 4 GB).
    if !self.high_half(hi, high)
        && !(dynamic.is_some() && high.is_some_and(|h| self.carried(hi, h, known)))
    {
        return Err(UNTRACKED_HIGH);
    }
    Ok(Address {
        param,
        offset: s.offset.wrapping_add(extra.offset),
        dynamic,
        dynamic2,
    })
}

/// `v` written by `s_add_u32 x, src_scc` (or `s_add_u32 src_scc, x`), or
/// `s_mov_b32 v, src_scc` (implicitly `0 + src_scc`): the non-carry term.
pub(crate) fn add_scc(&self, v: Value) -> Option<Term> {
    let inst = self.def(v)?;
    if inst.writes.first()?.1 != v || inst.read(Reg::Scc).is_none() {
        return None;
    }
    let Fields::Sop { src, .. } = &inst.fields else {
        return None;
    };
    match (inst.name(), src.as_slice()) {
        ("s_mov_b32", [Operand::Const(SRC_SCC)]) => Some(Term::Const(0)),
        ("s_add_u32", [x, c] | [c, x])
            if matches!(c, Operand::Const(SRC_SCC))
                && !matches!(x, Operand::Const(SRC_SCC)) =>
        {
            self.term(inst, x)
        }
        _ => None,
    }
}

/// `hi` is `high` (0 for a table), possibly plus a carry.
pub(crate) fn high_half(&self, hi: Term, high: Option<Value>) -> bool {
    let want = high.map_or(Term::Const(0), Term::Value);
    if hi == want {
        return true;
    }
    let Term::Value(v) = hi else {
        return false;
    };
    if self.add_scc(v) == Some(want) {
        return true;
    }
    self.sop2(v, &["s_addc_u32"]).is_some_and(|(_, [a, b])| {
        a == want && b == Term::Const(0) || b == want && a == Term::Const(0)
    })
}

/// `hi` adds something (with carry) to `high`: `s_addc_u32`,
/// `s_add_u32 ... src_scc`, or `v_add_co_ci_u32` with `high` as an operand.
pub(crate) fn carried(&self, hi: Term, high: Value, known: &[(Bool, bool)]) -> bool {
    let Term::Value(v) = hi else { return false };
    if v == high {
        return true;
    }
    // A join ([`Self::code_join`]): every path carries into the table's high half.
    if let Some((b, i)) = self.phis[v.0 as usize] {
        // A path may carry into another table's high half ([`Self::code_join`]).
        let high_of = |t: Term| self.is_high(t, high) || self.code_high(t);
        return self.p.blocks[b].phis[i].args.iter().all(|&a| {
            let t = self.vorigin(a, known);
            if t == Term::Value(v) || high_of(t) {
                return true;
            }
            let Term::Value(x) = t else {
                return false;
            };
            // Computed in VGPRs and taken from the first lane.
            let x = match self.first_lane(x).map(|lane| self.vorigin(lane, known)) {
                Some(Term::Value(y)) => y,
                Some(Term::Const(_)) => return false,
                None => x,
            };
            if !self.runs_value(x, known) {
                return false;
            }
            let Some(inst) = self.def(x) else {
                return false;
            };
            let Fields::Valu(f) = &inst.fields else {
                return false;
            };
            inst.name() == "v_add_co_ci_u32"
                && f.src[..2.min(f.src.len())]
                    .iter()
                    .any(|o| self.vterm(inst, o, known).is_some_and(high_of))
        });
    }
    if let Some(lane) = self.first_lane(v) {
        return self.carried(self.vorigin(lane, known), high, known);
    }
    if let Some(x) = self.add_scc(v) {
        return self.carried(x, high, known);
    }
    if let Some((_, [a, b])) = self.sop2(v, &["s_addc_u32"]) {
        return self.carried(a, high, known) || self.carried(b, high, known);
    }
    let Some(inst) = self.def(v) else {
        return false;
    };
    let Fields::Valu(f) = &inst.fields else {
        return false;
    };
    inst.name() == "v_add_co_ci_u32"
        && self.runs_value(v, known)
        && f.src[..2.min(f.src.len())]
            .iter()
            .any(|o| self.vterm(inst, o, known).is_some_and(|t| self.carried(t, high, known)))
}

pub(crate) fn why_no_base(&self, dynamic: Option<Value>) -> &'static str {
    let Some(v) = dynamic else {
        return "a constant address";
    };
    if let Some(reg) = self.inputs[v.0 as usize] {
        return if self.param_of(reg).is_some() {
            "an address from a root parameter that is no address"
        } else {
            "an address in an SGPR that is no root parameter"
        };
    }
    if self
        .leaves(v)
        .any(|l| self.def(l).is_some_and(|i| i.name() == "s_getpc_b64"))
    {
        return "an address relative to the program counter";
    }
    match self.def(v).map(|i| i.name()) {
        Some(n) if n.starts_with("s_load_") => "an address loaded from memory",
        None => "an address from a phi",
        _ => "an address not from a root parameter",
    }
}

/// The terms of the additions that compute `v`.
pub(crate) fn leaves(&self, v: Value) -> Box<dyn Iterator<Item = Value> + '_> {
    match self.sop2(v, &["s_add_u32", "s_add_i32"]) {
        Some((_, terms)) => Box::new(terms.into_iter().flat_map(move |t| match t {
            Term::Value(x) => self.leaves(x),
            Term::Const(_) => Box::new(std::iter::empty()),
        })),
        None => Box::new(std::iter::once(v)),
    }
}

pub(crate) fn smem_address(
    &self,
    inst: &Inst,
    base: &Operand,
    offset: i32,
    soffset: &Operand,
    known: &[(Bool, bool)],
) -> Result<Address, &'static str> {
    let Operand::Scalar { code, .. } = *base else {
        return Err("an address not in SGPRs");
    };
    let word = |k| Some(self.origin(inst.read(Reg::S(code + k))?));
    let (Some(lo), Some(hi)) = (word(0), word(1)) else {
        return Err("an address not in SGPRs");
    };
    let mut extra = self.sum(
        self.term(inst, soffset)
            .ok_or("an unknown offset operand")?,
        known,
    );
    if extra.base.is_some() {
        return Err("an offset from a root parameter");
    }
    extra.offset = extra.offset.wrapping_add(offset as u32);
    self.address(lo, hi, extra, known)
}

/// The source of the descriptor operand `op` of `inst`, at `at`.
pub(crate) fn descriptor(&self, inst: &Inst, op: &Operand, at: Site) -> Result<Source, &'static str> {
    let Operand::Scalar { code, dwords } = *op else {
        return Err("a descriptor not in SGPRs");
    };
    let mut words = (0..dwords)
        .map(|k| inst.read(Reg::S(code + k)).map(|v| self.origin(v)))
        .collect::<Option<Vec<_>>>()
        .ok_or("a descriptor not in SGPRs")?;
    // A byte access through a buffer descriptor made raw reads what the
    // descriptor's view does with a raw host view (VIctory upstream 0b35b7f).
    if !inst.name().contains("format")
        && let Some(raw) = self.made_raw(&words)
    {
        words = raw.to_vec();
    }
    // Only the lanes that reach and run the access read the descriptor.
    let mut known = Vec::new();
    if let Some(l) = self.lanes {
        known.push((l.reach[at.0], true));
        if let Some(guard) = l.guards[at.0][at.1] {
            known.push((guard, true));
        }
    }
    self.classify(&words, &mut Vec::new(), &mut known)
}
}
