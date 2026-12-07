
/// Code put together for a known address, with jumps to labels.
pub(crate) struct Asm {
    pub(crate) at: usize,
    pub(crate) code: Vec<u8>,
    pub(crate) labels: Vec<Option<usize>>,
    pub(crate) fixups: Vec<(usize, usize)>,
}

pub(crate) const JAE: u8 = 3;
pub(crate) const JNE: u8 = 5;

impl Asm {
    pub(crate) fn new(at: usize) -> Asm {
        Asm {
            at,
            code: Vec::new(),
            labels: Vec::new(),
            fixups: Vec::new(),
        }
    }

    pub(crate) fn put(&mut self, bytes: &[u8]) {
        self.code.extend(bytes);
    }

    pub(crate) fn label(&mut self) -> usize {
        self.labels.push(None);
        self.labels.len() - 1
    }

    pub(crate) fn here(&mut self, label: usize) {
        self.labels[label] = Some(self.code.len());
    }

    pub(crate) fn branch(&mut self, op: &[u8], label: usize) {
        self.code.extend(op);
        self.fixups.push((self.code.len(), label));
        self.code.extend([0; 4]);
    }

    pub(crate) fn jcc(&mut self, cc: u8, label: usize) {
        self.branch(&[0x0f, 0x80 | cc], label);
    }

    pub(crate) fn jmp(&mut self, label: usize) {
        self.branch(&[0xe9], label);
    }

    /// `op` (ending in a ModRM of `[rip + disp32]`) of the address `to`, if it
    /// reaches; no constant follows.
    pub(crate) fn rip(&mut self, op: &[u8], to: usize) -> Option<()> {
        self.code.extend(op);
        let from = self.at + self.code.len() + 4;
        self.code
            .extend(i32::try_from(to as i64 - from as i64).ok()?.to_le_bytes());
        Some(())
    }

    /// `op rel32` to the address `to`, if it reaches.
    pub(crate) fn rel(&mut self, op: &[u8], to: usize) -> Option<()> {
        self.code.extend(op);
        let from = self.at + self.code.len() + 4;
        self.code
            .extend(i32::try_from(to as i64 - from as i64).ok()?.to_le_bytes());
        Some(())
    }

    pub(crate) fn done(mut self) -> Option<Vec<u8>> {
        for (at, label) in std::mem::take(&mut self.fixups) {
            let to = self.labels[label]?;
            let rel = i32::try_from(to as i64 - (at as i64 + 4)).ok()?;
            self.code[at..at + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Some(self.code)
    }
}

/// `op r/m64, r64` between two of the first eight registers (`to` the r/m).
pub(crate) fn rr(op: u8, from: u8, to: u8) -> [u8; 3] {
    [0x48, op, 0xc0 | from << 3 | to]
}

/// `op r64, [base + disp8]` (`base` not the stack pointer nor rbp).
pub(crate) fn rm(op: u8, reg: u8, base: u8, disp: u8) -> Vec<u8> {
    if disp == 0 {
        vec![0x48, op, reg << 3 | base]
    } else {
        vec![0x48, op, 0x40 | reg << 3 | base, disp]
    }
}

/// `shl` (4) or `shr` (5) of a register by `n`.
pub(crate) fn shift(kind: u8, reg: u8, n: u8) -> [u8; 4] {
    [0x48, 0xc1, 0xc0 | kind << 3 | reg, n]
}

pub(crate) const SHL: u8 = 4;
pub(crate) const SHR: u8 = 5;
pub(crate) const MOV: u8 = 0x89;
pub(crate) const MOV_LOAD: u8 = 0x8b;
pub(crate) const ADD: u8 = 0x01;
pub(crate) const ADD_LOAD: u8 = 0x03;
pub(crate) const SUB_LOAD: u8 = 0x2b;
pub(crate) const CMP_LOAD: u8 = 0x3b;
pub(crate) const XOR: u8 = 0x31;
pub(crate) const TEST: u8 = 0x85;

/// The cells' fields ([`CELLS_LEN`]).
pub(crate) const BASE: u8 = 0;
pub(crate) const DELTAS: u8 = 16;
pub(crate) const SLOTS: u8 = 24;
pub(crate) const BLOCKS: u8 = 32;
pub(crate) const TOLD: u8 = 40;
pub(crate) const ANY: u8 = 48;
