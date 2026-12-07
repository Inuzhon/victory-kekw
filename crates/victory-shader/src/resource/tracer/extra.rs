use super::super::*;

impl<'a> Tracer<'a> {
/// For `v_readlane_b32` of a constant lane: the SGPR spilled to that
/// lane, found by following the VGPR's `v_writelane_b32` writes.
pub(crate) fn restored(&self, inst: &Inst, block: Option<usize>) -> Option<Moved> {
    let Fields::Valu(v) = &inst.fields else {
        return None;
    };
    if inst.name() != "v_readlane_b32" || !plain_lane(v) {
        return None;
    }
    let [Operand::Vector { reg, .. }, lane] = v.src[..] else {
        return None;
    };
    let lane = lane_of(lane)?;
    if lane >= if self.p.wave64 { 64 } else { 32 } {
        return None;
    }
    self.spilled(inst.read(Reg::V(reg))?, lane, block, &mut Vec::new())
        .ok()
        .flatten()
}

/// What lane `lane` of VGPR value `v` holds: `Ok(None)` for a phi in
/// `seen` (already being resolved), `Err` if not a spilled SGPR.
pub(crate) fn spilled(
    &self,
    v: Value,
    lane: u32,
    block: Option<usize>,
    seen: &mut Vec<Value>,
) -> Result<Option<Moved>, ()> {
    if let Some((b, i)) = self.phis[v.0 as usize] {
        if block.is_some() {
            return Err(());
        }
        if seen.contains(&v) {
            return Ok(None);
        }
        seen.push(v);
        let mut found = None;
        for &a in &self.p.blocks[b].phis[i].args {
            if let Some(m) = self.spilled(a, lane, block, seen)? {
                if found.is_some_and(|f| f != m) {
                    return Err(());
                }
                found = Some(m);
            }
        }
        return Ok(found);
    }
    let site = self.defs[v.0 as usize].ok_or(())?;
    if block.is_some_and(|b| site.0 != b) {
        return Err(());
    }
    let inst = self.inst(site);
    let Fields::Valu(w) = &inst.fields else {
        return Err(());
    };
    let (Some(Operand::Vector { reg, .. }), [value, at]) = (w.dst, &w.src[..]) else {
        return Err(());
    };
    if inst.name() != "v_writelane_b32" || !plain_lane(w) {
        return Err(());
    }
    let written = lane_of(*at).ok_or(())?;
    if written >= if self.p.wave64 { 64 } else { 32 } {
        return Err(());
    }
    if written != lane {
        return self.spilled(inst.read(Reg::V(reg)).ok_or(())?, lane, block, seen);
    }
    match *value {
        Operand::Scalar { code, .. } if code != NULL => {
            inst.read(Reg::S(code)).map(Moved::Value)
        }
        Operand::Literal(x) => Some(Moved::Const(x)),
        Operand::Const(c) => inline(c).map(Moved::Const),
        _ => None,
    }
    .map(Some)
    .ok_or(())
}
}
