use super::*;

pub(crate) fn fits_host_regs(console_vgprs: u16) -> bool {
    2 * u32::from(console_vgprs) + u32::from(TEMP_VGPRS) <= u32::from(HOST_MAX_REGS)
}

/// Whether console wave64 compute programs that a 32-lane host cannot run in
/// another exact form are folded: only with `VICTORY_WAVE_FOLDED=1`. Off by
/// default: on many cards the folded programs cost so much card time that
/// play fell to a few frames a second, and foliage flickered. Part of the
/// translation: the shader cache keys on it.
pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WAVE_FOLDED").is_some_and(|v| v == "1"))
}

/// Whether, with folding off, a program is still folded where its next form would
/// be one that costs group barriers (deep skips, wave-wide branches), an approximate
/// one, or none: yes unless `VICTORY_WAVE_FOLDED=0`.
pub fn last_resort() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WAVE_FOLDED").is_none_or(|v| v != "0"))
}

/// Which console half a copy of a vector instruction runs for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Half {
    /// Lanes 0..31: the registers as they are.
    A,
    /// Lanes 32..63: the twins; VCC's upper dword named where the console's
    /// instruction names VCC (an implicit VCC as an explicit `vcc_hi`).
    B,
    /// Lanes 32..63 with VCC's dwords swapped around the copy, for an implicit
    /// VCC no other encoding can name (DPP and SDWA forms, `v_div_fmas`).
    BSwap,
}

/// What [`valu_copy`] stops with when the upper half needs [`Half::BSwap`].
pub(crate) const NEEDS_SWAP: Why = "an implicit VCC only a swap names";

pub(crate) fn upper(half: Half) -> bool {
    half != Half::A
}

/// A source operand to assemble: a 9-bit operand code (SGPR, inline constant,
/// 256 + VGPR) or a literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Src {
    Code(u16),
    Lit(u32),
}

pub(crate) fn sgpr(c: u8) -> Src {
    Src::Code(u16::from(c))
}

pub(crate) fn vgpr(v: u8) -> Src {
    Src::Code(256 + u16::from(v))
}

/// An integer: inline when it can be, else a literal.
pub(crate) fn int(k: i32) -> Src {
    match k {
        0..=64 => Src::Code(128 + k as u16),
        -16..=-1 => Src::Code((192 - k) as u16),
        _ => Src::Lit(k as u32),
    }
}

/// Where a branch goes: an instruction of the console program, by offset.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Target {
    Orig(usize),
}

/// Machine code being written, with the branches still to resolve.
#[derive(Debug, Default)]
pub(crate) struct Asm {
    pub(crate) words: Vec<u32>,
    /// (word of a SOPP branch, where it goes, the console instruction it is of)
    pub(crate) branches: Vec<(usize, Target, usize)>,
    /// Far jumps: (word of the `s_getpc_b64`, where it goes)
    pub(crate) far: Vec<(usize, Target)>,
    /// Instructions whose VGPRs are moved: (first word, destination base, source base).
    pub(crate) bases: Vec<(usize, u16, u16)>,
}

pub(crate) fn opcode(encoding: Encoding, name: &str) -> u32 {
    u32::from(gfx10::opcode(encoding, name).unwrap_or_else(|| panic!("no opcode {name}")))
}

impl Asm {
    pub(crate) fn code(&mut self, s: Src, lit: &mut Option<u32>) -> u32 {
        match s {
            Src::Code(c) => u32::from(c),
            Src::Lit(x) => {
                debug_assert!(lit.is_none_or(|l| l == x), "two literals");
                *lit = Some(x);
                255
            }
        }
    }

    pub(crate) fn finish(&mut self, w: &[u32], lit: Option<u32>) {
        self.words.extend_from_slice(w);
        self.words.extend(lit);
    }

    pub(crate) fn sop1(&mut self, name: &str, d: u8, s: Src) {
        let mut l = None;
        let c = self.code(s, &mut l);
        let w = 0b1_0111_1101 << 23 | u32::from(d) << 16 | opcode(Encoding::Sop1, name) << 8 | c & 0xFF;
        self.finish(&[w], l);
    }

    pub(crate) fn sop2(&mut self, name: &str, d: u8, a: Src, b: Src) {
        let mut l = None;
        let (a, b) = (self.code(a, &mut l), self.code(b, &mut l));
        let w = 0b10 << 30 | opcode(Encoding::Sop2, name) << 23 | u32::from(d) << 16 | (b & 0xFF) << 8 | a & 0xFF;
        self.finish(&[w], l);
    }

    pub(crate) fn sopc(&mut self, name: &str, a: Src, b: Src) {
        let mut l = None;
        let (a, b) = (self.code(a, &mut l), self.code(b, &mut l));
        let w = 0b1_0111_1110 << 23 | opcode(Encoding::Sopc, name) << 16 | (b & 0xFF) << 8 | a & 0xFF;
        self.finish(&[w], l);
    }

    pub(crate) fn sopp(&mut self, name: &str, imm: u16) {
        let w = 0b1_0111_1111 << 23 | opcode(Encoding::Sopp, name) << 16 | u32::from(imm);
        self.words.push(w);
    }

    pub(crate) fn branch(&mut self, name: &str, t: Target, origin: usize) {
        self.branches.push((self.words.len(), t, origin));
        self.sopp(name, 0);
    }

    /// The compiler's far jump through `p`, `p + 1` (five words, which the
    /// decoder follows): `s_getpc_b64`, `s_add_u32` of the distance,
    /// `s_addc_u32` of its sign, `s_setpc_b64`.
    pub(crate) fn far_jump(&mut self, p: u8, t: Target) {
        self.far.push((self.words.len(), t));
        self.sop1("s_getpc_b64", p, int(0));
        self.sop2("s_add_u32", p, sgpr(p), Src::Lit(0));
        self.sop2("s_addc_u32", p + 1, sgpr(p + 1), int(0));
        self.sop1("s_setpc_b64", 0, sgpr(p));
    }

    pub(crate) fn vop1(&mut self, name: &str, vd: u8, s: Src) {
        let mut l = None;
        let c = self.code(s, &mut l);
        let w = 0b011_1111 << 25 | u32::from(vd) << 17 | opcode(Encoding::Vop1, name) << 9 | c;
        self.finish(&[w], l);
    }

    /// VOP3: `dst` is the VGPR or SGPR destination field, `sdst` bits 14:8
    /// (VOP3B's scalar destination; 0 otherwise).
    pub(crate) fn vop3(&mut self, name: &str, dst: u8, sdst: u8, s: &[Src]) {
        let mut l = None;
        let mut w1 = 0;
        for (i, &x) in s.iter().enumerate() {
            w1 |= self.code(x, &mut l) << (9 * i);
        }
        let w0 = 0b11_0101 << 26 | opcode(Encoding::Vop3, name) << 16 | u32::from(sdst) << 8 | u32::from(dst);
        self.finish(&[w0, w1], l);
    }

    pub(crate) fn raw(&mut self, w: &[u32]) {
        self.words.extend_from_slice(w);
    }

    /// The next instruction's VGPRs are moved: destinations by `dst`, sources by `src`
    /// (`gfx10::Instruction::vgpr_base`).
    pub(crate) fn based(&mut self, dst: u16, src: u16) {
        if (dst, src) != (0, 0) {
            self.bases.push((self.words.len(), dst, src));
        }
    }
}

/// The last dword of a folded program's code: before it, the count of VGPR bases and
/// the bases themselves (byte offset, destination base | source base << 16).
pub(crate) const BASES_MAGIC: u32 = 0xF01D_BA5E;

/// The VGPR bases a folded program's code ends with ([`BASES_MAGIC`]), by byte offset.
pub(crate) fn vgpr_bases(code: &[u8]) -> Vec<(usize, (u16, u16))> {
    let word = |i: usize| code.get(4 * i..4 * i + 4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
    let n = code.len() / 4;
    if n < 2 || word(n - 1) != Some(BASES_MAGIC) {
        return Vec::new();
    }
    let count = word(n - 2).unwrap_or(0) as usize;
    if 2 * count + 2 > n {
        return Vec::new();
    }
    let first = n - 2 - 2 * count;
    (0..count)
        .filter_map(|k| {
            let (o, b) = (word(first + 2 * k)?, word(first + 2 * k + 1)?);
            Some((o as usize, (b as u16, (b >> 16) as u16)))
        })
        .collect()
}
