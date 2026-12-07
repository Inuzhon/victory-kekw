use super::*;

/// Picks `count` scalar registers no instruction of the program names, an
/// even-aligned pair first.
pub(crate) fn spare_sgprs(list: &[Instruction]) -> Result<([u8; 2], [u8; 5]), Why> {
    let mut used = [false; 128];
    let mut mark = |op: &Operand| {
        if let Operand::Scalar { code, dwords } = *op
            && code < 128
        {
            for c in code..(code + dwords).min(128) {
                used[usize::from(c)] = true;
            }
        }
    };
    for inst in list {
        match inst.fields(true) {
            Fields::Sop { dst, src, .. } => {
                dst.iter().chain(src.iter()).for_each(&mut mark);
            }
            Fields::Smem { data, base, soffset, .. } => {
                data.iter().chain([&base, &soffset]).for_each(&mut mark);
            }
            Fields::Valu(v) => {
                v.dst.iter().chain(v.carry.iter()).chain(v.src.iter()).for_each(&mut mark);
            }
            Fields::Buffer { rsrc, soffset, .. } => [rsrc, soffset].iter().for_each(&mut mark),
            Fields::Image { rsrc, sampler, .. } => {
                std::iter::once(&rsrc).chain(sampler.iter()).for_each(&mut mark);
            }
            Fields::Flat { saddr, .. } => saddr.iter().for_each(&mut mark),
            _ => {}
        }
    }
    // the trap temporaries first, then the SGPRs from the top
    let order: Vec<u8> = (108..=123).chain((0..=105).rev()).collect();
    let mut pairs = [0u8; 2];
    for p in &mut pairs {
        let pair = order
            .iter()
            .copied()
            .find(|&c| c % 2 == 0 && c < 124 && !used[usize::from(c)] && !used[usize::from(c + 1)])
            .ok_or("no spare scalar pair")?;
        used[usize::from(pair)] = true;
        used[usize::from(pair + 1)] = true;
        *p = pair;
    }
    let mut rest = [0u8; 5];
    let mut k = 0;
    for &c in &order {
        if k == rest.len() {
            break;
        }
        if !used[usize::from(c)] {
            rest[k] = c;
            used[usize::from(c)] = true;
            k += 1;
        }
    }
    if k < rest.len() {
        return Err("no spare scalars");
    }
    Ok((pairs, rest))
}

/// What [`fold`] made of a program, for reports.
#[derive(Debug, Clone, Copy, Default)]
pub struct Folded {
    pub console_vgprs: u16,
    pub host_threads: u32,
}

/// `native` (a console wave64 compute program) as a wave32 program of the same
/// effects for a host of 32-lane waves (see the module). Fails, with the
/// console offset, on what the rewrite does not cover.
pub fn fold(native: &NativeProgram) -> Result<(NativeProgram, Folded), (usize, Why)> {
    let StageIo::Cs(cs) = &native.io else {
        return Err((0, "not a compute program"));
    };
    if native.stage != HwStage::Cs || !native.wave64 {
        return Err((0, "not a wave64 compute program"));
    }
    if crate::spill::is_spilled(native) {
        return Err((0, "a spilled user-data table"));
    }
    let code = native.patched_code();
    let list = gfx10::decode(&code).map_err(|_| (0, "code that does not decode"))?;
    let n = native.vgprs;
    if n > 255 || 2 * n + TEMP_VGPRS > crate::ir::MAX_VGPRS || n == 0 {
        return Err((0, "too many VGPRs for two lanes per host lane"));
    }
    let [tx, ty, tz] = cs.threads;
    let group = tx * ty * tz;
    if group == 0 {
        return Err((0, "an empty thread group"));
    }
    let ids = cs.thread_id_vgprs();
    // console thread ids from the flat index: x, y by bit fields
    let pow2 = |k: u32| k.is_power_of_two();
    let flat_x = ty * tz == 1;
    if !flat_x && !(pow2(tx) && (pow2(ty) || tz == 1)) {
        return Err((0, "a thread group whose sides are not powers of two"));
    }
    let host = group.div_ceil(64) * 32;

    // control flow: successors per instruction, block leaders
    let index: HashMap<usize, usize> = list.iter().enumerate().map(|(i, x)| (x.offset, i)).collect();
    let mut succs = Vec::with_capacity(list.len());
    let mut flows = Vec::with_capacity(list.len());
    let mut leaders: HashSet<usize> = HashSet::new();
    for inst in &list {
        let flow = gfx10::control(inst, code.len(), |at| list[..list.partition_point(|i| i.offset < at)].last())
            .map_err(|_| (inst.offset, "control flow that does not decode"))?;
        let next = || index.get(&(inst.offset + 4 * inst.words.len())).copied();
        let s: Vec<usize> = match flow {
            gfx10::Flow::Next => next().into_iter().collect(),
            gfx10::Flow::Stop => vec![],
            gfx10::Flow::Jump(t) => index.get(&t).copied().into_iter().collect(),
            gfx10::Flow::Branch(t) => index.get(&t).copied().into_iter().chain(next()).collect(),
        };
        if let gfx10::Flow::Jump(t) | gfx10::Flow::Branch(t) = flow {
            leaders.insert(t);
        }
        if flow != gfx10::Flow::Next {
            leaders.insert(inst.offset + 4 * inst.words.len());
        }
        succs.push(s);
        flows.push(flow);
    }
    let (live_in, live) = scc_live(&list, &succs, n);

    let ([e, jp], rest) = spare_sgprs(&list).map_err(|w| (0, w))?;
    let x = Spare {
        n: n as u8,
        e,
        save: rest[0],
        swap: rest[1],
        t: [rest[2], rest[3], rest[4]],
        jp,
    };
    let emit = |far: &HashSet<usize>| -> Result<(Vec<u32>, Vec<(usize, usize, usize)>, Vec<usize>, Vec<(usize, u16, u16)>), (usize, Why)> {
    let mut f = Fold {
        x,
        out: Asm::default(),
        run: Vec::new(),
        list: &list,
        getpc: Vec::new(),
        dirty: group % 64 != 0,
        e_written: false,
        far,
    };

    // Prologue: the console thread ids of both halves, and EXEC. The two flat ids are
    // VGPRs 2N and 2N + 1 (0 and 1 through a base of 2N).
    {
        let o = &mut f.out;
        let (nb, tb) = (u16::from(x.n), 2 * u16::from(x.n));
        let (va, vb) = (0u8, 1u8);
        o.based(tb, 0);
        o.vop1("v_mov_b32", vb, vgpr(0));
        o.based(tb, tb);
        o.vop3("v_lshrrev_b32", va, 0, &[int(5), vgpr(vb)]);
        o.based(tb, tb);
        o.vop3("v_and_b32", vb, 0, &[int(31), vgpr(vb)]);
        o.based(tb, tb);
        o.vop3("v_lshl_or_b32", va, 0, &[vgpr(va), int(6), vgpr(vb)]);
        o.based(tb, tb);
        o.vop3("v_or_b32", vb, 0, &[int(32), vgpr(va)]);
        for (flat, base) in [(va, 0u16), (vb, nb)] {
            if flat_x {
                o.based(base, tb);
                o.vop1("v_mov_b32", 0, vgpr(flat));
                continue;
            }
            let (lx, ly) = (tx.trailing_zeros() as i32, ty.trailing_zeros() as i32);
            if ids >= 2 {
                o.based(base, tb);
                if tz == 1 {
                    o.vop3("v_lshrrev_b32", 1, 0, &[int(lx), vgpr(flat)]);
                } else {
                    o.vop3("v_bfe_u32", 1, 0, &[vgpr(flat), int(lx), int(ly)]);
                }
            }
            if ids >= 3 {
                o.based(base, tb);
                o.vop3("v_lshrrev_b32", 2, 0, &[int(lx + ly), vgpr(flat)]);
            }
            o.based(base, tb);
            o.vop3("v_bfe_u32", 0, 0, &[vgpr(flat), int(0), int(lx)]);
        }
        if group % 64 == 0 {
            o.sop1("s_mov_b32", e, sgpr(EXEC_LO));
            o.sop1("s_mov_b32", e + 1, sgpr(EXEC_LO));
        } else {
            o.based(0, tb);
            o.vop3("v_cmp_gt_u32", e, 0, &[int(group as i32), vgpr(va)]);
            o.based(0, tb);
            o.vop3("v_cmp_gt_u32", e + 1, 0, &[int(group as i32), vgpr(vb)]);
        }
    }

    let mut at: HashMap<usize, usize> = HashMap::new();
    for (i, inst) in list.iter().enumerate() {
        if leaders.contains(&inst.offset) {
            f.flush();
        }
        at.insert(inst.offset, f.out.words.len());
        let name = inst.name().ok_or((inst.offset, "an unknown opcode"))?;
        let err = |w: Why| (inst.offset, w);
        let dropped = matches!(name, "s_nop" | "s_inst_prefetch" | "s_clause" | "s_setprio" | "s_sleep" | "v_nop")
            || name.starts_with("s_waitcnt");
        if dropped {
            continue;
        }
        match inst.encoding {
            Encoding::Vop1 | Encoding::Vop2 | Encoding::Vopc | Encoding::Vop3 | Encoding::Vop3p => {
                match name {
                    "v_readlane_b32" | "v_writelane_b32" | "v_readfirstlane_b32" => {
                        f.flush();
                        f.lanes(inst, name, live[i]).map_err(err)?;
                    }
                    "v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32" => {
                        let t = mbcnt(inst, name, &x).map_err(err)?;
                        f.push(t);
                    }
                    "v_pipeflush" | "v_clrexcp" => {}
                    _ => {
                        if name.starts_with("v_interp") || name.starts_with("v_movrel") || name == "v_swaprel_b32" {
                            return Err(err("an interpolation or a relative register move"));
                        }
                        let mut t = Twin::default();
                        t.a = valu_copy(inst, name, Half::A, &x, &mut t).map_err(err)?;
                        t.b = match valu_copy(inst, name, Half::B, &x, &mut t) {
                            Err(NEEDS_SWAP) => {
                                // a run of its own, VCC swapped around the upper half
                                t.vcc = true;
                                t.store = true;
                                valu_copy(inst, name, Half::BSwap, &x, &mut t).map_err(err)?
                            }
                            b => b.map_err(err)?,
                        };
                        f.push(t.ordered().map_err(err)?);
                    }
                }
            }
            Encoding::Ds | Encoding::Mubuf | Encoding::Mtbuf | Encoding::Mimg | Encoding::Flat | Encoding::Global
            | Encoding::Scratch => {
                let t = Twin {
                    a: memory_copy(inst, name, Half::A, &x).map_err(err)?,
                    b: memory_copy(inst, name, Half::B, &x).map_err(err)?,
                    store: writes_memory(inst, name),
                    ..Twin::default()
                };
                f.push(t);
            }
            Encoding::Vintrp | Encoding::Exp => return Err(err("an interpolation or export")),
            _ => {
                // A scalar instruction independent of the run not yet written goes ahead
                // of it, which keeps runs long (fewer EXEC switches, less code).
                if !f.independent(inst, name) {
                    f.flush();
                }
                f.settle(live_in[i]);
                f.scalar_inst(i, name, live[i], flows[i]).map_err(err)?;
                let writes_exec = crate::ir::machine_effects(inst, true, n)
                    .is_some_and(|(_, w)| w.contains(&Reg::S(EXEC_LO)) || w.contains(&Reg::S(EXEC_HI)));
                if writes_exec {
                    f.dirty = true;
                    f.e_written = true;
                }
            }
        }
    }
    f.flush();

    // branches; the console instructions whose branches do not reach
    let mut words = f.out.words;
    let mut short = Vec::new();
    for &(w, Target::Orig(t), origin) in &f.out.branches {
        let to = *at.get(&t).ok_or((t, "a branch to code the rewrite did not reach"))?;
        let delta = to as i64 - (w as i64 + 1);
        match i16::try_from(delta) {
            Ok(d) => words[w] = words[w] & 0xFFFF_0000 | u32::from(d as u16),
            Err(_) => short.push(origin),
        }
    }
    for &(w, Target::Orig(t)) in &f.out.far {
        let to = *at.get(&t).ok_or((t, "a branch to code the rewrite did not reach"))?;
        // from the address `s_getpc_b64` gives, the next instruction's
        let delta = 4 * to as i64 - (4 * w as i64 + 4);
        words[w + 2] = delta as u32;
        words[w + 3] = words[w + 3] & !0xFF00 | if delta < 0 { 193 } else { 128 } << 8;
    }
    Ok((words, f.getpc, short, f.out.bases))
    };
    let mut far = HashSet::new();
    let (mut words, getpc, bases) = loop {
        let (words, getpc, short, bases) = emit(&far)?;
        if short.is_empty() {
            break (words, getpc, bases);
        }
        if far.len() > list.len() {
            return Err((0, "branches that do not settle"));
        }
        far.extend(short);
    };
    // the console's code after the program: what `s_getpc_b64` addresses read
    if !getpc.is_empty() {
        while words.len() % 64 != 0 {
            words.push(0xBF9F_0000); // s_code_end
        }
        let base = 4 * words.len();
        for &(lit, offset, at) in &getpc {
            words[lit] = (base + offset).wrapping_sub(4 * at) as u32;
        }
        words.extend(code.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes"))));
    }
    // the VGPR bases of the upper halves' copies, last ([`vgpr_bases`])
    for &(w, d, s) in &bases {
        words.push(4 * w as u32);
        words.push(u32::from(d) | u32::from(s) << 16);
    }
    words.push(bases.len() as u32);
    words.push(BASES_MAGIC);
    let rsrc2 = cs.rsrc2 & !(3 << 11);
    let folded = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 2 * n + TEMP_VGPRS,
        layout: native.layout.clone(),
        used: native.used.clone(),
        io: StageIo::Cs(ComputeIo { rsrc2, threads: [host, 1, 1] }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    Ok((folded, Folded { console_vgprs: n, host_threads: host }))
}
