use super::*;

impl<'a> Lower<'a> {
/// A dword of a lane mask as a number: the ballot of the lanes' bits,
/// taken in the block that writes the mask (see [`MaskData`]).
pub(super) fn mask_dword(&mut self, v: Value) -> Result<V, Why> {
    let (lo, high) = match self.x.st.highs.get(&v) {
        Some(&lo) => (lo, true),
        None => (v, false),
    };
    let &m = self.x.st.masks.get(&lo).ok_or(LANE_MASK)?;
    // A mask that holds lanes outside EXEC where it is written (the complement of one,
    // say) is the ballot of the lanes that are there: all of them, where two exchanging
    // host waves know every lane runs that block.
    let made = self.def_block.get(&lo).copied();
    let whole = self.exchange.is_some() && !self.local && made.is_none_or(|b| self.all_lanes(b))
        || self.every_lane.as_ref().is_some_and(|all| made.is_none_or(|b| all.get(b).copied().unwrap_or(false)));
    if !self.x.st.active.contains(&lo) && !whole {
        if self.exchange.is_some() && !self.local {
            need(made.unwrap_or(0));
        }
        // A mask a scalar operation writes is the number that operation computes, whatever
        // lanes it holds outside EXEC: its operands' numbers, combined as it does.
        if let Some(x) = self.mask_number(v)? {
            return Ok(x);
        }
        return Err(MASK_ELSEWHERE);
    }
    let (x, y) = match self.ballots.get(&lo) {
        Some(&xy) => xy,
        None => {
            let at = match self.def_block.get(&lo) {
                // Program inputs (EXEC on entry).
                None => self.s.entry,
                Some(&b) if b == self.cur_ir => self.cur,
                Some(&b) => self.tail[b].ok_or("a lane mask written after its use")?,
            };
            if !self.balloting.insert(lo) {
                return Err("a lane mask whose lanes depend on its own value");
            }
            let bit = self.boolean(m, at);
            self.balloting.remove(&lo);
            let bit = self.launched_mask(at, bit?, lo);
            let i32t = self.s.t.i32;
            let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
            let r = self
                .s
                .op(at, "waveActiveBallot", Attr::NoUnwind, four, 116, &[bit]);
            self.s.flags |= flags::WAVE_OPS;
            let mut xy = (self.s.m.extract(at, r, 0), self.s.m.extract(at, r, 1));
            if self.exchange.is_some() {
                // a host wave's ballot is its half's 32 bits: the halves exchange them
                let b = self.def_block.get(&lo).copied();
                if self.local {
                    if !self.local_ok && !self.local_any {
                        return Err("a lane mask read as data in a half-wave");
                    }
                } else if !self.exchange.as_ref().is_some_and(|e| e.1) && !b.is_none_or(|b| self.all_lanes(b)) {
                    // (a group of 32 or fewer has no other half to exchange with)
                    need(b.unwrap_or(0));
                    return Err(DIVERGENT_MASK_EXCHANGE);
                }
                xy = self.exchange_halves(at, xy.0)?;
            }
            self.ballots.insert(lo, xy);
            xy
        }
    };
    Ok(if high { y } else { x })
}

/// The number of the mask value `v`, where the ballot at its writing block cannot give it
/// ([`MASK_ELSEWHERE`]): the mask holds lanes outside EXEC there. A scalar operation
/// computes a number whatever lanes its operands stand for, so the instruction writing `v`
/// is lowered as one, in the block that writes it; a join is the join of its arguments'
/// numbers, which `fill_phis` makes once the phi is read (the masks among them by their
/// own ballots). `None` where no such number is to be had, and the refusal stays.
pub(super) fn mask_number(&mut self, v: Value) -> Result<Option<V>, Why> {
    if self.phi_at.contains_key(&v) {
        self.read_phis.insert(v);
        return Ok(match self.vals.get(&v) {
            Some(&Val::I32(x)) => Some(x),
            _ => None,
        });
    }
    let Some(&b) = self.def_block.get(&v) else {
        return Ok(None);
    };
    let Some(inst) = self.x.p.blocks[b]
        .insts
        .iter()
        .find(|i| i.writes.iter().any(|w| w.1 == v))
    else {
        return Ok(None);
    };
    // The operations the structuriser follows as masks, and the move of one. What else
    // writes a mask (a compare, a saveexec, a load) is left to the ballot.
    if !matches!(inst.fields, Fields::Sop { .. })
        || !matches!(
            inst.name(),
            "s_mov_b32"
                | "s_not_b32"
                | "s_and_b32"
                | "s_or_b32"
                | "s_xor_b32"
                | "s_andn2_b32"
                | "s_orn2_b32"
                | "s_nand_b32"
                | "s_nor_b32"
                | "s_xnor_b32"
        )
    {
        return Ok(None);
    }
    if let Some(&Val::I32(x)) = self.vals.get(&v) {
        return Ok(Some(x));
    }
    let at = if b == self.cur_ir {
        self.cur
    } else {
        match self.tail[b] {
            Some(t) => t,
            None => return Ok(None),
        }
    };
    let here = std::mem::replace(&mut self.cur, at);
    self.number_of_mask = true;
    let r = self.sop(inst);
    self.number_of_mask = false;
    self.cur = here;
    // (an operand's own refusal is this value's: `None`)
    Ok(match (r, self.vals.get(&v)) {
        (Ok(()), Some(&Val::I32(x))) => Some(x),
        _ => None,
    })
}

pub(super) fn operand(&mut self, inst: &Inst, op: &Operand) -> Result<V, Why> {
    match *op {
        Operand::Scalar { code: NULL, .. } => Ok(self.s.m.i32(0)),
        Operand::Scalar { code, .. } => {
            let v = inst.read(Reg::S(code)).ok_or("an unread operand")?;
            self.i32_of(v)
        }
        Operand::Vector { reg, .. } => {
            let v = inst.read(Reg::V(reg)).ok_or("an unread operand")?;
            self.i32_of(v)
        }
        // src_scc: SCC as 0 or 1 (VIctory upstream 0b35b7f, as the dot
        // products and packed multiply-adds below).
        Operand::Const(253) => {
            let bit = self.scc_in(inst)?;
            Ok(self.s.m.cast(self.cur, Cast::ZExt, bit, self.s.t.i32))
        }
        // Nothing to wait for (see `ordered_section`).
        Operand::Const(POPS_EXITING) if !self.ordered.is_empty() => Ok(self.s.m.i32(0)),
        Operand::Const(c) => crate::resource::inline(c)
            .map(|x| self.s.m.i32(x))
            .ok_or("a special operand (vccz, execz, lds_direct)"),
        Operand::Literal(x) => Ok(self.s.m.i32(x)),
        Operand::Attr { .. } => Err("an attribute operand"),
    }
}

/// An operand read as f16 data: GFX10 puts an inline f16 constant in
/// the low half of the operand (upstream PR #637, checked there against
/// the instruction encodings; the half-and-half reading taken from PR
/// #458 gave the high half the constant too).
pub(super) fn f16_operand(&mut self, inst: &Inst, op: &Operand) -> Result<V, Why> {
    match *op {
        Operand::Const(c @ 240..=248) => Ok(self.s.m.i32(inline_f16(c))),
        _ => self.operand(inst, op),
    }
}

pub(super) fn as_float(&mut self, x: V) -> V {
    self.s.m.cast(self.cur, Cast::Bitcast, x, self.s.t.f32)
}

pub(super) fn as_int(&mut self, f: V) -> V {
    self.s.m.cast(self.cur, Cast::Bitcast, f, self.s.t.i32)
}

/// The SDWA operand selection of source `k`: a byte or word of the
/// dword, zero- or sign-extended (none: the whole dword).
pub(super) fn sdwa_src(inst: &Inst, k: usize) -> Option<(u8, bool)> {
    let Fields::Valu(v) = &inst.fields else {
        return None;
    };
    let s = v.sdwa?;
    let sel = *s.src_sel.get(k)?;
    let sext = s.sext >> k & 1 != 0;
    (sel < 6).then_some((sel, sext))
}

/// Bits `sel` (0-3 a byte, 4-5 a word) of `x`, extended.
pub(super) fn select_bits(&mut self, x: V, sel: u8, sext: bool) -> V {
    let c = self.cur;
    let (width, at) = if sel < 4 {
        (8, 8 * sel)
    } else {
        (16, 16 * (sel - 4))
    };
    let left = self.s.m.i32(u32::from(32 - width - at));
    let t = self.s.m.bin(c, Bin::Shl, x, left);
    let right = self.s.m.i32(32 - u32::from(width));
    let op = if sext { Bin::AShr } else { Bin::LShr };
    self.s.m.bin(c, op, t, right)
}

/// A float source with its abs/neg modifiers.
pub(super) fn fsrc(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
    let Fields::Valu(v) = &inst.fields else {
        unreachable!()
    };
    let op = *v.src.get(k).ok_or("a missing operand")?;
    let selected = Self::sdwa_src(inst, k);
    let mut f = match op {
        _ if selected.is_some() => {
            let (sel, sext) = selected.expect("checked");
            let x = self.operand(inst, &op)?;
            let x = self.select_bits(x, sel, sext);
            self.as_float(x)
        }
        _ if k == 0 && self.src0.is_some() => {
            let x = self.src0.expect("checked");
            self.as_float(x)
        }
        Operand::Vector { .. } | Operand::Scalar { .. }
            if !matches!(op, Operand::Scalar { code: NULL, .. }) =>
        {
            let r = match op {
                Operand::Vector { reg, .. } => Reg::V(reg),
                Operand::Scalar { code, .. } => Reg::S(code),
                _ => unreachable!(),
            };
            let val = inst.read(r).ok_or("an unread operand")?;
            match self.floats.get(&val) {
                Some(&f) => f,
                None => {
                    let x = self.i32_of(val)?;
                    self.as_float(x)
                }
            }
        }
        _ => {
            let x = self.operand(inst, &op)?;
            self.as_float(x)
        }
    };
    if v.abs >> k & 1 != 0 {
        f = self.unary(6, f);
    }
    if v.neg >> k & 1 != 0 {
        let z = self.s.m.f32(0x8000_0000);
        f = self.s.m.bin(self.cur, Bin::Sub, z, f);
    }
    Ok(f)
}

/// Source `k` as bits, with any SDWA selection and bitwise `abs`/`neg`
/// modifiers (sign-bit moves that preserve denormals and NaN payloads).
pub(super) fn src_bits(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
    let Fields::Valu(v) = &inst.fields else {
        unreachable!()
    };
    let op = *v.src.get(k).ok_or("a missing operand")?;
    let mut x = match self.src0 {
        Some(x) if k == 0 => x,
        _ => {
            let x = self.operand(inst, &op)?;
            match Self::sdwa_src(inst, k) {
                Some((sel, sext)) => self.select_bits(x, sel, sext),
                None => x,
            }
        }
    };
    let c = self.cur;
    if v.abs >> k & 1 != 0 {
        let m = self.s.m.i32(0x7FFF_FFFF);
        x = self.s.m.bin(c, Bin::And, x, m);
    }
    if v.neg >> k & 1 != 0 {
        let m = self.s.m.i32(0x8000_0000);
        x = self.s.m.bin(c, Bin::Xor, x, m);
    }
    Ok(x)
}

pub(super) fn src(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
    let Fields::Valu(v) = &inst.fields else {
        unreachable!()
    };
    if v.abs >> k & 1 != 0 || v.neg >> k & 1 != 0 {
        return Err("integer operand modifiers");
    }
    self.src_bits(inst, k)
}

/// With `VICTORY_NAN_SCRUB=1`, `f` or 0 where it is NaN or an infinity. Used on the
/// colours pixel shaders write and on float image stores: one such value reaching the
/// title's bloom, blur or the upscaler spreads into black patches that stay in its
/// history (black blobs on NVIDIA). Not what the console does, so it is a switch.
pub(super) fn scrub_nan(&mut self, f: V) -> V {
    if !nan_scrub() {
        return f;
    }
    self.scrub_nan_value(f)
}

pub(super) fn scrub_nan_value(&mut self, f: V) -> V {
    // Integer bit test so host drivers (NVIDIA fast-math) cannot fold NaN checks away.
    let c = self.cur;
    let bits = self.as_int(f);
    let mask = self.s.m.i32(0x7FFF_FFFF);
    let abs = self.s.m.bin(c, Bin::And, bits, mask);
    let inf = self.s.m.i32(0x7F80_0000);
    let bad = self.s.m.cmp(c, pred::IUGE, abs, inf);
    let zero = self.s.m.f32(0);
    self.s.m.select(c, bad, zero, f)
}

pub(super) fn unary(&mut self, op: u32, f: V) -> V {
    self.s.op(
        self.cur,
        "unary.f32",
        Attr::ReadNone,
        self.s.t.f32,
        op,
        &[f],
    )
}

pub(super) fn binary(&mut self, op: u32, a: V, b: V) -> V {
    self.s.op(
        self.cur,
        "binary.f32",
        Attr::ReadNone,
        self.s.t.f32,
        op,
        &[a, b],
    )
}

pub(super) fn fmad(&mut self, a: V, b: V, c: V) -> V {
    self.s.op(
        self.cur,
        "tertiary.f32",
        Attr::ReadNone,
        self.s.t.f32,
        46,
        &[a, b, c],
    )
}

pub(super) fn round_half(&mut self, f: V, default_nearest: bool) -> V {
    match self.mode16 {
        round16::Mode::Explicit(0) => self.f16_nearest(f),
        round16::Mode::Explicit(3) => self.f16_toward_zero(f),
        // Keep the fork's existing behavior for modes this path does not model.
        _ if default_nearest => self.f16_nearest(f),
        _ => self.s.op(self.cur, "legacyF32ToF16", Attr::ReadNone, self.s.t.i32, 130, &[f]),
    }
}

/// `f` as an f16 in the low bits, rounded toward zero: the nearest-even
/// conversion, one step back toward zero where it rounded away (which
/// also turns an overflow to infinity into the largest finite half).
pub(super) fn f16_toward_zero(&mut self, f: V) -> V {
    let c = self.cur;
    let i32t = self.s.t.i32;
    let h = self
        .s
        .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f]);
    let back = self
        .s
        .op(c, "legacyF16ToF32", Attr::ReadNone, self.s.t.f32, 131, &[h]);
    let (fa, ba) = (self.unary(6, f), self.unary(6, back));
    // Ordered: never for NaN.
    let away = self.s.m.cmp(c, pred::OGT, ba, fa);
    let one = self.s.m.i32(1);
    let stepped = self.s.m.bin(c, Bin::Sub, h, one);
    self.s.m.select(c, away, stepped, h)
}

/// `f` as an f16 in the low bits, rounded to nearest, ties to even, as the console's
/// 16-bit float operations round, whatever the host's own conversion does: D3D lets
/// `f32tof16` round toward zero, and the NVIDIA driver's does (measured on an RTX 4070:
/// `wave64_tests`). The conversion toward zero, or the next half away from zero where
/// that one is nearer, or as near and the first one odd. Past the largest half the next
/// one counts as 2^16, the bound IEEE rounds by, so 65520 and up become infinity.
/// (`f` is an f32 result of two halves here; rounding it again to 16 bits gives the
/// rounding of the exact result, 24 bits being more than twice 11 and two.)
pub(super) fn f16_nearest(&mut self, f: V) -> V {
    let c = self.cur;
    let f32t = self.s.t.f32;
    let lo = self.f16_toward_zero(f);
    let (one, zero) = (self.s.m.i32(1), self.s.m.i32(0));
    let hi = self.s.m.bin(c, Bin::Add, lo, one);
    let size = |l: &mut Self, h: V| {
        let w = l.s.op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
        l.unary(6, w)
    };
    let (below, above) = (size(self, lo), size(self, hi));
    let (magnitude, infinity) = (self.s.m.i32(0x7FFF), self.s.m.i32(0x7C00));
    let m = self.s.m.bin(c, Bin::And, hi, magnitude);
    let top = self.s.m.cmp(c, pred::EQ, m, infinity);
    let bound = self.s.m.f32(65536.0f32.to_bits());
    let above = self.s.m.select(c, top, bound, above);
    let fa = self.unary(6, f);
    // (both differences are exact: the three values lie within one half's step)
    let under = self.s.m.bin(c, Bin::Sub, fa, below);
    let over = self.s.m.bin(c, Bin::Sub, above, fa);
    // Ordered: never for NaN, which stays what the conversion made of it.
    let nearer = self.s.m.cmp(c, pred::OLT, over, under);
    let tie = self.s.m.cmp(c, pred::OEQ, over, under);
    let odd = self.s.m.bin(c, Bin::And, lo, one);
    let odd = self.s.m.cmp(c, pred::NE, odd, zero);
    let tie = self.s.m.bin(c, Bin::And, tie, odd);
    let up = self.s.m.bin(c, Bin::Or, nearer, tie);
    self.s.m.select(c, up, hi, lo)
}

/// `(a >> off[4:0]) & ((1 << width) - 1)`, sign-extended from the field's
/// top bit when `signed`; widths from 32 on take every bit. A signed
/// field that runs past bit 31 extends from bit 31, as the hardware
/// does: the shift is arithmetic then.
pub(super) fn bfe(&mut self, a: V, off: V, width: V, signed: bool) -> V {
    let c = self.cur;
    let (k31, k32, zero, one, ones) = (
        self.s.m.i32(31),
        self.s.m.i32(32),
        self.s.m.i32(0),
        self.s.m.i32(1),
        self.s.m.i32(u32::MAX),
    );
    let off = self.s.m.bin(c, Bin::And, off, k31);
    let shift = if signed { Bin::AShr } else { Bin::LShr };
    let shifted = self.s.m.bin(c, shift, a, off);
    let full = self.s.m.cmp(c, pred::IUGE, width, k32);
    let w = self.s.m.bin(c, Bin::And, width, k31);
    let mask = self.s.m.bin(c, Bin::Shl, one, w);
    let mask = self.s.m.bin(c, Bin::Sub, mask, one);
    let mask = self.s.m.select(c, full, ones, mask);
    let r = self.s.m.bin(c, Bin::And, shifted, mask);
    if !signed {
        return r;
    }
    // Sign-extend a field narrower than 32 bits (none for width 0).
    let left = self.s.m.bin(c, Bin::Sub, k32, w);
    let left = self.s.m.bin(c, Bin::And, left, k31);
    let t = self.s.m.bin(c, Bin::Shl, r, left);
    let t = self.s.m.bin(c, Bin::AShr, t, left);
    let is0 = self.s.m.cmp(c, pred::EQ, w, zero);
    let keep = self.s.m.bin(c, Bin::Or, full, is0);
    self.s.m.select(c, keep, r, t)
}

/// Holds a pixel float colour output to `[-65024, 65024]` (`VICTORY_HDR_CLAMP`).
/// Prevents >65504 values from becoming `+Inf` in 16-bit float host targets
/// (which the title's tonemap turns into black blobs/glitter).
pub(super) fn clamp_hdr(&mut self, f: V) -> V {
    if !hdr_clamp() {
        return f;
    }
    self.clamp_hdr_value(f)
}

pub(super) fn clamp_hdr_value(&mut self, f: V) -> V {
    let c = self.cur;
    let min = self.s.m.f32((-HDR_MAX).to_bits());
    let max = self.s.m.f32(HDR_MAX.to_bits());
    let zero = self.s.m.f32(0);
    let lo = self.binary(35, f, min); // FMax
    let hi = self.binary(36, lo, max); // FMin
    let nan = self.is_nan_f32(f);
    self.s.m.select(c, nan, zero, hi)
}

/// Whether an f32 value is NaN, tested in integer arithmetic so host
/// drivers (such as NVIDIA) do not fold `fcmp uno` away under fast-math.
pub(super) fn is_nan_f32(&mut self, f: V) -> V {
    let c = self.cur;
    let bits = self.as_int(f);
    let mask = self.s.m.i32(0x7FFF_FFFF);
    let abs = self.s.m.bin(c, Bin::And, bits, mask);
    let inf = self.s.m.i32(0x7F80_0000);
    self.s.m.cmp(c, pred::IUGT, abs, inf)
}

/// `a - floor(a)`, which on the hardware never reaches 1.0: where it
/// would round to it (a tiny negative `a`), the result is `below_one`,
/// the largest value under 1.0 in the operation's width. Hosts differ
/// here (some give 1.0). Comparing against a `threshold` distinct from
/// `below_one` prevents drivers (observed on NVIDIA) from folding
/// `r > k ? k : r` into `minNum` (`FMNMX`) and swallowing NaN.
pub(super) fn fract(&mut self, a: V, threshold: f32, below_one: f32) -> V {
    let c = self.cur;
    let r = self.unary(22, a);
    if host_rdna() & super::rdna::FRACT != 0 && below_one == f32::from_bits(0x3F7F_FFFF) {
        return r;
    }
    let limit = self.s.m.f32(threshold.to_bits());
    let k = self.s.m.f32(below_one.to_bits());
    let over = self.s.m.cmp(c, pred::OGE, r, limit);
    self.s.m.select(c, over, k, r)
}

/// Sine, or cosine, of an angle in turns, as the hardware takes it. The
/// whole turns are taken off first (`x - round_even(x)`, exact, within
/// half a turn), so a large angle keeps its fraction; scaling to radians
/// first rounds it away. A zero passes unreduced (the sine of -0 is -0).
/// The sine of a half turn and the cosine of a quarter turn are exactly
/// +0 on the hardware, where the host's function of the rounded angle
/// gives about 1e-7. Infinities and NaN give NaN.
/// shortcut: below 2^-12 turns the hardware scales by a slightly
/// different constant than 2π (a last-place difference).
pub(super) fn trig_turns(&mut self, x: V, cosine: bool) -> V {
    let c = self.cur;
    let zero = self.s.m.f32(0);
    let whole = self.unary(26, x);
    let part = self.s.m.bin(c, Bin::Sub, x, whole);
    let is_zero = self.s.m.cmp(c, pred::OEQ, x, zero);
    let part = self.s.m.select(c, is_zero, x, part);
    let k = self.s.m.f32(TWO_PI.to_bits());
    let angle = self.s.m.bin(c, Bin::Mul, part, k);
    let r = self.unary(if cosine { 12 } else { 13 }, angle);
    let at = if cosine { 0.25f32 } else { 0.5 };
    let at = self.s.m.f32(at.to_bits());
    let size = self.unary(6, part);
    let exact = self.s.m.cmp(c, pred::OEQ, size, at);
    self.s.m.select(c, exact, zero, r)
}

/// The high dword of a 32 × 32-bit product.
pub(super) fn mul_hi(&mut self, a: V, b: V, signed: bool) -> V {
    let c = self.cur;
    let i64t = self.s.m.int(64);
    let ext = if signed { Cast::SExt } else { Cast::ZExt };
    let a = self.s.m.cast(c, ext, a, i64t);
    let b = self.s.m.cast(c, ext, b, i64t);
    let m = self.s.m.bin(c, Bin::Mul, a, b);
    let k32 = self.s.m.int_const(i64t, 32);
    let hi = self.s.m.bin(c, Bin::LShr, m, k32);
    self.s.flags |= flags::INT64;
    self.s.m.cast(c, Cast::Trunc, hi, self.s.t.i32)
}

/// `0 × anything = 0`, as in D3D9.
///
/// On a host that is not the console's own kind of hardware the two tests
/// for a zero factor are always written. Where both factors are the same
/// value they are left out (`VICTORY_MUL_SELF`): a zero squared is `+0`
/// as the tests would have it, and no other value is a zero times an
/// infinity or no number, the one product they make a zero of. The module
/// already writes one comparison and no `or` there, so what is left out
/// is that comparison and the select after it.
pub(super) fn legacy_mul(&mut self, a: V, b: V) -> V {
    let c = self.cur;
    if host_rdna() & super::rdna::LEGACY != 0 {
        let m = self.s.m.bin(c, Bin::Mul, a, b);
        let zero = self.s.m.f32(0);
        // A product is not 0 only where one factor is 0 and the other an
        // infinity or no number: never of a value with itself, nor of two
        // finite ones, and only where the finite one of two is 0.
        let (fa, fb) = (self.s.m.bounded(a, 12).is_some(), self.s.m.bounded(b, 12).is_some());
        let not_zero = |l: &Self, x: V| l.s.m.float_k(x).is_some_and(|k| k != 0.0 && k.is_finite());
        if a == b || fa && fb || not_zero(self, a) || not_zero(self, b) {
            return m;
        }
        let asked = match (fa, fb) {
            (true, _) => a,
            (_, true) => b,
            _ => {
                let (a, b) = (self.unary(6, a), self.unary(6, b));
                self.binary(36, a, b)
            }
        };
        let z = self.s.m.cmp(c, pred::OEQ, asked, zero);
        return self.s.m.select(c, z, zero, m);
    }
    let m = self.s.m.bin(c, Bin::Mul, a, b);
    let zero = self.s.m.f32(0);
    if a == b && cost::on(Rewrite::LegacyMulSelf) {
        return m;
    }
    let az = self.s.m.cmp(c, pred::OEQ, a, zero);
    let bz = self.s.m.cmp(c, pred::OEQ, b, zero);
    let z = self.s.m.bin(c, Bin::Or, az, bz);
    self.s.m.select(c, z, zero, m)
}

pub(super) fn boolean(&mut self, b: Bool, at: usize) -> Result<V, Why> {
    if b == Bool::TRUE || b == Bool::FALSE {
        return Ok(self.s.m.bool(b == Bool::TRUE));
    }
    if let Some(&v) = self.bools.get(&(at, b)) {
        return Ok(v);
    }
    let (atom, lo, hi) = self.x.st.bools.node(b).expect("not a constant");
    let a = self.atom(atom, at)?;
    let m = &mut self.s.m;
    let v = match (lo, hi) {
        (Bool::FALSE, Bool::TRUE) => a,
        (Bool::TRUE, Bool::FALSE) => {
            let t = m.bool(true);
            m.bin(at, Bin::Xor, a, t)
        }
        (Bool::FALSE, h) => {
            let h = self.boolean(h, at)?;
            self.s.m.bin(at, Bin::And, a, h)
        }
        (l, Bool::TRUE) => {
            let l = self.boolean(l, at)?;
            self.s.m.bin(at, Bin::Or, a, l)
        }
        (l, h) => {
            let l = self.boolean(l, at)?;
            let h = self.boolean(h, at)?;
            self.s.m.select(at, a, h, l)
        }
    };
    self.bools.insert((at, b), v);
    Ok(v)
}

/// Intersects a tracked lane-mask boolean `on` with [`Self::partial_active`]
/// when `mask` only holds bits of lanes active under EXEC (`st.active`), so
/// threads past a `DispatchX` count that stayed live for a barrier or
/// two-wave exchange read false.
pub(super) fn launched_mask(&mut self, at: usize, on: V, mask: Value) -> V {
    if let Some(active) = self.partial_active
        && self.x.st.active.contains(&mask)
    {
        self.s.m.bin(at, Bin::And, on, active)
    } else {
        on
    }
}
}
