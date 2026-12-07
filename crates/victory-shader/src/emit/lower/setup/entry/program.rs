use super::*;

impl<'a> Lower<'a> {
/// The dword of the program's code at byte `byte` (a constant table
/// the compiler appends to the code), as an internal constant array.
// shortcut: an index outside the table reads its last dword (the
// console would read whatever memory follows the code).
pub(crate) fn code_dword(&mut self, byte: V) -> Result<V, Why> {
    let (g, base, len) = match self.code_table {
        Some(t) => t,
        None => {
            let addresses: Vec<&Address> = self
                .x
                .res
                .scalar
                .iter()
                .map(|s| &s.1)
                .chain(self.x.res.descriptors.iter().flat_map(|d| {
                    d.source.leaves().into_iter().filter_map(|l| match l {
                        Source::Built { address, .. } => Some(address),
                        _ => None,
                    })
                }))
                .filter(|a| a.param == CODE)
                .collect();
            let lowest = addresses.iter().map(|a| a.offset & !3).min().ok_or("a code table")?;
            // (A computed index below the start wraps in the unsigned
            // compare below and reads the last dword, like one past the end.)
            let first = if code_table_after() { code_table_start(self.x.p, &addresses, lowest) } else { lowest };
            let code = &self.x.native.code;
            let words: Vec<u32> = code
                .get(first as usize..)
                .ok_or("a code table past the code")?
                .chunks(4)
                .map(|c| {
                    let mut w = [0u8; 4];
                    w[..c.len()].copy_from_slice(c);
                    u32::from_le_bytes(w)
                })
                .collect();
            if words.is_empty() {
                return Err("a code table past the code");
            }
            let elems: Vec<V> = words.iter().map(|&w| self.s.m.i32(w)).collect();
            let arr = self.s.m.array(words.len() as u32, self.s.t.i32);
            let init = self.s.m.aggregate(arr, &elems);
            let g = self.s.m.constant_global("code", init);
            let t = (g, first, words.len() as u32);
            self.code_table = Some(t);
            t
        }
    };
    let c = self.cur;
    let k = self.s.m.i32(base);
    let rel = self.s.m.bin(c, Bin::Sub, byte, k);
    let two = self.s.m.i32(2);
    let index = self.s.m.bin(c, Bin::LShr, rel, two);
    let last = self.s.m.i32(len - 1);
    let over = self.s.m.cmp(c, pred::IUGT, index, last);
    let index = self.s.m.select(c, over, last, index);
    let at = self.s.m.element(c, g, index);
    Ok(self.s.m.load(c, at))
}

/// A global memory load (`global_load_*`): from the program's constant
/// table, or from a root SRV at the address the title sets.
pub(crate) fn flat(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
    let Fields::Flat { dst, .. } = &inst.fields else {
        unreachable!()
    };
    self.root_copy = None;
    let name = inst.name();
    if self.scalar.get(&(b, i)).is_some_and(|a| a.param == MEMORY) {
        return self.memory_flat(inst, b, i);
    }
    let rest = name
        .strip_prefix("global_load_")
        .ok_or("a global memory write")?;
    let (n, sub) = match rest {
        "dword" => (1, None),
        "dwordx2" => (2, None),
        "dwordx3" => (3, None),
        "dwordx4" => (4, None),
        "ubyte" => (1, Some((8, false))),
        "sbyte" => (1, Some((8, true))),
        "ushort" => (1, Some((16, false))),
        "sshort" => (1, Some((16, true))),
        _ => return Err(name),
    };
    let a = *self
        .scalar
        .get(&(b, i))
        .ok_or("an untracked global address")?;
    let guard = self.effect_guard(b, i)?;
    let Some(Operand::Vector { reg, .. }) = *dst else {
        return Err("a global load result");
    };
    let c = self.cur;
    let mut off = self.s.m.i32(a.offset);
    for d in [a.dynamic, a.dynamic2].into_iter().flatten() {
        let d = self.i32_of(d)?;
        off = self.s.m.bin(c, Bin::Add, off, d);
    }
    let h = if a.param == CODE {
        None
    } else {
        let src = Source::Built {
            address: a,
            bits: 0,
            words: [0, 0],
        };
        if let Some(bias) = self.root_bias(a.param) {
            off = self.s.m.bin(c, Bin::Add, off, bias);
        }
        match self.root_memory(&src, off, guard, false, None) {
            Some((h, byte)) => {
                off = byte;
                Some(h)
            }
            None => Some(self.handle((b, i), &src, false, (11, 0))?),
        }
    };
    let c = self.cur;
    let dword = |l: &mut Self, byte: V| -> Result<V, Why> {
        match h {
            None => l.code_dword(byte),
            Some(h) => {
                let c = l.cur;
                let (u, mask, al) = (l.s.m.undef(l.s.t.i32), l.s.m.i8(1), l.s.m.i32(4));
                let r = l.s.op(
                    c,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    l.s.t.res_ret,
                    139,
                    &[h, byte, u, mask, al],
                );
                let x = l.s.m.extract(c, r, 0);
                Ok(l.as_int(x))
            }
        }
    };
    for k in 0..n {
        let x = match sub {
            None => {
                let four = self.s.m.i32(4 * k);
                let at = self.s.m.bin(c, Bin::Add, off, four);
                dword(self, at)?
            }
            Some((width, signed)) => {
                // shortcut: the field is taken not to cross a dword.
                let (not3, three) = (self.s.m.i32(!3), self.s.m.i32(3));
                let at = self.s.m.bin(c, Bin::And, off, not3);
                let w = dword(self, at)?;
                let byte = self.s.m.bin(c, Bin::And, off, three);
                let sh = self.s.m.bin(c, Bin::Shl, byte, three);
                let x = self.s.m.bin(c, Bin::LShr, w, sh);
                let left = self.s.m.i32(32 - width);
                let x = self.s.m.bin(c, Bin::Shl, x, left);
                self.s
                    .m
                    .bin(c, if signed { Bin::AShr } else { Bin::LShr }, x, left)
            }
        };
        self.write(inst, Reg::V(reg + k as u16), x, guard);
    }
    Ok(())
}

/// Finds the whole-wave sections and the values they leave.
pub(crate) fn find_sections(&mut self) {
    let p = self.x.p;
    let mut inside: HashMap<Value, (usize, usize, usize)> = HashMap::new();
    for b in 0..p.blocks.len() {
        let found = super::super::super::wave::sections(p, b);
        for (&start, sec) in &found {
            for i in start + 1..sec.end {
                for &(_, w) in &p.blocks[b].insts[i].writes {
                    inside.insert(w, (b, start, sec.end));
                }
            }
        }
        if !found.is_empty() {
            self.sections.insert(b, found);
        }
    }
    if inside.is_empty() {
        return;
    }
    for (b, block) in p.blocks.iter().enumerate() {
        for phi in &block.phis {
            self.section_out
                .extend(phi.args.iter().filter(|a| inside.contains_key(a)));
        }
        for (i, inst) in block.insts.iter().enumerate() {
            for &(_, r) in &inst.reads {
                if let Some(&(sb, start, end)) = inside.get(&r)
                    && !(sb == b && i > start && i < end)
                {
                    self.section_out.insert(r);
                }
            }
        }
    }
}

/// An instruction inside a whole-wave section: the values that leave
/// the section are made from what the simulation found them to be.
pub(crate) fn section_inst(&mut self, b: usize, i: usize, start: usize) {
    const UNKNOWN: Why = "a whole-wave section step the simulation does not follow";
    let inst = &self.x.p.blocks[b].insts[i];
    for &(_, w) in &inst.writes {
        let val = if self.section_out.contains(&w) {
            let shape = self.sections[&b][&start].shapes.get(&w).copied();
            let own = self.own_bits.totals.contains(&w);
            match shape.ok_or(UNKNOWN).and_then(|sh| self.shape(sh, own)) {
                Ok(x) => Val::I32(x),
                Err(why) => Val::Missing(why),
            }
        } else {
            Val::Missing(UNKNOWN)
        };
        self.vals.insert(w, val);
    }
}

pub(crate) fn exported_out(&self, b: usize) -> bool {
    self.exported[b] || self.has_done_export(b)
}

pub(crate) fn has_done_export(&self, b: usize) -> bool {
    (0..self.x.p.blocks[b].insts.len())
        .any(|i| self.exports.get(&(b, i)).is_some_and(|e| e.done))
}
}
