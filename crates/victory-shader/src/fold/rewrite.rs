use super::*;

/// SCC liveness after each instruction of `list` (in offset order).
pub(crate) fn scc_live(list: &[Instruction], succs: &[Vec<usize>], vgprs: u16) -> (Vec<bool>, Vec<bool>) {
    let n = list.len();
    let (mut reads, mut writes) = (vec![false; n], vec![false; n]);
    for (i, inst) in list.iter().enumerate() {
        if let Some((r, w)) = crate::ir::machine_effects(inst, true, vgprs) {
            reads[i] = r.contains(&Reg::Scc);
            writes[i] = w.contains(&Reg::Scc);
        }
        // (SCC as a VALU operand is not an IR read of it in every form)
        if let Fields::Valu(v) = inst.fields(true)
            && v.src.contains(&Operand::Const(253))
        {
            reads[i] = true;
        }
    }
    let mut live_in = vec![false; n];
    let mut live_out = vec![false; n];
    let mut changed = true;
    while changed {
        changed = false;
        for i in (0..n).rev() {
            let out = succs[i].iter().any(|&s| live_in[s]);
            let inn = reads[i] || out && !writes[i];
            if out != live_out[i] || inn != live_in[i] {
                live_out[i] = out;
                live_in[i] = inn;
                changed = true;
            }
        }
    }
    (live_in, live_out)
}

/// The rewrite's state: the code so far and the run of vector instructions not
/// yet written.
pub(crate) struct Fold<'a> {
    pub(crate) x: Spare,
    pub(crate) out: Asm,
    pub(crate) run: Vec<Twin>,
    pub(crate) list: &'a [Instruction],
    /// Words of `s_getpc_b64` fix-ups: (literal word, console offset, word of the getpc).
    pub(crate) getpc: Vec<(usize, usize, usize)>,
    /// EXEC may not be E.lo | E.hi (see [`Fold::settle`]).
    pub(crate) dirty: bool,
    /// Scalar code wrote E since EXEC was last E.lo | E.hi.
    pub(crate) e_written: bool,
    /// Console instructions whose branches are far jumps.
    pub(crate) far: &'a HashSet<usize>,
}

impl Fold<'_> {
    /// EXEC back to E.lo | E.hi, the lanes of either half, where SCC is free.
    /// (Not for the program's sake: scalar code never reads EXEC. For
    /// structurisation's: a mask written while EXEC holds every lane that has it
    /// is one a ballot where it is written gives in full.)
    /// Where scalar code wrote E since, E's dwords are then ANDed with EXEC: the
    /// same values, now written where EXEC holds all their lanes.
    pub(crate) fn settle(&mut self, scc_live: bool) {
        if self.dirty && !scc_live {
            let e = self.x.e;
            self.out.sop2("s_or_b32", EXEC_LO, sgpr(e), sgpr(e + 1));
            if self.e_written {
                self.out.sop2("s_and_b32", e, sgpr(e), sgpr(EXEC_LO));
                self.out.sop2("s_and_b32", e + 1, sgpr(e + 1), sgpr(EXEC_LO));
                self.e_written = false;
            }
            self.dirty = false;
        }
    }

    /// A branch of console instruction `origin` to `t`; a far jump where `origin`
    /// is in `far` (SCC must then be free after it).
    pub(crate) fn jump(&mut self, name: &str, t: Target, origin: usize, scc_live: bool) -> Result<(), Why> {
        if !self.far.contains(&origin) {
            self.out.branch(name, t, origin);
            return Ok(());
        }
        if scc_live {
            return Err("a far branch where SCC is live");
        }
        if name != "s_branch" {
            let not = match name {
                "s_cbranch_scc0" => "s_cbranch_scc1",
                "s_cbranch_scc1" => "s_cbranch_scc0",
                "s_cbranch_execz" => "s_cbranch_execnz",
                "s_cbranch_execnz" => "s_cbranch_execz",
                "s_cbranch_vccz" => "s_cbranch_vccnz",
                "s_cbranch_vccnz" => "s_cbranch_vccz",
                _ => return Err("a far branch of another kind"),
            };
            self.out.sopp(not, 5);
        }
        self.out.far_jump(self.x.jp, t);
        Ok(())
    }

    pub(crate) fn save(&mut self, live: bool) {
        if live {
            self.out.sop2("s_cselect_b32", self.x.save, int(1), int(0));
        }
    }

    pub(crate) fn restore(&mut self, live: bool) {
        if live {
            self.out.sopc("s_cmp_lg_u32", sgpr(self.x.save), int(0));
        }
    }

    pub(crate) fn swap_vcc(&mut self) {
        let s = self.x.swap;
        self.out.sop1("s_mov_b32", s, sgpr(VCC_LO));
        self.out.sop1("s_mov_b32", VCC_LO, sgpr(VCC_HI));
        self.out.sop1("s_mov_b32", VCC_HI, sgpr(s));
    }

    /// Whether scalar instruction `inst` can go ahead of the run not yet written: it
    /// is plain scalar arithmetic or a scalar load that neither reads what the
    /// run writes nor writes what it reads or writes (EXEC, which every vector
    /// instruction reads, included).
    pub(crate) fn independent(&self, inst: &Instruction, name: &str) -> bool {
        if self.run.is_empty() {
            return true;
        }
        let plain = match inst.encoding {
            Encoding::Sop1 | Encoding::Sop2 | Encoding::Sopc | Encoding::Sopk => {
                !(name.contains("exec")
                    || matches!(name, "s_getpc_b64" | "s_setpc_b64" | "s_call_b64" | "s_swappc_b64" | "s_rfe_b64")
                    || name.starts_with("s_setreg")
                    || name.starts_with("s_getreg")
                    || name.starts_with("s_movrel"))
            }
            Encoding::Smem => name.starts_with("s_load") || name.starts_with("s_buffer_load"),
            _ => false,
        };
        let Some((r, w)) = plain.then(|| crate::ir::machine_effects(inst, true, 0)).flatten() else {
            return false;
        };
        let code = |r: &Reg| match *r {
            Reg::S(c) => Some(c),
            Reg::Scc => Some(SCC),
            Reg::V(_) => None,
        };
        let (r, w): (Vec<u8>, Vec<u8>) = (r.iter().filter_map(code).collect(), w.iter().filter_map(code).collect());
        // (nor SCC, which the rewrite of a scalar instruction may change and restore only
        // where the console reads it after that instruction)
        if r.iter().chain(&w).any(|&c| matches!(c, EXEC_LO | EXEC_HI))
            || self.run.iter().any(|t| t.a.reads.contains(&SCC) || t.b.reads.contains(&SCC))
        {
            return false;
        }
        self.run.iter().all(|t| {
            [&t.a, &t.b].iter().all(|s| {
                !s.writes.iter().any(|c| r.contains(c) || w.contains(c)) && !s.reads.iter().any(|c| w.contains(c))
            })
        })
    }

    /// Whether `t` can join the run without reordering what the console orders.
    pub(crate) fn joins(&self, t: &Twin) -> bool {
        if self.run.is_empty() {
            return true;
        }
        if t.store || t.upper_first || self.run.iter().any(|j| j.store || j.exec || j.upper_first) {
            return false;
        }
        let meets = |a: &[u8], b: &[u8]| a.iter().any(|r| b.contains(r));
        self.run.iter().all(|j| {
            !meets(&t.a.writes, &j.b.reads)
                && !meets(&t.a.writes, &j.b.writes)
                && !meets(&j.b.writes, &t.a.reads)
        })
    }

    pub(crate) fn push(&mut self, t: Twin) {
        if !self.joins(&t) {
            self.flush();
        }
        let last = t.exec || t.store || t.upper_first;
        self.run.push(t);
        if last {
            self.flush();
        }
    }

    /// Writes the run: lanes 0..31, then 32..63.
    pub(crate) fn flush(&mut self) {
        if self.run.is_empty() {
            return;
        }
        let run = std::mem::take(&mut self.run);
        let exec = run.iter().any(|t| t.exec);
        let vcc = run.iter().any(|t| t.vcc);
        // (a twin whose upper copy goes first is a run of its own)
        if run.iter().any(|t| t.upper_first) {
            self.upper_copies(&run, exec, vcc);
            self.lower_copies(&run, exec);
        } else {
            self.lower_copies(&run, exec);
            self.upper_copies(&run, exec, vcc);
        }
        self.dirty = true;
    }

    /// A run's copies for lanes 0..31.
    pub(crate) fn lower_copies(&mut self, run: &[Twin], exec: bool) {
        let e = self.x.e;
        self.out.sop1("s_mov_b32", EXEC_LO, sgpr(e));
        for t in run {
            self.out.raw(&t.a.words);
        }
        if exec {
            self.out.sop1("s_mov_b32", e, sgpr(EXEC_LO));
        }
    }

    /// A run's copies for lanes 32..63 (with VCC's dwords swapped around them for a
    /// [`Half::BSwap`] copy).
    pub(crate) fn upper_copies(&mut self, run: &[Twin], exec: bool, vcc: bool) {
        let e = self.x.e;
        if vcc {
            self.swap_vcc();
        }
        self.out.sop1("s_mov_b32", EXEC_LO, sgpr(e + 1));
        let n = u16::from(self.x.n);
        for t in run {
            self.out.based(n, n);
            self.out.raw(&t.b.words);
        }
        if exec {
            self.out.sop1("s_mov_b32", e + 1, sgpr(EXEC_LO));
        }
        if vcc {
            self.swap_vcc();
        }
    }

    /// Lane reads and writes: each half's lane is in its own twin.
    pub(crate) fn lanes(&mut self, inst: &Instruction, name: &str, live: bool) -> Result<(), Why> {
        let Fields::Valu(v) = inst.fields(true) else {
            unreachable!()
        };
        let x = self.x;
        let (n, e) = (x.n, x.e);
        let nb = u16::from(n);
        let [t0, t1, t2] = x.t;
        let lit = match inst.encoding {
            Encoding::Vop1 => inst.words.get(1).copied(),
            _ => inst.words.get(2).copied(),
        };
        let src = |op: &Operand| -> Result<Src, Why> {
            match *op {
                Operand::Literal(_) => Ok(Src::Lit(lit.unwrap_or(0))),
                ref o => source1(o, &x),
            }
        };
        match name {
            "v_readfirstlane_b32" => {
                let d = scalar(dst_code(&v.dst)?, &x);
                let Some(&Operand::Vector { reg, .. }) = v.src.first() else {
                    let s = src(v.src.first().ok_or("an operand")?)?;
                    self.out.sop1("s_mov_b32", d, s);
                    return Ok(());
                };
                let reg = twin(u32::from(reg), Half::B, &x)? as u8;
                self.out.sop1("s_mov_b32", EXEC_LO, sgpr(e));
                self.out.vop1("v_readfirstlane_b32", t0, vgpr(reg));
                self.out.sop1("s_mov_b32", EXEC_LO, sgpr(e + 1));
                self.out.based(0, nb);
                self.out.vop1("v_readfirstlane_b32", t1, vgpr(reg));
                self.save(live);
                self.out.sopc("s_cmp_lg_u32", sgpr(e), int(0));
                self.out.sop2("s_cselect_b32", d, sgpr(t0), sgpr(t1));
                self.restore(live);
                self.dirty = true;
            }
            "v_readlane_b32" => {
                let d = scalar(dst_code(&v.dst)?, &x);
                let Some(&Operand::Vector { reg, .. }) = v.src.first() else {
                    let s = src(v.src.first().ok_or("an operand")?)?;
                    self.out.sop1("s_mov_b32", d, s);
                    return Ok(());
                };
                let reg = twin(u32::from(reg), Half::B, &x)? as u8;
                match v.src.get(1) {
                    Some(&Operand::Const(c @ 128..=192)) => {
                        let k = i32::from(c - 128) & 63;
                        let k = if k < 32 { k } else {
                            self.out.based(0, nb);
                            k - 32
                        };
                        self.out.vop3("v_readlane_b32", d, 0, &[vgpr(reg), int(k)]);
                    }
                    Some(&Operand::Scalar { code, .. }) => {
                        let l = scalar(code, &x);
                        self.save(live);
                        self.out.sop2("s_and_b32", t2, sgpr(l), int(31));
                        self.out.vop3("v_readlane_b32", t0, 0, &[vgpr(reg), sgpr(t2)]);
                        self.out.based(0, nb);
                        self.out.vop3("v_readlane_b32", t1, 0, &[vgpr(reg), sgpr(t2)]);
                        self.out.sopc("s_bitcmp1_b32", sgpr(l), int(5));
                        self.out.sop2("s_cselect_b32", d, sgpr(t1), sgpr(t0));
                        self.restore(live);
                    }
                    _ => return Err("a lane read of a lane given otherwise"),
                }
            }
            "v_writelane_b32" => {
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a lane write outside a VGPR");
                };
                let reg = twin(u32::from(reg), Half::B, &x)? as u8;
                let s = src(v.src.first().ok_or("an operand")?)?;
                match v.src.get(1) {
                    Some(&Operand::Const(c @ 128..=192)) => {
                        let k = i32::from(c - 128) & 63;
                        let k = if k < 32 { k } else {
                            self.out.based(nb, 0);
                            k - 32
                        };
                        self.out.vop3("v_writelane_b32", reg, 0, &[s, int(k)]);
                    }
                    Some(&Operand::Scalar { code, .. }) => {
                        let l = scalar(code, &x);
                        self.save(live);
                        self.out.sop2("s_and_b32", t2, sgpr(l), int(31));
                        self.out.vop3("v_readlane_b32", t0, 0, &[vgpr(reg), sgpr(t2)]);
                        self.out.based(0, nb);
                        self.out.vop3("v_readlane_b32", t1, 0, &[vgpr(reg), sgpr(t2)]);
                        self.out.sopc("s_bitcmp1_b32", sgpr(l), int(5));
                        self.out.sop2("s_cselect_b32", t0, sgpr(t0), s);
                        self.out.sop2("s_cselect_b32", t1, s, sgpr(t1));
                        self.out.vop3("v_writelane_b32", reg, 0, &[sgpr(t0), sgpr(t2)]);
                        self.out.based(nb, 0);
                        self.out.vop3("v_writelane_b32", reg, 0, &[sgpr(t1), sgpr(t2)]);
                        self.restore(live);
                    }
                    _ => return Err("a lane write to a lane given otherwise"),
                }
            }
            _ => unreachable!(),
        }
        let _ = n;
        Ok(())
    }

    /// A scalar instruction (the console's EXEC renamed to E).
    pub(crate) fn scalar_inst(&mut self, i: usize, name: &str, live: bool, flow: gfx10::Flow) -> Result<(), Why> {
        let list = self.list;
        let inst = &list[i];
        let x = self.x;
        let e = x.e;
        let [t0, t1, t2] = x.t;
        let next = inst.offset + 4 * inst.words.len();
        let target = |inst: &Instruction| {
            let delta = 4 * i64::from(inst.words[0] as u16 as i16);
            Target::Orig((next as i64 + delta) as usize)
        };
        if inst.encoding == Encoding::Sopp {
            match name {
                "s_branch" | "s_cbranch_scc0" | "s_cbranch_scc1" => {
                    let t = target(inst);
                    self.jump(name, t, inst.offset, live)?;
                }
                "s_cbranch_execz" | "s_cbranch_execnz" | "s_cbranch_vccz" | "s_cbranch_vccnz" => {
                    let t = target(inst);
                    let (lo, hi) = if name.contains("exec") { (e, e + 1) } else { (VCC_LO, VCC_HI) };
                    let zero = name.ends_with('z') && !name.ends_with("nz");
                    let (zb, nzb) = ("s_cbranch_execz", "s_cbranch_execnz");
                    if !live {
                        // (EXEC already is E.lo | E.hi after a settle)
                        if lo != e || self.dirty {
                            self.out.sop2("s_or_b32", EXEC_LO, sgpr(lo), sgpr(hi));
                        }
                        self.jump(if zero { zb } else { nzb }, t, inst.offset, live)?;
                        self.dirty = lo != e;
                    } else {
                        // (SCC stays the console's: one dword at a time)
                        self.out.sop1("s_mov_b32", EXEC_LO, sgpr(lo));
                        if zero {
                            self.out.branch(nzb, Target::Orig(next), inst.offset);
                        } else {
                            self.jump(nzb, t, inst.offset, live)?;
                        }
                        self.out.sop1("s_mov_b32", EXEC_LO, sgpr(hi));
                        self.jump(if zero { zb } else { nzb }, t, inst.offset, live)?;
                        self.dirty = true;
                    }
                }
                n if n.starts_with("s_cbranch") => return Err("a debug branch"),
                "s_endpgm" | "s_endpgm_saved" | "s_code_end" | "s_barrier" | "s_icache_inv" | "s_sendmsg"
                | "s_sendmsghalt" | "s_wakeup" | "s_round_mode" | "s_denorm_mode" | "s_ttracedata" => {
                    let w = inst.words.clone();
                    self.out.raw(&w);
                }
                _ => return Err("a program-control instruction"),
            }
            return Ok(());
        }
        if inst.encoding == Encoding::Smem {
            let f = inst.fields(true);
            let bad = |op: &Option<Operand>| {
                matches!(op, Some(Operand::Scalar { code, .. }) if matches!(*code, EXEC_LO | EXEC_HI))
            };
            if let Fields::Smem { data, base, soffset, .. } = &f
                && (bad(data) || bad(&Some(*base)) || bad(&Some(*soffset)))
            {
                return Err("EXEC as a scalar memory operand");
            }
            let w = inst.words.clone();
            self.out.raw(&w);
            return Ok(());
        }
        let Fields::Sop { dst, src, .. } = inst.fields(true) else {
            return Err("an unexpected scalar encoding");
        };
        if name == "s_getpc_b64" {
            let d = dst_code(&dst)?;
            let at = self.out.words.len();
            self.out.sop1("s_getpc_b64", d, int(0));
            self.save(live);
            let lit = self.out.words.len() + 1;
            self.out.sop2("s_add_u32", d, sgpr(d), Src::Lit(0));
            self.out.sop2("s_addc_u32", d + 1, sgpr(d + 1), int(0));
            self.restore(live);
            self.getpc.push((lit, inst.offset, at));
            return Ok(());
        }
        if name == "s_setpc_b64" {
            return match flow {
                gfx10::Flow::Jump(t) => self.jump("s_branch", Target::Orig(t), inst.offset, live),
                _ => Err("an indirect jump"),
            };
        }
        if matches!(name, "s_call_b64" | "s_swappc_b64" | "s_rfe_b64") || name.starts_with("s_movrel") {
            return Err("a call or a relative register move");
        }
        let op0 = src.first();
        if let Some(stem) = name.strip_suffix("_saveexec_b64").or_else(|| name.strip_suffix("_wrexec_b64")) {
            let save_old = name.contains("saveexec");
            let s = halves(op0.ok_or("an operand")?, &x)?;
            let d = dst_code(&dst)?;
            // (operation, whether EXEC is its first operand)
            let (op, exec_first) = match stem {
                "s_and" => ("s_and_b32", false),
                "s_or" => ("s_or_b32", false),
                "s_xor" => ("s_xor_b32", false),
                "s_andn2" => ("s_andn2_b32", false),
                "s_orn2" => ("s_orn2_b32", false),
                "s_nand" => ("s_nand_b32", false),
                "s_nor" => ("s_nor_b32", false),
                "s_xnor" => ("s_xnor_b32", false),
                "s_andn1" => ("s_andn2_b32", true),
                "s_orn1" => ("s_orn2_b32", true),
                _ => return Err("an EXEC operation the rewrite does not know"),
            };
            for (k, (t, sk)) in [(t0, s.0), (t1, s.1)].into_iter().enumerate() {
                let ek = sgpr(e + k as u8);
                if exec_first {
                    self.out.sop2(op, t, ek, sk);
                } else {
                    self.out.sop2(op, t, sk, ek);
                }
            }
            let d = if d == NULL { None } else { Some(scalar(d, &x)) };
            if save_old && let Some(d) = d {
                self.out.sop1("s_mov_b32", d, sgpr(e));
                self.out.sop1("s_mov_b32", d + 1, sgpr(e + 1));
            }
            self.out.sop1("s_mov_b32", e, sgpr(t0));
            self.out.sop1("s_mov_b32", e + 1, sgpr(t1));
            if !save_old && let Some(d) = d {
                self.out.sop1("s_mov_b32", d, sgpr(t0));
                self.out.sop1("s_mov_b32", d + 1, sgpr(t1));
            }
            if live {
                self.out.sop2("s_or_b32", t2, sgpr(t0), sgpr(t1));
            }
            return Ok(());
        }
        if name.ends_with("exec_b32") {
            return Err("a wave32 EXEC operation in a wave64 program");
        }
        if SPLIT.contains(&name) {
            let op = name.replace("_b64", "_b32");
            let d = dst_code(&dst)?;
            let scc = crate::ir::machine_effects(inst, true, 0).is_some_and(|(_, w)| w.contains(&Reg::Scc));
            let (dl, dh) = if d == NULL {
                (t0, t1)
            } else {
                let d = scalar(d, &x);
                (d, d + 1)
            };
            let srcs: Vec<(Src, Src)> = src.iter().map(|s| halves(s, &x)).collect::<Result<_, _>>()?;
            for (k, dk) in [dl, dh].into_iter().enumerate() {
                let pick = |p: &(Src, Src)| if k == 0 { p.0 } else { p.1 };
                match (inst.encoding, srcs.as_slice()) {
                    (Encoding::Sop1, [a]) => self.out.sop1(&op, dk, pick(a)),
                    (Encoding::Sop2, [a, b]) => self.out.sop2(&op, dk, pick(a), pick(b)),
                    _ => return Err("a 64-bit operation of unexpected operands"),
                }
            }
            if scc && live {
                self.out.sop2("s_or_b32", t2, sgpr(dl), sgpr(dh));
            }
            return Ok(());
        }
        if matches!(name, "s_bcnt1_i32_b64" | "s_bcnt0_i32_b64") {
            let (lo, hi) = halves(op0.ok_or("an operand")?, &x)?;
            let d = dst_code(&dst)?;
            if d == NULL {
                return Err("a count into null");
            }
            let d = scalar(d, &x);
            let op = name.replace("_b64", "_b32");
            self.out.sop1(&op, t0, lo);
            self.out.sop1(&op, t1, hi);
            self.out.sop2("s_add_u32", d, sgpr(t0), sgpr(t1));
            if live {
                self.out.sopc("s_cmp_lg_u32", sgpr(d), int(0));
            }
            return Ok(());
        }
        if name == "s_ff1_i32_b64" {
            let (lo, hi) = halves(op0.ok_or("an operand")?, &x)?;
            let d = dst_code(&dst)?;
            if d == NULL {
                return Err("a first bit into null");
            }
            let d = scalar(d, &x);
            self.save(live);
            self.out.sop1("s_ff1_i32_b32", t0, lo);
            self.out.sop1("s_ff1_i32_b32", t1, hi);
            // (-1 stays -1: no bit in either dword)
            self.out.sop2("s_or_b32", t1, sgpr(t1), int(32));
            self.out.sopc("s_cmp_lg_u32", lo, int(0));
            self.out.sop2("s_cselect_b32", d, sgpr(t0), sgpr(t1));
            self.restore(live);
            return Ok(());
        }
        // Anything else: the console's operation, EXEC renamed.
        let mut w = inst.words.clone();
        let rename = |w: u32, shift: u32, bits: u32| -> Result<u32, Why> {
            let mask = (1 << bits) - 1;
            let c = w >> shift & mask;
            let c2 = match c {
                251 | 252 | 254 if bits == 8 => return Err("vccz, execz or lds_direct as an operand"),
                0..=127 => u32::from(scalar(c as u8, &x)),
                _ => c,
            };
            Ok(w & !(mask << shift) | c2 << shift)
        };
        match inst.encoding {
            Encoding::Sop1 => {
                w[0] = rename(w[0], 16, 7)?;
                w[0] = rename(w[0], 0, 8)?;
            }
            Encoding::Sop2 => {
                w[0] = rename(w[0], 16, 7)?;
                w[0] = rename(w[0], 8, 8)?;
                w[0] = rename(w[0], 0, 8)?;
            }
            Encoding::Sopc => {
                w[0] = rename(w[0], 8, 8)?;
                w[0] = rename(w[0], 0, 8)?;
            }
            Encoding::Sopk => {
                w[0] = rename(w[0], 16, 7)?;
            }
            _ => return Err("an unexpected scalar encoding"),
        }
        // A 64-bit operation left whole on a mask reads it as a number: the
        // IR of a wave32 program reads each dword as a mask of its own, which
        // E's two dwords are.
        self.out.raw(&w);
        Ok(())
    }
}
