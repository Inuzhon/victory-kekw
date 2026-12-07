use super::*;

/// What one copy of a vector instruction reads and writes of the console's
/// scalar registers (by console register code), for ordering the copies.
#[derive(Debug, Default, Clone)]
pub(crate) struct Side {
    pub(crate) words: Vec<u32>,
    pub(crate) reads: Vec<u8>,
    pub(crate) writes: Vec<u8>,
}

/// A vector instruction's two copies.
#[derive(Debug, Default, Clone)]
pub(crate) struct Twin {
    pub(crate) a: Side,
    pub(crate) b: Side,
    /// Writes EXEC (a `v_cmpx`): the last of its run.
    pub(crate) exec: bool,
    /// Its upper copy is [`Half::BSwap`]'s: VCC's dwords swap around it.
    pub(crate) vcc: bool,
    /// A run of its own: it writes memory (the halves would reorder other
    /// accesses), or swaps VCC.
    pub(crate) store: bool,
    /// A run of its own whose upper copy goes first: the lower copy writes a scalar the
    /// upper one reads (`v_cmp_eq_i32 s[0:1], s0, v0` writes s0 with lanes 0..31 and
    /// reads s0 for lanes 32..63), and the upper copy writes none the lower one reads.
    pub(crate) upper_first: bool,
}

impl Twin {
    /// Orders a twin whose lower copy writes what its upper copy reads ([`Twin::upper_first`]).
    pub(crate) fn ordered(mut self) -> Result<Self, Why> {
        let meets = |a: &[u8], b: &[u8]| a.iter().any(|r| b.contains(r));
        if meets(&self.a.writes, &self.b.reads) {
            if meets(&self.b.writes, &self.a.reads) {
                return Err("a vector instruction whose halves each write what the other reads");
            }
            self.upper_first = true;
        }
        Ok(self)
    }
}

/// Spare registers of the rewrite.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Spare {
    /// VGPR offset of the twins.
    pub(crate) n: u8,
    /// The console's EXEC (low dword; the high one follows).
    pub(crate) e: u8,
    /// SCC kept across a rewrite that changes it.
    pub(crate) save: u8,
    /// VCC's dwords trading places.
    pub(crate) swap: u8,
    pub(crate) t: [u8; 3],
    /// A pair for far jumps.
    pub(crate) jp: u8,
}

/// The console's 1-dword scalar operand `c` read or written by a vector
/// instruction's copy for `half`.
pub(crate) fn data(c: u8, half: Half, x: &Spare) -> u8 {
    match (half, c) {
        (Half::A, EXEC_HI) => x.e + 1,
        (Half::B | Half::BSwap, EXEC_LO) => x.e,
        (Half::B | Half::BSwap, EXEC_HI) => EXEC_LO,
        (Half::BSwap, VCC_LO) => VCC_HI,
        (Half::BSwap, VCC_HI) => VCC_LO,
        _ => c,
    }
}

/// The dword of the console's lane mask at `c` (its low dword) that the copy
/// for `half` reads or writes.
pub(crate) fn mask(c: u8, half: Half, x: &Spare) -> u8 {
    match half {
        _ if c == NULL => NULL,
        Half::A => data(c, half, x),
        Half::B | Half::BSwap => data(c + 1, half, x),
    }
}

/// The console code of the mask dword a copy for `half` uses (for ordering).
pub(crate) fn mask_console(c: u8, half: Half) -> u8 {
    match half {
        Half::A => c,
        Half::B | Half::BSwap => c + 1,
    }
}

/// A scalar operand code between runs of vector instructions: the console's
/// EXEC is E.
pub(crate) fn scalar(c: u8, x: &Spare) -> u8 {
    match c {
        EXEC_LO => x.e,
        EXEC_HI => x.e + 1,
        _ => c,
    }
}

/// A VGPR field of a copy for `half`: the machine word keeps the console's
/// number, the upper half's copy names its twin through its VGPR base
/// ([`Asm::based`]).
pub(crate) fn twin(v: u32, half: Half, x: &Spare) -> Result<u32, Why> {
    match half {
        Half::A => Ok(v),
        _ if v < u32::from(x.n) => Ok(v),
        _ => Err("a VGPR past the program's count"),
    }
}

/// A 9-bit source field of a vector instruction's copy; `dwords` of data (a mask
/// operand goes through [`mask`] instead).
pub(crate) fn source9(code: u32, dwords: u8, half: Half, x: &Spare, side: &mut Side) -> Result<u32, Why> {
    match code {
        0..=127 => {
            let c = code as u8;
            if c == NULL {
                return Ok(code);
            }
            if dwords == 1 {
                side.reads.push(c);
                return Ok(u32::from(data(c, half, x)));
            }
            side.reads.extend((0..dwords).map(|i| c + i));
            match c {
                EXEC_LO => Ok(u32::from(x.e)),
                VCC_LO if half == Half::BSwap => Err("VCC as 64-bit data of a vector instruction"),
                _ => Ok(code),
            }
        }
        251 | 252 | 254 => Err("vccz, execz or lds_direct as an operand"),
        253 => {
            side.reads.push(SCC);
            Ok(code)
        }
        128..=255 => Ok(code),
        _ => Ok(256 + twin(code - 256, half, x)?),
    }
}

/// A mask source field (carry-in, `v_cndmask_b32`'s selector).
pub(crate) fn mask9(code: u32, half: Half, x: &Spare, side: &mut Side) -> Result<u32, Why> {
    match code {
        0..=127 => {
            let c = code as u8;
            if c != NULL {
                side.reads.push(mask_console(c, half));
            }
            Ok(u32::from(mask(c, half, x)))
        }
        // An inline integer sign-extends to 64 bits, a literal zero-extends.
        128 => Ok(code),
        129..=192 | 255 if upper(half) => Ok(128),
        129..=192 | 255 => Ok(code),
        193..=208 => Ok(code),
        _ => Err("a float or special constant as a lane mask"),
    }
}
