use super::*;

/// VGPR values that are the same in every lane holding them (`all` is [`all_lane_blocks`]):
/// written by an instruction every arriving lane runs (no guard), lane by lane, from scalars,
/// constants and such values; or loaded from an address made of them. The compiler keeps
/// wave-uniform data in VGPRs and fetches it with `v_readfirstlane`.
/// shortcut: a value joined by a phi counts only where every predecessor is a block all lanes
/// run (no lane branch can have split the arriving lanes); loop-carried values never do.
/// With [`uniform_loads_on`] a buffer load's result counts too.
pub(crate) fn lane_uniform(
    p: &Program,
    st: &Structured,
    all: &[bool],
    ordered_lds: bool,
    unstable: &HashSet<(usize, usize)>,
) -> HashSet<Value> {
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let mut same: HashSet<Value> = HashSet::new();
    let loads = uniform_loads_on();
    let writes = |inst: &Inst| {
        matches!(inst.fields, Fields::Buffer { .. } | Fields::Image { .. } | Fields::Flat { .. })
            && (inst.name().contains("store") || inst.name().contains("atomic"))
    };
    // other waves of the dispatch write too, between the two halves' loads: a load counts only
    // from a table slot no write of the program takes its descriptor from
    let mut defs: HashMap<Value, (&Inst, i32)> = HashMap::new();
    for block in &p.blocks {
        for inst in &block.insts {
            for (k, w) in inst.writes.iter().enumerate() {
                defs.insert(w.1, (inst, 4 * k as i32));
            }
        }
    }
    let slot = |inst: &Inst, rsrc: &Operand| {
        let Operand::Scalar { code, .. } = *rsrc else { return None };
        let &(def, at) = defs.get(&inst.read(Reg::S(code))?)?;
        let Fields::Smem { base: Operand::Scalar { code: base, .. }, offset, soffset, .. } = def.fields else {
            return None;
        };
        if !def.name().starts_with("s_load") && !def.name().starts_with("s_buffer_load") {
            return None;
        }
        let soffset = match soffset {
            Operand::Scalar { code, .. } if code != NULL => def.read(Reg::S(code)),
            _ => None,
        };
        Some((def.read(Reg::S(base)), def.read(Reg::S(base + 1)), offset + at, soffset))
    };
    let mut slots = Vec::new();
    let mut blind = false;
    for inst in p.blocks.iter().flat_map(|b| &b.insts).filter(|inst| loads && writes(inst)) {
        match &inst.fields {
            Fields::Buffer { rsrc, .. } | Fields::Image { rsrc, .. } => match slot(inst, rsrc) {
                Some(s) => slots.push(s),
                None => blind = true,
            },
            _ => blind = true,
        }
    }
    // per block: a memory write of the program may have run by its end (loops come round)
    let mut wrote = vec![false; p.blocks.len()];
    let order = crate::ir::reverse_postorder(&p.blocks);
    if loads {
        loop {
            let mut more = false;
            for &b in &order {
                let w = p.blocks[b].preds.iter().any(|&q| wrote[q]) || p.blocks[b].insts.iter().any(writes);
                if w && !wrote[b] {
                    wrote[b] = true;
                    more = true;
                }
            }
            if !more {
                break;
            }
        }
    }
    for b in order {
        let block = &p.blocks[b];
        let whole = block.preds.iter().all(|&q| all.get(q).copied().unwrap_or(false));
        let mut dirty = block.preds.iter().any(|&q| wrote[q]);
        for phi in &block.phis {
            if matches!(phi.reg, Reg::V(_)) && whole && phi.args.iter().all(|a| same.contains(a)) {
                same.insert(phi.value);
            }
        }
        for (i, inst) in block.insts.iter().enumerate() {
            let name = inst.name();
            let wrote_before = dirty;
            dirty |= writes(inst);
            if st.guards[b][i].is_some() {
                continue; // lanes outside EXEC keep another value
            }
            let alike = match &inst.fields {
                Fields::Valu(v)
                    if v.dpp.is_none()
                        && v.sdwa.is_none()
                        && !name.starts_with("v_mbcnt")
                        && !name.starts_with("v_cmpx")
                        && !name.starts_with("v_div_fmas")
                        && !name.contains("lane") =>
                {
                    v.src.iter().all(|op| match *op {
                        Operand::Vector { reg, dwords } => {
                            // every dword of the operand the instruction reads (not the old value
                            // of a higher-numbered destination register that IR keeps for guards).
                            // A relative move reads the register `M0` past this one, and a
                            // swap or a relative store keeps or moves old values: for those
                            // every register read from this one on counts, as before.
                            let whole = name.starts_with("v_movrel") || name.starts_with("v_swap");
                            let end = reg.saturating_add(u16::from(dwords));
                            let read: Vec<Value> = inst
                                .reads
                                .iter()
                                .filter(|r| matches!(r.0, Reg::V(x) if x >= reg && (whole || x < end)))
                                .map(|r| r.1)
                                .collect();
                            !read.is_empty() && read.iter().all(|x| same.contains(x))
                        }
                        // a scalar is one value; a lane mask is not, unless a compare of such values made it
                        Operand::Scalar { code, dwords } if code != NULL => {
                            (code..code.saturating_add(dwords)).all(|c| {
                                inst.read(Reg::S(c)).is_none_or(|x| !is_mask(x) || same.contains(&x))
                            })
                        }
                        // these depend on execution (EXECZ, VCCZ, SCC, the LDS
                        // direct) or an attribute: not one value per wave
                        Operand::Const(251..=254) | Operand::Attr { .. } => false,
                        _ => true,
                    })
                }
                Fields::Ds {
                    addr: Some(Operand::Vector { reg, .. }),
                    gds: false,
                    ..
                } if ordered_lds
                    && name.starts_with("ds_read")
                    && !name.contains("_d16")
                    && !name.contains("addtid")
                    && !unstable.contains(&(b, i)) =>
                {
                    // An unguarded ordered LDS read from a wave-uniform address gives the same
                    // value in every arriving lane. `_d16` forms preserve the other half of the
                    // destination register and `addtid` adds the lane index, so both are left out.
                    inst.read(Reg::V(*reg)).is_some_and(|x| same.contains(&x))
                }
                // the two host waves of a console wave load at different times: the same bytes
                // only from a slot nothing here writes, before this wave's own writes, not glc
                Fields::Buffer { addr, rsrc, soffset, offen, idxen, lds: false, tfe: false, cache, .. }
                    if loads
                        && !wrote_before
                        && !cache.glc
                        && !blind
                        && name.starts_with("buffer_load")
                        && slot(inst, rsrc).is_some_and(|s| !slots.contains(&s)) =>
                {
                    let mut ops = vec![*rsrc, *soffset];
                    if *offen || *idxen {
                        ops.push(*addr);
                    }
                    ops.iter().all(|op| match *op {
                        Operand::Vector { reg, dwords } => {
                            let end = reg.saturating_add(dwords.into());
                            let read: Vec<Value> = inst
                                .reads
                                .iter()
                                .filter(|r| matches!(r.0, Reg::V(x) if x >= reg && x < end))
                                .map(|r| r.1)
                                .collect();
                            !read.is_empty() && read.iter().all(|x| same.contains(x))
                        }
                        Operand::Scalar { code, dwords } if code != NULL => {
                            (code..code.saturating_add(dwords)).all(|c| {
                                inst.read(Reg::S(c)).is_none_or(|x| !is_mask(x) || same.contains(&x))
                            })
                        }
                        _ => true,
                    })
                }
                _ => false,
            };
            // Implicit vector reads: a MAC's accumulator, a swap's other
            // side (`v_div_fmas`'s VCC is left out above). After coasting
            // (GPL-3.0).
            let implicit = !(name == "v_swap_b32" || name.contains("mac_"))
                || inst.reads.iter().all(|(r, x)| !matches!(r, Reg::V(_)) || same.contains(x));
            if alike && implicit {
                same.extend(inst.writes.iter().filter(|w| w.0 != Reg::Scc).map(|w| w.1));
            }
        }
    }
    same
}

/// The mode of a group barrier the translation adds (host waves meeting):
/// a wait for the group with a shared-memory fence; the fence alone with
/// `VICTORY_GROUP_SYNC=0` ([`crate::emit::group_sync`]).
pub(crate) fn meeting_mode() -> u32 {
    if crate::emit::group_sync() == 0 { 8 } else { 1 | 8 }
}
