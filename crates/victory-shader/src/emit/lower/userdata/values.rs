use super::super::*;

impl<'a> Lower<'a> {
pub(crate) fn i32_of(&mut self, v: Value) -> Result<V, Why> {
    match self.get(v)? {
        Val::I32(x) => Ok(x),
        Val::Bit(x) => Ok(self.s.m.cast(self.cur, Cast::ZExt, x, self.s.t.i32)),
        Val::Missing(w) => Err(w),
    }
}

/// The register a 16-bit write leaves one half of. A register the
/// host has no value for keeps zeros: the 2026 compiler writes a vertex
/// program's f16 results into v2 (the primitive id, which a host vertex
/// shader lacks) and masks the kept half off (`v_fma_mixlo_f16`, then
/// `v_and_b32 0xffff`; "16-bit varyings and front face" in `diff_tests`).
pub(crate) fn kept_half(&mut self, v: Value) -> Result<V, Why> {
    if let Some(Val::Missing(_)) = self.vals.get(&v) {
        return Ok(self.s.m.i32(0));
    }
    self.i32_of(v)
}

/// A user-data dword: a root parameter's value.
pub(crate) fn user(&mut self, param: usize, dword: u32) -> Val {
    let rp = self.x.native.layout[param];
    match rp.root {
        RootType::ResourceHeap | RootType::SamplerHeap => return Val::I32(self.s.m.i32(0)),
        RootType::Constants | RootType::Table => {}
        _ => return Val::Missing("a root descriptor"),
    }
    let index = u32::from(rp.user_data) + dword - self.user_first();
    self.user_reads.insert(
        index,
        UserData {
            index,
            slot: rp.slot,
            root: rp.root,
            dword,
        },
    );
    Val::I32(self.user_at(index))
}

/// The user-data index that is dword 0 of the host's user data: 0, or
/// 16 for a program with a spilled user-data table, whose parameters
/// all sit at 16 and above. (The host's root signature has 64 dwords:
/// a builder stage with constants up to index 45, eight root views,
/// their biases and the memory directory would not fit with 16 dwords
/// nothing reads in front.)
pub(crate) fn user_first(&self) -> u32 {
    if crate::spill::is_spilled(self.x.native) {
        16
    } else {
        0
    }
}

/// A user-data dword no register of the console's holds: one the host
/// computes when it binds (`root` says what, an `Other` code of
/// `shader.rs`), placed after the layout's own dwords.
pub(crate) fn host_word(&mut self, root: RootType, slot: u8, dword: u32) -> V {
    let known = self
        .user_reads
        .values()
        .find(|u| u.root == root && u.slot == slot && u.dword == dword)
        .map(|u| u.index);
    let index = match known {
        Some(index) => index,
        None => {
            let first = self.user_first();
            let layout = &self.x.native.layout;
            let mut index = layout
                .iter()
                .map(|e| u32::from(e.user_data) + e.sgprs)
                .max()
                .unwrap_or(0)
                .saturating_sub(first);
            while self.user_reads.contains_key(&index) {
                index += 1;
            }
            self.user_reads.insert(
                index,
                UserData {
                    index,
                    slot,
                    root,
                    dword,
                },
            );
            index
        }
    };
    self.user_at(index)
}

/// User-data dword `index`, loaded in the entry block.
pub(crate) fn user_at(&mut self, index: u32) -> V {
    self.s.user_data = self.s.user_data.max(index + 1);
    let h = match self.user_data {
        Some(h) => h,
        None => {
            let h = self.s.user_data_handle();
            self.user_data = Some(h);
            h
        }
    };
    let entry = self.s.entry;
    let row = self.s.m.i32(index / 4);
    let r = self.s.op(
        entry,
        "cbufferLoadLegacy.i32",
        Attr::ReadOnly,
        self.s.t.cbuf_ret,
        59,
        &[h, row],
    );
    self.s.m.extract(entry, r, index % 4)
}

/// Whether some instruction reads `v` as a number (or may, through a
/// join), rather than in a descriptor operand.
pub(crate) fn read_as_number(&self, v: Value) -> bool {
    let numbers = self.numbers.get_or_init(|| {
        let mut read = HashSet::new();
        for b in &self.x.p.blocks {
            read.extend(b.phis.iter().flat_map(|p| p.args.iter().copied()));
            for i in &b.insts {
                if matches!(i.fields, Fields::Sop { .. } | Fields::Valu(_)) {
                    read.extend(i.reads.iter().map(|r| r.1));
                }
            }
        }
        read
    });
    numbers.contains(&v)
}

/// Whether some instruction computes with `v` (scalar or vector
/// arithmetic), rather than only naming it in a descriptor operand,
/// moving it (at most `depth` moves are followed) or comparing it: a
/// waterfall loop keeps a descriptor's dwords per lane, reads the first
/// lane's back and compares the lanes' with them.
pub(crate) fn computed_with(&self, v: Value, depth: u32) -> bool {
    // Indexed: a scan of the whole program per call, again for each move it follows,
    // took 39f0e9aeb156a61c (13890 blocks, 2453 descriptor loads) 25-45 s.
    let readers = self.readers.get_or_init(|| {
        let mut readers: HashMap<Value, Vec<&'a Inst>> = HashMap::new();
        for i in self.x.p.blocks.iter().flat_map(|b| &b.insts) {
            for r in &i.reads {
                let at = readers.entry(r.1).or_default();
                if !at.last().is_some_and(|&l| std::ptr::eq(l, i)) {
                    at.push(i);
                }
            }
        }
        readers
    });
    readers.get(&v).into_iter().flatten().any(|i| {
        let name = i.name();
        let moves = matches!(
            name,
            "s_mov_b32"
                | "s_mov_b64"
                | "v_mov_b32"
                | "v_readfirstlane_b32"
                | "v_readlane_b32"
                | "v_writelane_b32"
                | "v_cndmask_b32"
        );
        match &i.fields {
            Fields::Sop { .. } | Fields::Valu(_) if moves => {
                depth > 0 && i.writes.iter().any(|w| self.computed_with(w.1, depth - 1))
            }
            Fields::Sop { .. } | Fields::Valu(_) => {
                !(name.starts_with("v_cmp") || name.starts_with("s_cmp"))
            }
            _ => false,
        }
    })
}

/// Whether the image `src` names is one of 32-bit integers (one channel):
/// the program has an integer atomic on the same table entry, which
/// takes no other view.
pub(crate) fn is_counter(&self, src: &Source) -> bool {
    let Some(this) = self.entry(src) else {
        return false;
    };
    self.x.res.descriptors.iter().any(|d| {
        let i = &self.x.p.blocks[d.site.0].insts[d.site.1];
        d.role == Role::Resource
            && matches!(i.fields, Fields::Image { dmask: 1, .. })
            && matches!(
                i.name(),
                "image_atomic_add"
                    | "image_atomic_sub"
                    | "image_atomic_and"
                    | "image_atomic_or"
                    | "image_atomic_xor"
                    | "image_atomic_smin"
                    | "image_atomic_smax"
                    | "image_atomic_umin"
                    | "image_atomic_umax"
            )
            && self.entry(&d.source) == Some(this)
    })
}

/// Which table entry `src` is loaded from: its root parameter and byte.
pub(crate) fn entry(&self, src: &Source) -> Option<(usize, u32)> {
    let Source::Loaded { load, first } = src else {
        return None;
    };
    let a = self.scalar.get(load).filter(|a| a.dynamic.is_none())?;
    Some((a.param, a.offset + 4 * u32::from(*first)))
}

/// See [`Lower::coherent`].
pub(crate) fn find_coherent(&mut self) {
    let found: Vec<_> = self
        .x
        .res
        .descriptors
        .iter()
        .filter(|d| {
            let i = &self.x.p.blocks[d.site.0].insts[d.site.1];
            matches!(&i.fields, Fields::Buffer { cache, .. } if cache.glc)
                && i.name().starts_with("buffer_load_dword")
                && self.used_kind(&d.source).is_some_and(|u| u.kind == ResourceType::Uav)
        })
        .filter_map(|d| self.entry(&d.source))
        .collect();
    self.coherent.extend(found);
}

/// `lo`, `hi` plus the instruction's byte offset `off`, with the carry.
pub(crate) fn address_plus(&mut self, lo: V, hi: V, off: i32) -> (V, V) {
    if off == 0 {
        return (lo, hi);
    }
    let c = self.cur;
    let i32t = self.s.t.i32;
    let k = self.s.m.i32(off as u32);
    let sum = self.s.m.bin(c, Bin::Add, lo, k);
    // Up: a carry when the sum wrapped below `lo`. Down: a borrow when
    // it wrapped above.
    let wrapped = self
        .s
        .m
        .cmp(c, if off > 0 { pred::IULT } else { pred::IUGT }, sum, lo);
    let one = self.s.m.cast(c, Cast::ZExt, wrapped, i32t);
    let hi = self.s.m.bin(c, if off > 0 { Bin::Add } else { Bin::Sub }, hi, one);
    (sum, hi)
}
}
