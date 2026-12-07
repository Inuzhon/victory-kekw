use super::*;

/// The copy of VALU instruction `inst` for `half`.
pub(crate) fn valu_copy(inst: &Instruction, name: &str, half: Half, x: &Spare, t: &mut Twin) -> Result<Side, Why> {
    let Fields::Valu(v) = inst.fields(true) else {
        unreachable!("a VALU encoding")
    };
    let mut side = Side::default();
    let mut w = inst.words.clone();
    let carry_in = name.ends_with("_co_ci_u32") || name == "v_cndmask_b32";
    let dwords = |i: usize| match v.src.get(i) {
        Some(&Operand::Scalar { dwords, .. } | &Operand::Vector { dwords, .. }) => dwords,
        _ => 1,
    };
    let vcc_dword = |s: &mut Side| s.reads.push(mask_console(VCC_LO, half));
    match inst.encoding {
        Encoding::Vop1 | Encoding::Vop2 | Encoding::Vopc => {
            let src0 = w[0] & 0x1FF;
            let two = inst.encoding != Encoding::Vop1;
            let mut vsrc1_sgpr = false;
            match src0 {
                0xF9 => {
                    let mut ext = w[1];
                    let c0 = ext & 0xFF;
                    let c0 = if ext >> 23 & 1 == 1 {
                        source9(c0, dwords(0), half, x, &mut side)? & 0xFF
                    } else {
                        twin(c0, half, x)?
                    };
                    ext = ext & !0xFF | c0;
                    vsrc1_sgpr = ext >> 31 & 1 == 1;
                    if inst.encoding == Encoding::Vopc && name.starts_with("v_cmpx") {
                        // GFX10: a compare into EXEC writes EXEC only, in SDWA as in its other
                        // forms (`v_cmpx_lt_u32 exec, v4, s20 src0_sel:WORD_0`)
                        if ext >> 15 & 1 == 1 {
                            return Err("an SDWA v_cmpx with a scalar destination");
                        }
                        t.exec = true;
                    } else if inst.encoding == Encoding::Vopc {
                        if ext >> 15 & 1 == 1 {
                            let d = (ext >> 8 & 0x7F) as u8;
                            if d != NULL {
                                side.writes.push(mask_console(d, half));
                            }
                            ext = ext & !(0x7F << 8) | u32::from(mask(d, half, x)) << 8;
                        } else {
                            side.writes.push(mask_console(VCC_LO, half));
                            if half == Half::B {
                                // VCC's upper dword as the explicit destination
                                ext = ext & !(0xFF << 8) | (1 << 15 | u32::from(VCC_HI) << 8);
                            }
                        }
                    }
                    w[1] = ext;
                }
                0xFA | 0xE9 | 0xEA => {
                    let ext = w[1];
                    w[1] = ext & !0xFF | twin(ext & 0xFF, half, x)?;
                }
                _ => {
                    w[0] = w[0] & !0x1FF | source9(src0, dwords(0), half, x, &mut side)?;
                }
            }
            if two {
                let c1 = w[0] >> 9 & 0xFF;
                let c1 = if vsrc1_sgpr {
                    source9(c1, dwords(1), half, x, &mut side)? & 0xFF
                } else {
                    twin(c1, half, x)?
                };
                w[0] = w[0] & !(0xFF << 9) | c1 << 9;
            }
            match inst.encoding {
                Encoding::Vopc if src0 != 0xF9 => {
                    if name.starts_with("v_cmpx") {
                        t.exec = true;
                    } else {
                        side.writes.push(mask_console(VCC_LO, half));
                    }
                }
                Encoding::Vopc => {}
                _ => {
                    let d = w[0] >> 17 & 0xFF;
                    w[0] = w[0] & !(0xFF << 17) | twin(d, half, x)? << 17;
                }
            }
            if inst.encoding == Encoding::Vop2 && carry_in {
                vcc_dword(&mut side);
                if name.ends_with("_co_ci_u32") {
                    side.writes.push(mask_console(VCC_LO, half));
                }
            }
        }
        Encoding::Vop3 | Encoding::Vop3p => {
            let vop3 = inst.encoding == Encoding::Vop3;
            let compare = vop3 && inst.opcode < 0x100;
            let d = w[0] & 0xFF;
            if compare {
                let d = d as u8;
                if name.starts_with("v_cmpx") {
                    // (GFX10: the destination field names EXEC)
                    if d != EXEC_LO {
                        return Err("a VOP3 v_cmpx with another destination");
                    }
                    t.exec = true;
                    w[0] = w[0] & !0xFF | u32::from(mask(d, half, x));
                } else {
                    if d == EXEC_LO {
                        t.exec = true;
                    }
                    if d != NULL {
                        side.writes.push(mask_console(d, half));
                    }
                    w[0] = w[0] & !0xFF | u32::from(mask(d, half, x));
                }
            } else {
                w[0] = w[0] & !0xFF | twin(d, half, x)?;
            }
            if vop3 && v.carry.is_some() {
                let s = (w[0] >> 8 & 0x7F) as u8;
                if s == EXEC_LO {
                    return Err("a carry into EXEC");
                }
                if s != NULL {
                    side.writes.push(mask_console(s, half));
                }
                w[0] = w[0] & !(0x7F << 8) | u32::from(mask(s, half, x)) << 8;
            }
            let mut w1 = w[1];
            for i in 0..v.src.len().min(3) {
                if matches!(v.src[i], Operand::Attr { .. }) {
                    return Err("an interpolation");
                }
                let f = w1 >> (9 * i) & 0x1FF;
                let g = if vop3 && i == 2 && carry_in {
                    mask9(f, half, x, &mut side)?
                } else {
                    source9(f, dwords(i), half, x, &mut side)?
                };
                w1 = w1 & !(0x1FF << (9 * i)) | g << (9 * i);
            }
            w[1] = w1;
            // a literal mask operand became an inline 0: the literal goes with it
            if w.len() == 3 && !(0..3).any(|i| w1 >> (9 * i) & 0x1FF == 255) {
                w.truncate(2);
            }
        }
        _ => unreachable!("a VALU encoding"),
    }
    if name.starts_with("v_div_fmas") {
        if half == Half::B {
            return Err(NEEDS_SWAP);
        }
        vcc_dword(&mut side);
    }
    // The upper half of an implicit VCC (a VOPC destination, VOP2's carry or
    // selector): the VOP3 form, which names VCC's upper dword.
    let implicit = match inst.encoding {
        Encoding::Vopc => !name.starts_with("v_cmpx") && w[0] & 0x1FF != 0xF9,
        Encoding::Vop2 => carry_in,
        _ => false,
    };
    if half == Half::B && implicit {
        let src0 = w[0] & 0x1FF;
        if matches!(src0, 0xF9 | 0xFA | 0xE9 | 0xEA) {
            return Err(NEEDS_SWAP);
        }
        let op = u32::from(gfx10::opcode(Encoding::Vop3, name).ok_or("an opcode without a VOP3 form")?);
        let vsrc1 = 256 + (w[0] >> 9 & 0xFF);
        let hi = u32::from(VCC_HI);
        let (dst, sdst, src2) = match inst.encoding {
            Encoding::Vopc => (hi, 0, 0),
            _ if name.ends_with("_co_ci_u32") => (w[0] >> 17 & 0xFF, hi, hi),
            _ => (w[0] >> 17 & 0xFF, 0, hi),
        };
        let mut v3 = vec![
            0b11_0101 << 26 | op << 16 | sdst << 8 | dst,
            src0 | vsrc1 << 9 | src2 << 18,
        ];
        if src0 == 255 {
            v3.push(w[1]);
        }
        w = v3;
    }
    side.words = w;
    Ok(side)
}

/// `v_mbcnt_lo/hi_u32_b32 d, mask, add` (VOP3): lane t's count of the mask's
/// bits below it. Lanes 0..31 count the low dword's (the instruction as it is)
/// and nothing of the high; lanes 32..63 all 32 bits of the low dword
/// (`v_bcnt_u32_b32`) and the high dword's below t (a low count of it).
pub(crate) fn mbcnt(inst: &Instruction, name: &str, x: &Spare) -> Result<Twin, Why> {
    if inst.encoding != Encoding::Vop3 {
        return Err("a v_mbcnt outside VOP3");
    }
    let mut t = Twin::default();
    let w = &inst.words;
    let lit = w.get(2).copied();
    let src = |code: u32| if code == 255 { Src::Lit(lit.unwrap_or(0)) } else { Src::Code(code as u16) };
    let d = (w[0] & 0xFF) as u8;
    let (f0, f1) = (w[1] & 0x1FF, w[1] >> 9 & 0x1FF);
    let hi = name == "v_mbcnt_hi_u32_b32";
    for half in [Half::A, Half::B] {
        let mut side = Side::default();
        let s0 = source9(f0, 1, half, x, &mut side)?;
        let s1 = source9(f1, 1, half, x, &mut side)?;
        let vd = twin(u32::from(d), half, x)? as u8;
        let mut a = Asm::default();
        match (half, hi) {
            (Half::A, false) => a.vop3("v_mbcnt_lo_u32_b32", vd, 0, &[src(s0), src(s1)]),
            (Half::A, true) => a.vop1("v_mov_b32", vd, src(s1)),
            (_, false) => a.vop3("v_bcnt_u32_b32", vd, 0, &[src(s0), src(s1)]),
            (_, true) => a.vop3("v_mbcnt_lo_u32_b32", vd, 0, &[src(s0), src(s1)]),
        }
        side.words = a.words;
        match half {
            Half::A => t.a = side,
            _ => t.b = side,
        }
    }
    Ok(t)
}

/// Whether a vector memory instruction writes memory (LDS included).
pub(crate) fn writes_memory(inst: &Instruction, name: &str) -> bool {
    match inst.encoding {
        Encoding::Ds => !(name.starts_with("ds_read") || name.starts_with("ds_swizzle")),
        Encoding::Mubuf | Encoding::Mtbuf | Encoding::Flat | Encoding::Global | Encoding::Scratch => {
            !name.contains("_load_")
        }
        Encoding::Mimg => {
            !(name.starts_with("image_load")
                || name.starts_with("image_sample")
                || name.starts_with("image_gather")
                || name.starts_with("image_get_")
                || name.starts_with("image_bvh"))
        }
        _ => false,
    }
}

/// The copy of vector memory instruction `inst` for `half`: its VGPRs moved to
/// the twins for the upper half.
pub(crate) fn memory_copy(inst: &Instruction, name: &str, half: Half, x: &Spare) -> Result<Side, Why> {
    let mut w = inst.words.clone();
    let byte = |w: &mut Vec<u32>, i: usize, shift: u32| -> Result<(), Why> {
        let v = w[i] >> shift & 0xFF;
        let v = twin(v, half, x)?;
        w[i] = w[i] & !(0xFF << shift) | v << shift;
        Ok(())
    };
    let mut reads = Vec::new();
    let mut check = |op: &Operand| match *op {
        Operand::Scalar { code: EXEC_LO | EXEC_HI | VCC_LO | VCC_HI, .. } => {
            Err("EXEC or VCC as a memory instruction's operand")
        }
        Operand::Scalar { code, dwords } if code != NULL => {
            reads.extend(code..code + dwords);
            Ok(())
        }
        _ => Ok(()),
    };
    match inst.fields(true) {
        Fields::Ds { dst, addr, data, gds, .. } => {
            if gds
                || name.contains("addtid")
                || name.starts_with("ds_gws")
                || matches!(name, "ds_append" | "ds_consume" | "ds_ordered_count")
            {
                return Err("an LDS operation on the wave's lanes or the GDS");
            }
            if name.contains("permute") {
                return Err("ds_(b)permute");
            }
            if addr.is_some() {
                byte(&mut w, 1, 0)?;
            }
            for k in 0..data.len() {
                byte(&mut w, 1, 8 + 8 * k as u32)?;
            }
            if dst.is_some() {
                byte(&mut w, 1, 24)?;
            }
        }
        Fields::Buffer { data, offen, idxen, lds, soffset, rsrc, .. } => {
            if lds {
                return Err("a buffer load into LDS");
            }
            check(&soffset)?;
            check(&rsrc)?;
            if offen || idxen {
                byte(&mut w, 1, 0)?;
            }
            if data.is_some() {
                byte(&mut w, 1, 8)?;
            }
        }
        Fields::Image { addr, rsrc, sampler, .. } => {
            check(&rsrc)?;
            if let Some(s) = sampler {
                check(&s)?;
            }
            byte(&mut w, 1, 8)?;
            byte(&mut w, 1, 0)?;
            for i in 1..addr.len() {
                byte(&mut w, 2 + (i - 1) / 4, 8 * ((i - 1) % 4) as u32)?;
            }
        }
        Fields::Flat { dst, addr, data, saddr, lds, .. } => {
            if lds || inst.encoding == Encoding::Scratch {
                return Err("scratch or an LDS load through FLAT");
            }
            if let Some(s) = saddr {
                check(&s)?;
            }
            if addr.is_some() {
                byte(&mut w, 1, 0)?;
            }
            if data.is_some() {
                byte(&mut w, 1, 8)?;
            }
            if dst.is_some() {
                byte(&mut w, 1, 24)?;
            }
        }
        _ => return Err("an export or interpolation"),
    }
    Ok(Side { words: w, reads, writes: Vec::new() })
}

/// The bitwise 64-bit scalar operations, which act on each dword alone.
pub(crate) const SPLIT: &[&str] = &[
    "s_mov_b64",
    "s_cmov_b64",
    "s_not_b64",
    "s_wqm_b64",
    "s_cselect_b64",
    "s_and_b64",
    "s_or_b64",
    "s_xor_b64",
    "s_andn2_b64",
    "s_orn2_b64",
    "s_nand_b64",
    "s_nor_b64",
    "s_xnor_b64",
];

/// The two dwords of a 64-bit scalar source (inline integers sign-extend,
/// literals zero-extend).
pub(crate) fn halves(op: &Operand, x: &Spare) -> Result<(Src, Src), Why> {
    match *op {
        Operand::Scalar { code, .. } if code == NULL => Ok((sgpr(NULL), sgpr(NULL))),
        Operand::Scalar { code, .. } => {
            let c = scalar(code, x);
            Ok((sgpr(c), sgpr(c + 1)))
        }
        Operand::Const(c @ 128..=192) => Ok((Src::Code(u16::from(c)), int(0))),
        Operand::Const(c @ 193..=208) => Ok((Src::Code(u16::from(c)), int(-1))),
        Operand::Literal(l) => Ok((Src::Lit(l), int(0))),
        _ => Err("a float or special constant as a 64-bit scalar operand"),
    }
}

/// A 1-dword scalar source between runs.
pub(crate) fn source1(op: &Operand, x: &Spare) -> Result<Src, Why> {
    match *op {
        Operand::Scalar { code, .. } => Ok(sgpr(scalar(code, x))),
        Operand::Const(251 | 252 | 254) => Err("vccz, execz or lds_direct as an operand"),
        Operand::Const(c) => Ok(Src::Code(u16::from(c))),
        Operand::Literal(l) => Ok(Src::Lit(l)),
        _ => Err("an operand a scalar instruction cannot have"),
    }
}

pub(crate) fn dst_code(op: &Option<Operand>) -> Result<u8, Why> {
    match op {
        Some(Operand::Scalar { code, .. }) => Ok(*code),
        _ => Err("a scalar instruction without its destination"),
    }
}
