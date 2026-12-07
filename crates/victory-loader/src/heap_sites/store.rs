
/// A store of a register or a constant to memory: where its parts are, so
/// that it can be made to another address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Store<'a> {
    pub(crate) code: &'a [u8],
    /// The REX byte, or the first byte of a three-byte VEX prefix.
    pub(crate) rex: Option<usize>,
    pub(crate) vex3: Option<usize>,
    /// The ModRM byte; past the address (SIB and displacement); past the constant.
    pub(crate) modrm: usize,
    pub(crate) address_end: usize,
    /// The address's index and base registers are of the upper eight.
    pub(crate) x: bool,
    pub(crate) b: bool,
    /// Bytes written.
    pub(crate) size: usize,
    /// The general register stored, if it is one.
    pub(crate) source: Option<u8>,
}

/// The store at the start of `code`, of the forms the hooks take: `mov` of a
/// register or a constant (1 to 8 bytes), and the vector stores of 16 and 32
/// bytes (`movups`, `movaps`, `movdqu`, `movdqa`, `movss`, `movsd` and their
/// VEX forms). Not an address relative to the instruction, nor one of the
/// stack, nor a segment's.
pub(crate) fn decode(code: &[u8]) -> Option<Store<'_>> {
    let mut i = 0;
    let mut legacy = None;
    while let Some(&p @ (0x66 | 0xf2 | 0xf3)) = code.get(i) {
        if legacy.replace(p).is_some() {
            return None;
        }
        i += 1;
    }
    let (rex, vex3, x, b, size, source, modrm, constant);
    match *code.get(i)? {
        first @ (0xc4 | 0xc5) => {
            if legacy.is_some() {
                return None;
            }
            let three = first == 0xc4;
            let one = *code.get(i + 1)?;
            let last = if three { *code.get(i + 2)? } else { one };
            let map = if three { one & 0x1f } else { 1 };
            if last >> 3 & 15 != 15 {
                return None;
            }
            let op_at = i + if three { 3 } else { 2 };
            let (op, pp) = (*code.get(op_at)?, last & 3);
            // vmovups/upd/ss/sd, vmovlps/lpd, vmovaps/apd, vmovdqa/dqu,
            // vmovq, vextractps (with its constant), vmovd/vmovq from a
            // vector register (VEX.W: 8 bytes).
            let (n, imm) = match (map, op, pp) {
                (1, 0x7e, 1) => (if three && last & 0x80 != 0 { 8 } else { 4 }, 0),
                (1, 0x11, 2) | (3, 0x17, 1) => (4, usize::from(map == 3)),
                (1, 0x11, 3) | (1, 0x13, 0 | 1) | (1, 0xd6, 1) => (8, 0),
                (1, 0x11, _) | (1, 0x29, 0 | 1) | (1, 0x7f, 1 | 2) => (16 << (last >> 2 & 1), 0),
                _ => return None,
            };
            (rex, vex3) = (None, three.then_some(i));
            (x, b) = (three && one & 0x40 == 0, three && one & 0x20 == 0);
            (size, source, modrm, constant) = (n, None, op_at + 1, imm);
        }
        _ => {
            let mut prefix = 0u8;
            rex = (code.get(i)? & 0xf0 == 0x40).then_some(i);
            if rex.is_some() {
                prefix = code[i];
                i += 1;
            }
            vex3 = None;
            (x, b) = (prefix & 2 != 0, prefix & 1 != 0);
            let wide = prefix & 8 != 0;
            let reg = |at: usize| code.get(at).map(|m| m >> 3 & 7);
            let (n, register, at, imm) = match (*code.get(i)?, legacy) {
                (0x88, None) => (1, true, i + 1, 0),
                (0x89, None) => (if wide { 8 } else { 4 }, true, i + 1, 0),
                (0x89, Some(0x66)) => (2, true, i + 1, 0),
                (0xc6, None) if reg(i + 1)? == 0 => (1, false, i + 1, 1),
                (0xc7, None) if reg(i + 1)? == 0 => (if wide { 8 } else { 4 }, false, i + 1, 4),
                (0xc7, Some(0x66)) if reg(i + 1)? == 0 => (2, false, i + 1, 2),
                (0x0f, _) => match (*code.get(i + 1)?, legacy) {
                    (0x11 | 0x29, None | Some(0x66)) | (0x7f, Some(0x66 | 0xf3)) => {
                        (16, false, i + 2, 0)
                    }
                    (0x11, Some(0xf3)) => (4, false, i + 2, 0),
                    (0x11, Some(0xf2)) => (8, false, i + 2, 0),
                    _ => return None,
                },
                _ => return None,
            };
            let r = reg(at)?;
            // A byte register without a prefix: 4 to 7 are the high bytes of the first four.
            source = register.then(|| {
                if n == 1 && rex.is_none() && r >= 4 {
                    r - 4
                } else {
                    r | (prefix & 4) << 1
                }
            });
            (size, modrm, constant) = (n, at, imm);
        }
    }
    let m = *code.get(modrm)?;
    let (mode, rm) = (m >> 6, m & 7);
    let mut end = modrm + 1;
    if mode == 3 {
        return None;
    }
    if rm == 4 {
        let sib = *code.get(end)?;
        end += 1;
        if sib & 7 == 4 && !b {
            return None; // the stack
        }
        if sib & 7 == 5 && mode == 0 {
            end += 4; // no base, an address of 32 bits
        }
    } else if rm == 5 && mode == 0 {
        return None; // relative to the instruction
    }
    end += match mode {
        1 => 1,
        2 => 4,
        _ => 0,
    };
    let code = code.get(..end + constant)?;
    Some(Store {
        code,
        rex,
        vex3,
        modrm,
        address_end: end,
        x,
        b,
        size,
        source,
    })
}

impl Store<'_> {
    /// The registers the address is made of: its base and its index (by
    /// number).
    pub(crate) fn regs(&self) -> (Option<u8>, Option<u8>) {
        let m = self.code[self.modrm];
        let (mode, rm) = (m >> 6, m & 7);
        if rm != 4 {
            return (Some(rm | u8::from(self.b) << 3), None);
        }
        let sib = self.code[self.modrm + 1];
        let base = (!(sib & 7 == 5 && mode == 0)).then_some(sib & 7 | u8::from(self.b) << 3);
        let index = sib >> 3 & 7 | u8::from(self.x) << 3;
        (base, (index != 4).then_some(index))
    }

    /// `lea reg, [the store's address]` (`reg` one of the first eight).
    pub(crate) fn lea(&self, reg: u8) -> Vec<u8> {
        let m = self.code[self.modrm];
        let mut out = vec![
            0x48 | u8::from(self.x) << 1 | u8::from(self.b),
            0x8d,
            m & 0xc7 | reg << 3,
        ];
        out.extend(&self.code[self.modrm + 1..self.address_end]);
        out
    }

    /// The same store to `[reg]` (`reg` one of the first eight, not the stack
    /// pointer nor rbp).
    pub(crate) fn to(&self, reg: u8) -> Vec<u8> {
        let mut out = self.code[..self.modrm].to_vec();
        if let Some(at) = self.rex {
            out[at] &= !3;
        }
        if let Some(at) = self.vex3 {
            out[at + 1] |= 0x60;
        }
        out.push(self.code[self.modrm] & 0x38 | reg);
        out.extend(&self.code[self.address_end..]);
        out
    }
}
