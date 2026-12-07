use super::*;

impl<'a> Lower<'a> {
pub(super) fn i32_of(&mut self, v: Value) -> Result<V, Why> {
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
pub(super) fn kept_half(&mut self, v: Value) -> Result<V, Why> {
    if let Some(Val::Missing(_)) = self.vals.get(&v) {
        return Ok(self.s.m.i32(0));
    }
    self.i32_of(v)
}

/// A user-data dword: a root parameter's value.
pub(super) fn user(&mut self, param: usize, dword: u32) -> Val {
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
pub(super) fn user_first(&self) -> u32 {
    if crate::spill::is_spilled(self.x.native) {
        16
    } else {
        0
    }
}

/// A user-data dword no register of the console's holds: one the host
/// computes when it binds (`root` says what, an `Other` code of
/// `shader.rs`), placed after the layout's own dwords.
pub(super) fn host_word(&mut self, root: RootType, slot: u8, dword: u32) -> V {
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
pub(super) fn user_at(&mut self, index: u32) -> V {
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
pub(super) fn read_as_number(&self, v: Value) -> bool {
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
pub(super) fn computed_with(&self, v: Value, depth: u32) -> bool {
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
pub(super) fn is_counter(&self, src: &Source) -> bool {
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
pub(super) fn entry(&self, src: &Source) -> Option<(usize, u32)> {
    let Source::Loaded { load, first } = src else {
        return None;
    };
    let a = self.scalar.get(load).filter(|a| a.dynamic.is_none())?;
    Some((a.param, a.offset + 4 * u32::from(*first)))
}

/// See [`Lower::coherent`].
pub(super) fn find_coherent(&mut self) {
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
pub(super) fn address_plus(&mut self, lo: V, hi: V, off: i32) -> (V, V) {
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

/// Title memory at the 40-bit address `lo`, `hi` (`shader.rs`
/// `SLOT_MEMORY`): the handle of the raw view of the host copy holding
/// it and the byte in that view. A page without a copy reads zeros
/// (and drops writes) through the null view at the first slot, and its
/// number is left for the host, for lanes that run (`guard`). Goes on in
/// another block.
/// With `store`, a page that is not to be written ([`super::shader::MEMORY_READ_ONLY`])
/// is the null view.
pub(super) fn memory(&mut self, lo: V, hi: V, guard: Option<V>, store: bool) -> (V, V) {
    let page = self.memory_page(lo, hi);
    let (slot, start, there) = self.memory_entry(page, guard, store);
    self.page_there = Some(there);
    self.memory_view(slot, start, lo)
}

/// The number of the 64 KiB page of the address `lo`, `hi`: its entry in
/// the directory.
pub(super) fn memory_page(&mut self, lo: V, hi: V) -> V {
    use super::shader::MEMORY_PAGES;
    let c = self.cur;
    let i32t = self.s.t.i32;
    let k = |l: &mut Self, v: u32| l.s.m.i32(v);
    let (k16, k8) = (k(self, 16), k(self, 0xFF));
    let low = self.s.m.bin(c, Bin::LShr, lo, k16);
    let high = self.s.m.bin(c, Bin::And, hi, k8);
    let high = self.s.m.bin(c, Bin::Shl, high, k16);
    let page = self.s.m.bin(c, Bin::Or, low, high);
    // Inside the directory whatever the address (lanes that do not run
    // compute one too); its last entry is never filled.
    let last = k(self, MEMORY_PAGES - 1);
    let page = self
        .s
        .op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[page, last]);
    self.s.m.tag(page, Tag::Clamp);
    page
}

/// The look in the directory for `page` ([`Lower::memory_page`]): the heap
/// slot of the view of the copy that holds it (the null view's without a
/// copy, and with `store` for a page that is not to be written), the
/// page's first byte in that view, and whether there is a copy. Leaves
/// the number of a page without one for the host, for lanes that run
/// (`guard`). Goes on in another block.
pub(super) fn memory_entry(&mut self, page: V, guard: Option<V>, store: bool) -> (V, V, V) {
    use super::shader::{MEMORY_FAULTS, MEMORY_READ_ONLY, SLOT_FAULTS, SLOT_MEMORY, USER_MEMORY_BASE};
    let c = self.cur;
    let (i32t, res) = (self.s.t.i32, self.s.t.res_ret);
    let k = |l: &mut Self, v: u32| l.s.m.i32(v);
    let k3 = k(self, 3);
    let at = self.s.m.bin(c, Bin::Shl, page, k3);
    let directory = self.s.root_srv_handle(SLOT_MEMORY);
    let (iu, both, align) = (self.s.m.undef(i32t), self.s.m.i8(3), k(self, 4));
    let entry = self.s.op(
        c,
        "rawBufferLoad.f32",
        Attr::ReadOnly,
        res,
        139,
        &[directory, at, iu, both, align],
    );
    let (copy, start) = (self.s.m.extract(c, entry, 0), self.s.m.extract(c, entry, 1));
    let (number, start) = (self.as_int(copy), self.as_int(start));
    let mask = k(self, !MEMORY_READ_ONLY);
    let copy = self.s.m.bin(c, Bin::And, number, mask);
    // A page without a copy: its number, at a place by the number. In a
    // branch: the notes lie in the PC's memory, and a store there with
    // every node of every ray would be most of what a trace does.
    let zero = k(self, 0);
    let mut missing = self.s.m.cmp(c, pred::EQ, copy, zero);
    if let Some(g) = guard {
        missing = self.s.m.bin(c, Bin::And, missing, g);
    }
    let places = k(self, MEMORY_FAULTS - 1);
    let faults = self.s.root_uav_handle(SLOT_FAULTS);
    let noting = self.begin_guarded(Some(missing));
    let c = self.cur;
    let place = self.s.m.bin(c, Bin::URem, page, places);
    let one = k(self, 1);
    let place = self.s.m.bin(c, Bin::Add, place, one);
    let k2 = k(self, 2);
    let place = self.s.m.bin(c, Bin::Shl, place, k2);
    let void = self.s.t.void;
    let mask = self.s.m.i8(1);
    self.s.op(
        c,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        void,
        140,
        &[faults, place, iu, page, iu, iu, iu, mask, align],
    );
    self.end_guarded(noting, &[]);
    let c = self.cur;
    let there = self.s.m.cmp(c, pred::NE, copy, zero);
    let copy = if store {
        let closed = self.s.m.cmp(c, pred::SLT, number, zero);
        self.s.m.select(c, closed, zero, copy)
    } else {
        copy
    };
    let base = self.host_word(RootType::Other(USER_MEMORY_BASE), 0, 0);
    let slot = self.s.m.bin(c, Bin::Add, base, copy);
    (slot, start, there)
}

/// `byte` with its two low bits cleared, as the console's dword
/// accesses ignore them (RDNA2 ISA 7: "The two LSBs of V#.base and of the
/// final address are ignored to force Dword alignment"; 8.1.7 for buffer
/// loads and stores in DWORD alignment mode). A constant is folded.
pub(super) fn align4(&mut self, byte: V) -> V {
    if let Some(k) = self.s.m.int_value(byte) {
        return if k & 3 == 0 { byte } else { self.s.m.i32(k as u32 & !3) };
    }
    let mask = self.s.m.i32(!3);
    self.s.m.bin(self.cur, Bin::And, byte, mask)
}

/// The raw view at heap slot `slot` and the byte in it of the address
/// whose low dword is `lo`, for a page that begins at byte `start` there
/// ([`Lower::memory_entry`]).
pub(super) fn memory_view(&mut self, slot: V, start: V, lo: V) -> (V, V) {
    let c = self.cur;
    // The builder's threads read what others of the dispatch wrote (a
    // refit climbs from children to parents): globally coherent.
    let coherent = if crate::spill::is_spilled(self.x.native) { 0x4000 } else { 0 };
    let h = self.s.heap_handle(c, slot, false, true, (11 | 0x1000 | coherent, 0));
    let k64k = self.s.m.i32(0xFFFF);
    let within = self.s.m.bin(c, Bin::And, lo, k64k);
    let byte = self.s.m.bin(c, Bin::Add, start, within);
    (h, byte)
}

/// Whether this program's loads by address share their looks in the
/// directory ([`Lower::memory_near`]): the programs that walk the
/// title's structures. Not the structure builder's (they also store, and
/// are not what a frame's time goes to), and not with
/// `VICTORY_MEMORY_NEAR=0`.
pub(super) fn memory_shares(&self) -> bool {
    super::memory_near() && !crate::spill::is_spilled(self.x.native)
}

/// [`Lower::memory`] for a read of a program that walks the title's
/// structures; `base` is what names the address before the
/// instruction's offset (its address registers' values).
///
/// A read of the page an earlier read looked up takes that look's copy
/// and start: no load from the directory, no test for a missing page.
///
/// This form gives a view's handle, for the node test's own loads; it
/// saves the look but picks the view anew (a handle cannot be joined).
/// [`Lower::memory_near_words`] reads through the earlier look's view.
pub(super) fn memory_near(&mut self, lo: V, hi: V, base: (V, V), guard: Option<V>) -> (V, V) {
    if !self.memory_shares() {
        return self.memory(lo, hi, guard, false);
    }
    let page = self.memory_page(lo, hi);
    let (slot, start, there) = match self.look_before(base) {
        None => self.memory_entry(page, guard, false),
        Some(earlier) => {
            let look = self.looks[earlier];
            let head = self.cur;
            let same = self.s.m.cmp(head, pred::EQ, page, look.page);
            let near = self.s.m.bin(head, Bin::And, same, look.there);
            let (far, join) = (self.s.m.new_block(), self.s.m.new_block());
            self.s.m.terminate(head, Term::CondBr(near, join, far));
            self.cur = far;
            let (slot, start, there) = self.memory_entry(page, guard, false);
            let far_end = self.cur;
            self.s.m.terminate(far_end, Term::Br(join));
            self.cur = join;
            self.memory_joined(join, (head, look.slot, look.start, look.there), (far_end, slot, start, there))
        }
    };
    self.page_there = Some(there);
    let (view, byte) = self.memory_view(slot, start, lo);
    self.looks.push(Look {
        ir: self.cur_ir,
        base,
        page,
        slot,
        start,
        there,
        home: self.cur,
        view: Some(view),
    });
    (view, byte)
}

/// The slot, the start and "there is a copy" of a look at `join`, from
/// the earlier look's (coming from block `near.0`) and this read's own
/// (from `far.0`).
pub(super) fn memory_joined(&mut self, join: usize, near: (usize, V, V, V), far: (usize, V, V, V)) -> (V, V, V) {
    let (i32t, i1t) = (self.s.t.i32, self.s.t.i1);
    let mut joined = |ty, a: V, b: V| {
        let phi = self.s.m.phi(join, ty);
        self.s.m.set_phi(phi, vec![(a, near.0), (b, far.0)]);
        phi
    };
    (joined(i32t, near.1, far.1), joined(i32t, near.2, far.2), joined(i1t, near.3, far.3))
}

/// `n` dwords at `byte` of the raw view `h`, read by one call.
pub(super) fn memory_words(&mut self, h: V, byte: V, n: u8) -> Vec<V> {
    let c = self.cur;
    let (iu, align) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
    let mask = self.s.m.i8((1u8 << n) - 1);
    let r = self.s.op(
        c,
        "rawBufferLoad.f32",
        Attr::ReadOnly,
        self.s.t.res_ret,
        139,
        &[h, byte, iu, mask, align],
    );
    (0..n)
        .map(|k| {
            let x = self.s.m.extract(c, r, u32::from(k));
            self.as_int(x)
        })
        .collect()
}

/// The `n` dwords at the address `lo`, `hi` of title memory, for a
/// program that walks ([`Lower::memory_shares`]); see
/// [`Lower::memory_near`].
pub(super) fn memory_near_words(&mut self, lo: V, hi: V, base: (V, V), guard: Option<V>, n: u8) -> Vec<V> {
    let page = self.memory_page(lo, hi);
    let Some(earlier) = self.look_before(base) else {
        let (slot, start, there) = self.memory_entry(page, guard, false);
        self.page_there = Some(there);
        let (view, byte) = self.memory_view(slot, start, lo);
        self.looks.push(Look {
            ir: self.cur_ir,
            base,
            page,
            slot,
            start,
            there,
            home: self.cur,
            view: Some(view),
        });
        return self.memory_words(view, byte, n);
    };
    let look = self.looks[earlier];
    let head = self.cur;
    let same = self.s.m.cmp(head, pred::EQ, page, look.page);
    let near = self.s.m.bin(head, Bin::And, same, look.there);
    let (short, far, join) = (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
    self.s.m.terminate(head, Term::CondBr(near, short, far));
    // The earlier look's page: its view, the same start.
    self.cur = short;
    let view = match look.view {
        Some(view) => view,
        None if look.base == base => {
            let view = self.memory_handle(look.home, look.slot);
            self.looks[earlier].view = Some(view);
            view
        }
        None => self.memory_handle(short, look.slot),
    };
    let k64k = self.s.m.i32(0xFFFF);
    let within = self.s.m.bin(short, Bin::And, lo, k64k);
    let byte = self.s.m.bin(short, Bin::Add, look.start, within);
    let near_words = self.memory_words(view, byte, n);
    self.s.m.terminate(short, Term::Br(join));
    // Another page: a look of its own.
    self.cur = far;
    let (slot, start, there) = self.memory_entry(page, guard, false);
    let (view, byte) = self.memory_view(slot, start, lo);
    let far_words = self.memory_words(view, byte, n);
    let far_end = self.cur;
    self.s.m.terminate(far_end, Term::Br(join));
    self.cur = join;
    let i32t = self.s.t.i32;
    let words = near_words
        .iter()
        .zip(&far_words)
        .map(|(&a, &b)| {
            let phi = self.s.m.phi(join, i32t);
            self.s.m.set_phi(phi, vec![(a, short), (b, far_end)]);
            phi
        })
        .collect();
    let (slot, start, there) =
        self.memory_joined(join, (short, look.slot, look.start, look.there), (far_end, slot, start, there));
    self.page_there = Some(there);
    self.looks.push(Look {
        ir: self.cur_ir,
        base,
        page,
        slot,
        start,
        there,
        home: join,
        view: None,
    });
    words
}

/// The handle of the raw view of title memory at heap slot `slot`, made
/// in `block`.
pub(super) fn memory_handle(&mut self, block: usize, slot: V) -> V {
    let coherent = if crate::spill::is_spilled(self.x.native) { 0x4000 } else { 0 };
    self.s.heap_handle(block, slot, false, true, (11 | 0x1000 | coherent, 0))
}

/// The earlier look (its place in `looks`) a read from `base` in the
/// block being lowered may take its page from ([`Lower::memory_near`]):
/// the first one from the same address registers (a record's dwords: its
/// view serves them all), else the latest.
pub(super) fn look_before(&mut self, base: (V, V)) -> Option<usize> {
    if self.looks.is_empty() {
        return None;
    }
    if self.idom.is_none() {
        let p = self.x.p;
        let order = crate::ir::reverse_postorder(&p.blocks);
        self.idom = Some(crate::ir::idoms(&p.blocks, &order, &self.rpo));
    }
    let idom = self.idom.as_ref().expect("made above");
    // This block and those that dominate it, up to the header of the
    // innermost loop around it: a look from before the loop is of
    // another node.
    let mut above = vec![self.cur_ir];
    let mut d = self.cur_ir;
    while !self.counters.contains_key(&d) && idom[d] != d && idom[d] != usize::MAX {
        d = idom[d];
        above.push(d);
    }
    let known = |l: &Look| above.contains(&l.ir);
    self.looks
        .iter()
        .position(|l| known(l) && l.base == base)
        .or_else(|| self.looks.iter().rposition(known))
}

/// The title address in the root view `src` is built around, in a program
/// with a spilled user-data table (`shader.rs` `USER_ROOT_ADDRESS`).
pub(super) fn root_address(&mut self, src: &Source) -> Option<(V, V)> {
    use super::shader::USER_ROOT_ADDRESS;
    let Source::Built { address, .. } = src else {
        return None;
    };
    let rp = *self.x.native.layout.get(address.param)?;
    if rp.root != RootType::Descriptor || !crate::spill::is_spilled(self.x.native) {
        return None;
    }
    let used = self.x.native.used.iter().find(|u| u.user_data == rp.user_data)?;
    if !matches!(used.kind, ResourceType::Srv | ResourceType::Uav) {
        return None;
    }
    let lo = self.host_word(RootType::Other(USER_ROOT_ADDRESS), rp.slot, 0);
    let hi = self.host_word(RootType::Other(USER_ROOT_ADDRESS + 1), rp.slot, 0);
    Some((lo, hi))
}

/// For an access through such a root view: the raw view of the host copy
/// and the byte in it of the view's byte `off` (signed: an offset below
/// the address stays below it). [`Lower::handle`] gives the same view for
/// the rest of the instruction. None for any other source. Goes on in
/// another block. Lanes where `inside` is false touch nothing: their
/// loads read zeros and their stores are dropped, as the console's
/// range check does.
/// shortcut: an access of several dwords is taken not to cross the end
/// of a host copy (the builder's records lie on their size).
pub(super) fn root_memory(
    &mut self,
    src: &Source,
    off: V,
    guard: Option<V>,
    store: bool,
    inside: Option<V>,
) -> Option<(V, V)> {
    let (lo, hi) = self.root_address(src)?;
    let c = self.cur;
    let i32t = self.s.t.i32;
    let sum = self.s.m.bin(c, Bin::Add, lo, off);
    let wrapped = self.s.m.cmp(c, pred::IULT, sum, lo);
    let carry = self.s.m.cast(c, Cast::ZExt, wrapped, i32t);
    let k31 = self.s.m.i32(31);
    let sign = self.s.m.bin(c, Bin::AShr, off, k31);
    let hi = self.s.m.bin(c, Bin::Add, hi, carry);
    let mut hi = self.s.m.bin(c, Bin::Add, hi, sign);
    let mut sum = sum;
    let mut guard = guard;
    if let Some(inside) = inside {
        // Address 0 is a page without a copy: it reads zeros and drops
        // writes, and no shader fault is noted for it.
        let zero = self.s.m.i32(0);
        sum = self.s.m.select(c, inside, sum, zero);
        hi = self.s.m.select(c, inside, hi, zero);
        guard = Some(match guard {
            Some(g) => self.s.m.bin(c, Bin::And, g, inside),
            None => inside,
        });
    }
    if super::builder_bounds() {
        // No structure is near 64 MiB (the greatest seen has 14). One
        // whose memory was written over says it has gigabytes, and the
        // builder's copy of it went through all other structures' memory
        // after it and, past 2 GiB, before it. Nothing is there instead.
        let (below, all, zero) = (self.s.m.i32(16 << 20), self.s.m.i32(80 << 20), self.s.m.i32(0));
        let at = self.s.m.bin(c, Bin::Add, off, below);
        let near = self.s.m.cmp(c, pred::IULT, at, all);
        sum = self.s.m.select(c, near, sum, zero);
        hi = self.s.m.select(c, near, hi, zero);
    }
    let (h, byte) = self.memory(sum, hi, guard, store);
    self.root_copy = Some(h);
    Some((h, byte))
}

/// `global_load_*`, `global_store_*` and `global_atomic_*` on title
/// memory by address (`resource::MEMORY`): the address is the VGPR
/// pair, each lane its own.
pub(super) fn memory_flat(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
    let Fields::Flat {
        dst,
        addr,
        data,
        saddr,
        offset,
        lds,
        cache,
    } = &inst.fields
    else {
        unreachable!()
    };
    if *lds || !matches!(saddr, None | Some(Operand::Scalar { code: NULL, .. })) {
        return Err("a global address with a scalar base");
    }
    let Some(Operand::Vector { reg: areg, .. }) = *addr else {
        return Err("a global address not in VGPRs");
    };
    let word = |l: &mut Self, k: u8| -> Result<V, Why> {
        let v = inst.read(Reg::V(areg + u16::from(k))).ok_or("a global address")?;
        l.i32_of(v)
    };
    let base = (word(self, 0)?, word(self, 1)?);
    let (lo, hi) = self.address_plus(base.0, base.1, i32::from(*offset));
    let guard = self.effect_guard(b, i)?;
    let (i32t, res, void) = (self.s.t.i32, self.s.t.res_ret, self.s.t.void);
    let iu = self.s.m.undef(i32t);
    let align = self.s.m.i32(4);
    let name = inst.name();
    let count = |rest: &str| match rest {
        "dword" => Ok(1u8),
        "dwordx2" => Ok(2),
        "dwordx3" => Ok(3),
        "dwordx4" => Ok(4),
        _ => Err(name),
    };
    if let Some(rest) = name.strip_prefix("global_load_") {
        let n = count(rest)?;
        let Some(Operand::Vector { reg, .. }) = *dst else {
            return Err("a global load result");
        };
        if self.memory_shares() {
            let words = self.memory_near_words(lo, hi, base, guard, n);
            for (k, x) in words.into_iter().enumerate() {
                self.write(inst, Reg::V(reg + k as u16), x, guard);
            }
            return Ok(());
        }
        let (h, byte) = self.memory(lo, hi, guard, false);
        let c = self.cur;
        let mask = self.s.m.i8((1u8 << n) - 1);
        let r = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            res,
            139,
            &[h, byte, iu, mask, align],
        );
        for k in 0..n {
            let x = self.s.m.extract(c, r, u32::from(k));
            let x = self.as_int(x);
            self.write(inst, Reg::V(reg + u16::from(k)), x, guard);
        }
        return Ok(());
    }
    if let Some(rest) = name.strip_prefix("global_store_") {
        let n = count(rest)?;
        let d = data.as_ref().ok_or("global store data")?;
        let vals = self.vgprs(inst, d, n)?;
        let (h, byte) = self.memory(lo, hi, guard, true);
        let mut args = vec![h, byte, iu];
        args.extend(&vals);
        args.resize(3 + 4, iu);
        args.push(self.s.m.i8((1u8 << n) - 1));
        args.push(align);
        let at = self.begin_guarded(guard);
        self.s
            .op(self.cur, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &args);
        self.end_guarded(at, &[]);
        return Ok(());
    }
    let Some(op) = name.strip_prefix("global_atomic_") else {
        return Err(name);
    };
    let d = data.as_ref().ok_or("global atomic data")?;
    let v = self.vgprs(inst, d, 1)?[0];
    // With `glc` the value from before comes back, in the result
    // register the instruction names.
    let back = match (*dst, cache.glc) {
        (Some(Operand::Vector { reg, .. }), true) => Some(reg),
        _ => None,
    };
    let old = match back.and_then(|reg| inst.read(Reg::V(reg))) {
        Some(x) => self.i32_of(x)?,
        None => self.s.m.i32(0),
    };
    let (h, byte) = self.memory(lo, hi, guard, true);
    let c = self.cur;
    // DXIL's atomic operations: add 0, and 1, or 2, xor 3, signed
    // minimum 4 and maximum 5, unsigned 6 and 7, exchange 8.
    let simple = match op {
        "add" => Some((0, v)),
        "sub" => {
            let zero = self.s.m.i32(0);
            Some((0, self.s.m.bin(c, Bin::Sub, zero, v)))
        }
        "and" => Some((1, v)),
        "or" => Some((2, v)),
        "xor" => Some((3, v)),
        "smin" => Some((4, v)),
        "smax" => Some((5, v)),
        "umin" => Some((6, v)),
        "umax" => Some((7, v)),
        "swap" => Some((8, v)),
        "fmin" | "fmax" => None,
        _ => return Err(name),
    };
    let at = self.begin_guarded(guard);
    let was = match simple {
        Some((code, x)) => {
            let code = self.s.m.i32(code);
            self.s.op(
                self.cur,
                "atomicBinOp.i32",
                Attr::NoUnwind,
                i32t,
                78,
                &[h, code, byte, iu, iu, x],
            )
        }
        None => {
            // A float minimum or maximum has no atomic operation on
            // the host: the dword is exchanged for the smaller (larger)
            // of itself and the value until no other thread got in
            // between. Each failed pass means another one's succeeded;
            // the limit only keeps a broken card from hanging.
            let head = self.cur;
            let mask = self.s.m.i8(1);
            let first = self.s.op(
                head,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                res,
                139,
                &[h, byte, iu, mask, align],
            );
            let first = self.s.m.extract(head, first, 0);
            let first = self.as_int(first);
            let (pass, done) = (self.s.m.new_block(), self.s.m.new_block());
            self.s.m.terminate(head, Term::Br(pass));
            self.cur = pass;
            let seen = self.s.m.phi(pass, i32t);
            let n = self.s.m.phi(pass, i32t);
            let (f32t, fv) = (self.s.t.f32, self.as_float(v));
            let fseen = self.as_float(seen);
            // `dx.op.binary`: FMax 35, FMin 36.
            let pick = if op == "fmin" { 36 } else { 35 };
            let wanted = self
                .s
                .op(pass, "binary.f32", Attr::ReadNone, f32t, pick, &[fseen, fv]);
            let wanted = self.as_int(wanted);
            let found = self.s.op(
                pass,
                "atomicCompareExchange.i32",
                Attr::NoUnwind,
                i32t,
                79,
                &[h, byte, iu, iu, seen, wanted],
            );
            let one = self.s.m.i32(1);
            let n1 = self.s.m.bin(pass, Bin::Add, n, one);
            let lost = self.s.m.cmp(pass, pred::NE, found, seen);
            let limit = self.s.m.i32(1 << 16);
            let more = self.s.m.cmp(pass, pred::IULT, n1, limit);
            let again = self.s.m.bin(pass, Bin::And, lost, more);
            self.s.m.terminate(pass, Term::CondBr(again, pass, done));
            let zero = self.s.m.i32(0);
            self.s.m.set_phi(seen, vec![(first, head), (found, pass)]);
            self.s.m.set_phi(n, vec![(zero, head), (n1, pass)]);
            self.cur = done;
            found
        }
    };
    let was = self.end_guarded(at, &[(was, old)])[0];
    if let Some(reg) = back {
        self.write(inst, Reg::V(reg), was, None);
    }
    Ok(())
}

/// `s_load_dword*` from title memory by address (`resource::MEMORY`):
/// the SGPR pair plus the instruction's offsets.
pub(super) fn memory_smem(&mut self, inst: &Inst) -> Result<(), Why> {
    let Fields::Smem {
        data: Some(Operand::Scalar { code, .. }),
        base: Operand::Scalar { code: base, .. },
        offset,
        soffset,
        ..
    } = inst.fields
    else {
        return Err("a scalar load from memory");
    };
    let count = match inst.name().strip_prefix("s_load_dword") {
        Some("") => 1u8,
        Some("x2") => 2,
        Some("x4") => 4,
        Some("x8") => 8,
        Some("x16") => 16,
        _ => return Err("a scalar memory access by address"),
    };
    let word = |l: &mut Self, k: u8| -> Result<V, Why> {
        let v = inst.read(Reg::S(base + k)).ok_or("an address not in SGPRs")?;
        l.i32_of(v)
    };
    let (mut lo, mut hi) = (word(self, 0)?, word(self, 1)?);
    let c = self.cur;
    let (i32t, res) = (self.s.t.i32, self.s.t.res_ret);
    if !matches!(soffset, Operand::Scalar { code: NULL, .. }) {
        // An offset register counts up from the address.
        let so = self.operand(inst, &soffset)?;
        let sum = self.s.m.bin(c, Bin::Add, lo, so);
        let carry = self.s.m.cmp(c, pred::IULT, sum, lo);
        let carry = self.s.m.cast(c, Cast::ZExt, carry, i32t);
        hi = self.s.m.bin(c, Bin::Add, hi, carry);
        lo = sum;
    }
    let (iu, align) = (self.s.m.undef(i32t), self.s.m.i32(4));
    for first in (0..count).step_by(4) {
        let n = (count - first).min(4);
        let (lo, hi) = self.address_plus(lo, hi, offset + 4 * i32::from(first));
        // The console drops the two low bits of the final address.
        let lo = self.align4(lo);
        let (h, byte) = self.memory(lo, hi, None, false);
        let c = self.cur;
        let mask = self.s.m.i8((1u8 << n) - 1);
        let r = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            res,
            139,
            &[h, byte, iu, mask, align],
        );
        for k in 0..n {
            let x = self.s.m.extract(c, r, u32::from(k));
            let x = self.as_int(x);
            self.write(inst, Reg::S(code + first + k), x, None);
        }
    }
    Ok(())
}

/// `count` dwords from byte `addr` on of the raw view `h`, as integers,
/// read in the current block by one call for every four of them
/// ([`Self::wide_loads`]). They are the dwords of ONE console load,
/// which the console reads as one (address plus 4, 8, ... without
/// wrapping at 32 bits): the same bytes as a call a dword reads. Loads
/// of different console instructions are never joined: the program
/// computes their offsets in 32-bit registers, and `x - 4` and `x` at
/// `x = 0` are one dword out of the view and its first one, where one
/// call from `x - 4` on would read both out of it.
pub(super) fn raw_dwords(&mut self, h: V, addr: V, count: u32) -> Vec<V> {
    let c = self.cur;
    let (u, al) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
    let mut out = Vec::with_capacity(count as usize);
    for first in (0..count).step_by(4) {
        let n = (count - first).min(4);
        let off = self.s.m.i32(4 * first);
        let a = self.s.m.bin(c, Bin::Add, addr, off);
        let mask = self.s.m.i8((1u8 << n) - 1);
        let r = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            139,
            &[h, a, u, mask, al],
        );
        for k in 0..n {
            let x = self.s.m.extract(c, r, k);
            out.push(self.as_int(x));
        }
    }
    out
}

pub(super) fn smem(&mut self, inst: &Inst, site: Site) -> Result<(), Why> {
    let Fields::Smem {
        data,
        offset,
        soffset,
        ..
    } = &inst.fields
    else {
        unreachable!()
    };
    self.root_copy = None;
    let name = inst.name();
    if let Some(a) = self.scalar.get(&site).copied().filter(|a| a.param == CODE) {
        return self.code_smem(inst, a);
    }
    if self.scalar.get(&site).is_some_and(|a| a.param == MEMORY) {
        return self.memory_smem(inst);
    }
    let Some(rest) = name.strip_prefix("s_buffer_load_dword") else {
        return self.descriptor_data(inst, site);
    };
    let count = match rest {
        "" => 1,
        "x2" => 2,
        "x4" => 4,
        "x8" => 8,
        "x16" => 16,
        _ => return Err("a scalar buffer load"),
    };
    let Some(Operand::Scalar { code, .. }) = *data else {
        return Err("a scalar buffer load");
    };
    let src = self
        .descriptors
        .get(&(site, false))
        .copied()
        .ok_or("an untracked descriptor")?;
    let kind = self.used_kind(src);
    let c = self.cur;
    let (base, extra) = self.built_offset(src)?;
    let offset = &((*offset as u32).wrapping_add(base) as i32);
    let mut addr = self.s.m.i32(*offset as u32);
    if let Some(x) = extra {
        addr = self.s.m.bin(c, Bin::Add, addr, x);
    }
    if !matches!(soffset, Operand::Scalar { code: NULL, .. }) {
        let so = self.operand(inst, soffset)?;
        addr = self.s.m.bin(c, Bin::Add, addr, so);
    }
    // The console drops the two low bits of the final address.
    addr = self.align4(addr);
    if matches!(src, Source::Built { address, .. } if address.param == CODE) {
        // A descriptor built around a table in the code.
        for k in 0..count {
            let off = self.s.m.i32(4 * k);
            let a = self.s.m.bin(c, Bin::Add, addr, off);
            let x = self.code_dword(a)?;
            self.write(inst, Reg::S(code + k as u8), x, None);
        }
        return Ok(());
    }
    // A buffer the program picks from the view heap by an index it
    // computes (`ResourceHeap`) has no used-resource entry, and the
    // heap holds a buffer view there, not a constant buffer: read as
    // raw bytes, as a table's SRV is below. Read as a constant buffer
    // (the host's validation: "Descriptor Type in Heap: SRV, Register
    // Type: CBV", heap index 17) the loads gave nothing:
    // the title's meshlet culling (BatchCullMeshlets,
    // BatchCullPreSkinnedMeshlets, BatchCullBatchCSMeshlets) reads its
    // batch records, mesh headers and instance transforms this way, so
    // it passed no meshlet and every indirect mesh draw ran empty.
    // The host's table of strides by heap slot tells a buffer view
    // (not 0) from anything else, which is still read as a constant
    // buffer; only the load that fits the slot runs.
    let picked = match kind {
        None => self.slot_stride(src)?,
        Some(_) => None,
    };
    if let Some(stride) = picked {
        let zero = self.s.m.i32(0);
        let is_buffer = self.s.m.cmp(self.cur, pred::NE, stride, zero);
        let at = self.begin_guarded(Some(is_buffer));
        let h = self.handle(site, src, false, (11, 0))?;
        let mut raw = Vec::new();
        let wide = Self::wide_loads();
        if wide {
            let dwords = self.raw_dwords(h, addr, count);
            raw.extend(dwords.into_iter().map(|x| (x, zero)));
        }
        for k in 0..if wide { 0 } else { count } {
            let b = self.cur;
            let off = self.s.m.i32(4 * k);
            let a = self.s.m.bin(b, Bin::Add, addr, off);
            let mask = self.s.m.i8(1);
            let (u, al) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
            let r = self.s.op(
                b,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                self.s.t.res_ret,
                139,
                &[h, a, u, mask, al],
            );
            let x = self.s.m.extract(b, r, 0);
            let x = self.as_int(x);
            raw.push((x, zero));
        }
        let raw = self.end_guarded(at, &raw);
        let other = self.s.m.cmp(self.cur, pred::EQ, stride, zero);
        let at = self.begin_guarded(Some(other));
        // (Renderer port 5: the twin of a constant buffer's slot is a
        // raw view of its bytes, read as one.)
        let as_raw = super::shader::constants_raw() && super::shader::raw_views() != 0;
        let h = if as_raw {
            self.handle(site, src, false, (11, 0))?
        } else {
            self.handle(site, src, false, (13, 0x1_0000))?
        };
        let mut both = Vec::new();
        let dwords = if as_raw {
            self.raw_dwords(h, addr, raw.len() as u32)
        } else {
            Vec::new()
        };
        for (k, &r) in raw.iter().enumerate() {
            let b = self.cur;
            let x = match dwords.get(k) {
                Some(&x) => x,
                None => {
                    let off = self.s.m.i32(4 * k as u32);
                    let a = self.s.m.bin(b, Bin::Add, addr, off);
                    self.cbuffer_dword(h, a)
                }
            };
            both.push((x, r));
        }
        let both = self.end_guarded(at, &both);
        for (k, x) in both.into_iter().enumerate() {
            self.write(inst, Reg::S(code + k as u8), x, None);
        }
        return Ok(());
    }
    if matches!(kind, Some(u) if u.kind == ResourceType::Srv) {
        // The size in a structure's header (its second dword), which a
        // copy of it loops over.
        let size = *offset == 4
            && count == 1
            && extra.is_none()
            && matches!(soffset, Operand::Scalar { code: NULL, .. })
            && super::builder_bounds();
        let mut root = false;
        let h = match self.root_memory(src, addr, None, false, None) {
            Some((h, byte)) => {
                addr = byte;
                root = true;
                h
            }
            None => self.handle(site, src, false, (11, 0))?,
        };
        if count > 1 && Self::wide_loads() {
            for (k, x) in self.raw_dwords(h, addr, count).into_iter().enumerate() {
                self.write(inst, Reg::S(code + k as u8), x, None);
            }
            return Ok(());
        }
        let c = self.cur;
        for k in 0..count {
            let off = self.s.m.i32(4 * k);
            let a = self.s.m.bin(c, Bin::Add, addr, off);
            let mask = self.s.m.i8(1);
            let (u, al) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
            let r = self.s.op(
                c,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                self.s.t.res_ret,
                139,
                &[h, a, u, mask, al],
            );
            let x = self.s.m.extract(c, r, 0);
            let mut x = self.as_int(x);
            if size && root {
                let (most, zero) = (self.s.m.i32(1 << 20), self.s.m.i32(0));
                let sane = self.s.m.cmp(c, pred::IULT, x, most);
                x = self.s.m.select(c, sane, x, zero);
            }
            self.write(inst, Reg::S(code + k as u8), x, None);
        }
        return Ok(());
    }
    if let Some(h) = self.constants_raw(site, src)? {
        for (k, x) in self.raw_dwords(h, addr, count).into_iter().enumerate() {
            self.write(inst, Reg::S(code + k as u8), x, None);
        }
        return Ok(());
    }
    let h = self.handle(site, src, false, (13, 0x1_0000))?;
    let constant = match addr {
        V::Const(_)
            if matches!(soffset, Operand::Scalar { code: NULL, .. }) && extra.is_none() =>
        {
            Some(*offset as u32)
        }
        _ => None,
    };
    let mut rows: HashMap<u32, V> = HashMap::new();
    for k in 0..count {
        let x = match constant {
            Some(base) => {
                let byte = base + 4 * k;
                let row = match rows.get(&(byte >> 4)) {
                    Some(&r) => r,
                    None => {
                        let ri = self.s.m.i32(byte >> 4);
                        let r = self.s.op(
                            c,
                            "cbufferLoadLegacy.i32",
                            Attr::ReadOnly,
                            self.s.t.cbuf_ret,
                            59,
                            &[h, ri],
                        );
                        rows.insert(byte >> 4, r);
                        r
                    }
                };
                self.s.m.extract(c, row, (byte >> 2) & 3)
            }
            None => {
                let off = self.s.m.i32(4 * k);
                let a = self.s.m.bin(c, Bin::Add, addr, off);
                self.cbuffer_dword(h, a)
            }
        };
        self.write(inst, Reg::S(code + k as u8), x, None);
    }
    Ok(())
}

/// `s_load_dword*` from the program's constant table.
pub(super) fn code_smem(&mut self, inst: &Inst, a: Address) -> Result<(), Why> {
    if a.dynamic2.is_some() {
        return Err("an address with two computed terms");
    }
    let Fields::Smem {
        data: Some(Operand::Scalar { code, .. }),
        ..
    } = inst.fields
    else {
        return Err("a scalar load");
    };
    let count = match inst.name().strip_prefix("s_load_dword") {
        Some("") => 1u32,
        Some("x2") => 2,
        Some("x4") => 4,
        Some("x8") => 8,
        Some("x16") => 16,
        _ => return Err("a scalar load from the code"),
    };
    let c = self.cur;
    let mut addr = self.s.m.i32(a.offset);
    if let Some(value) = a.dynamic {
        let mut d = self.i32_of(value)?;
        // A term held per lane reached the address through
        // `v_readfirstlane_b32`: the first lane's.
        let per_lane = self.def_block.get(&value).is_some_and(|&b| {
            let writes = |i: &Inst| i.writes.iter().any(|w| w.1 == value && matches!(w.0, Reg::V(_)));
            self.x.p.blocks[b].insts.iter().any(writes)
        });
        if per_lane {
            self.s.flags |= flags::WAVE_OPS;
            let i32t = self.s.t.i32;
            let first = self.s.op(c, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[d]);
            d = if self.s.pixel && super::helper_own() {
                let helper = self.helper_lane();
                self.s.m.select(c, helper, d, first)
            } else {
                first
            };
        }
        addr = self.s.m.bin(c, Bin::Add, addr, d);
    }
    for k in 0..count {
        let off = self.s.m.i32(4 * k);
        let at = self.s.m.bin(c, Bin::Add, addr, off);
        let x = self.code_dword(at)?;
        self.write(inst, Reg::S(code + k as u8), x, None);
    }
    Ok(())
}

/// Renderer port 5 (`VICTORY_PORT_CBV=1`, [`super::shader::constants_raw`]):
/// the handle a constant buffer `src` is read through as raw bytes, or
/// `None` to read it as a constant buffer, as before.
///
/// The console takes constant buffers on 16 bytes, the host on 256: the
/// layer copied each one the title's tables name into upload memory of
/// its own at every submission (some 23,000 a frame of the city, out of
/// the title's graphics memory, which renderer port 1 has the card read
/// in place), and each root one not on 256 bytes (64 KiB each). A raw
/// view starts on 16 bytes and a root SRV anywhere on 4, so read so the
/// card can take the title's bytes where they are:
/// - a table's (or one picked from the view heap): through the raw twin
///   of its slot ([`super::shader::raw_views`]), which the host makes a
///   raw view of the same bytes; a twin's reads end where the view does,
///   as a constant buffer's do;
/// - a root one: as the root SRV `t<slot>` in [`super::shader::ROOT_CBV_SPACE`],
///   which the host binds at the title's address like any root SRV.
///
/// Anything else (a descriptor built otherwise, or chosen between kinds of
/// parameter) stays a constant buffer.
pub(super) fn constants_raw(&mut self, site: Site, src: &Source) -> Result<Option<V>, Why> {
    if !super::shader::constants_raw() {
        return Ok(None);
    }
    if let Source::Built { address, .. } = src {
        if self.root_copy.is_some() {
            return Ok(None);
        }
        let Some(&rp) = self.x.native.layout.get(address.param) else {
            return Ok(None);
        };
        let kind = self
            .x
            .native
            .used
            .iter()
            .find(|u| u.user_data == rp.user_data)
            .map(|u| u.kind);
        if rp.root == RootType::Descriptor && matches!(kind, Some(ResourceType::Cbv) | None) {
            return Ok(Some(self.s.root_srv_handle(rp.slot)));
        }
        return Ok(None);
    }
    if super::shader::raw_views() == 0 {
        return Ok(None);
    }
    let x = self.x;
    let scalar = &self.scalar;
    let through_heap = src.leaves().iter().all(|leaf| match leaf {
        Source::Loaded { load, .. } | Source::Fetched { load, .. } => scalar
            .get(load)
            .and_then(|a| x.native.layout.get(a.param))
            .is_some_and(|p| matches!(p.root, RootType::Table | RootType::ResourceHeap)),
        _ => false,
    });
    if !through_heap {
        return Ok(None);
    }
    // (Raw, so `raw_twin` gives the twin's index.)
    Ok(Some(self.handle(site, src, false, (11, 0))?))
}

/// The dword at a computed byte address of a constant buffer.
pub(super) fn cbuffer_dword(&mut self, h: V, a: V) -> V {
    let c = self.cur;
    let four = self.s.m.i32(4);
    let ri = self.s.m.bin(c, Bin::LShr, a, four);
    let r = self.s.op(
        c,
        "cbufferLoadLegacy.i32",
        Attr::ReadOnly,
        self.s.t.cbuf_ret,
        59,
        &[h, ri],
    );
    let two = self.s.m.i32(2);
    let three = self.s.m.i32(3);
    let comp = self.s.m.bin(c, Bin::LShr, a, two);
    let comp = self.s.m.bin(c, Bin::And, comp, three);
    let mut x = self.s.m.extract(c, r, 0);
    for j in 1..4 {
        let e = self.s.m.extract(c, r, j);
        let jc = self.s.m.i32(j);
        let is = self.s.m.cmp(c, pred::EQ, comp, jc);
        x = self.s.m.select(c, is, e, x);
    }
    x
}

/// Read a byte or halfword through aligned dword loads.
pub(super) fn load_subword(
    &mut self,
    byte: V,
    bits: u32,
    signed: bool,
    dword: impl Fn(&mut Self, V) -> V,
) -> V {
    let c = self.cur;
    let (three, not3) = (self.s.m.i32(3), self.s.m.i32(!3));
    let within = self.s.m.bin(c, Bin::And, byte, three);
    let aligned = self.s.m.bin(c, Bin::And, byte, not3);
    let shift = self.s.m.bin(c, Bin::Shl, within, three);
    let low = dword(self, aligned);
    let mut x = self.s.m.bin(c, Bin::LShr, low, shift);
    if bits == 16 {
        // Address the dword containing the last byte. This also stays in
        // bounds for a halfword wholly inside the final dword of a CBV.
        let one = self.s.m.i32(1);
        let last = self.s.m.bin(c, Bin::Add, byte, one);
        let last = self.s.m.bin(c, Bin::And, last, not3);
        let high = dword(self, last);
        let eight = self.s.m.i32(8);
        let high = self.s.m.bin(c, Bin::Shl, high, eight);
        let crosses = self.s.m.cmp(c, pred::EQ, within, three);
        let zero = self.s.m.i32(0);
        let high = self.s.m.select(c, crosses, high, zero);
        x = self.s.m.bin(c, Bin::Or, x, high);
    }
    if signed {
        let extend = self.s.m.i32(32 - bits);
        let x = self.s.m.bin(c, Bin::Shl, x, extend);
        self.s.m.bin(c, Bin::AShr, x, extend)
    } else {
        let mask = self.s.m.i32((1 << bits) - 1);
        self.s.m.bin(c, Bin::And, x, mask)
    }
}

/// `channels` channels of the element at byte `off` of raw buffer `h`,
/// converted from the GFX10 buffer format `format` as the hardware's
/// typed loads do (channels past the format's read 0, 0, 0, 1).
// shortcut: the descriptor's channel swizzle is taken as the identity
// (it is for raw views and the descriptors code builds), elements of 4
// bytes or more as dword-aligned.
pub(super) fn format_load(&mut self, h: V, off: V, format: u8, channels: u32) -> Result<Vec<V>, Why> {
    let (bits, numeric) = buffer_format(format).ok_or("a buffer format")?;
    let c = self.cur;
    let total: u32 = bits.iter().sum();
    let (u, align) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
    let load = |l: &mut Self, at: V, n: u32| -> Vec<V> {
        let mask = l.s.m.i8((1u8 << n) - 1);
        let r = l.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            l.s.t.res_ret,
            139,
            &[h, at, u, mask, align],
        );
        (0..n)
            .map(|k| {
                let x = l.s.m.extract(c, r, k);
                l.as_int(x)
            })
            .collect()
    };
    let words = if total < 32 {
        // A byte or half inside the dword that holds it.
        let (not3, three) = (self.s.m.i32(!3), self.s.m.i32(3));
        let at = self.s.m.bin(c, Bin::And, off, not3);
        let w = load(self, at, 1)[0];
        let byte = self.s.m.bin(c, Bin::And, off, three);
        let sh = self.s.m.bin(c, Bin::Shl, byte, three);
        vec![self.s.m.bin(c, Bin::LShr, w, sh)]
    } else {
        load(self, off, total / 32)
    };
    let float = |l: &mut Self, f: V| l.as_int(f);
    let mut out = Vec::new();
    let mut at = 0;
    for &w in bits {
        let word = words[(at / 32) as usize];
        let field = if w == 32 {
            word
        } else {
            let sh = self.s.m.i32(at % 32);
            let t = self.s.m.bin(c, Bin::LShr, word, sh);
            let m = self.s.m.i32((1 << w) - 1);
            self.s.m.bin(c, Bin::And, t, m)
        };
        at += w;
        // Sign-extended from the field's top bit.
        let signed = |l: &mut Self| {
            if w == 32 {
                return field;
            }
            let k = l.s.m.i32(32 - w);
            let t = l.s.m.bin(c, Bin::Shl, field, k);
            l.s.m.bin(c, Bin::AShr, t, k)
        };
        let f32t = self.s.t.f32;
        // A normalized format's ends are exactly 1.0 and -1.0. The host
        // may divide through a reciprocal and land just below 1.0: RDNA
        // 4 loaded 16_16_UNORM's 65535 as the half 0x3BFF, not 0x3C00.
        let x = match numeric {
            Numeric::Unorm => {
                let top = (1u64 << w) - 1;
                let q = if w <= 16 {
                    let q = self.norm_quotient(field, w);
                    self.as_float(q)
                } else {
                    let f = self.s.m.cast(c, Cast::UiToFp, field, f32t);
                    let max = self.s.m.f32((top as f32).to_bits());
                    self.s.m.bin(c, Bin::SDiv, f, max)
                };
                let (high, one) = (self.s.m.i32(top as u32), self.s.m.f32(1.0f32.to_bits()));
                let at_top = self.s.m.cmp(c, pred::EQ, field, high);
                let q = self.s.m.select(c, at_top, one, q);
                float(self, q)
            }
            Numeric::Snorm => {
                let s = signed(self);
                let top = (1u32 << (w - 1)) - 1;
                let q = if w <= 17 {
                    // The magnitude's quotient, signed (codes at and
                    // below -top are -1.0 below).
                    let (zero, sign) = (self.s.m.i32(0), self.s.m.i32(0x8000_0000));
                    let neg = self.s.m.cmp(c, pred::SLT, s, zero);
                    let minus = self.s.m.bin(c, Bin::Sub, zero, s);
                    let m = self.s.m.select(c, neg, minus, s);
                    let q = self.norm_quotient(m, w - 1);
                    let sign = self.s.m.select(c, neg, sign, zero);
                    let q = self.s.m.bin(c, Bin::Or, q, sign);
                    self.as_float(q)
                } else {
                    let f = self.s.m.cast(c, Cast::SiToFp, s, f32t);
                    let max = self.s.m.f32((top as f32).to_bits());
                    self.s.m.bin(c, Bin::SDiv, f, max)
                };
                // The lowest value is -1.0 too, as is the one above it.
                let (high, one) = (self.s.m.i32(top), self.s.m.f32(1.0f32.to_bits()));
                let at_top = self.s.m.cmp(c, pred::SGE, s, high);
                let q = self.s.m.select(c, at_top, one, q);
                let low = self.s.m.i32(top.wrapping_neg());
                let minus_one = self.s.m.f32((-1.0f32).to_bits());
                let at_bottom = self.s.m.cmp(c, pred::SLE, s, low);
                let q = self.s.m.select(c, at_bottom, minus_one, q);
                float(self, q)
            }
            Numeric::Uscaled => {
                let f = self.s.m.cast(c, Cast::UiToFp, field, f32t);
                float(self, f)
            }
            Numeric::Sscaled => {
                let s = signed(self);
                let f = self.s.m.cast(c, Cast::SiToFp, s, f32t);
                float(self, f)
            }
            Numeric::Uint => field,
            Numeric::Sint => signed(self),
            Numeric::Float if w == 32 => field,
            Numeric::Float => {
                let h = match half_shift(w) {
                    0 => field,
                    k => {
                        let sh = self.s.m.i32(k);
                        self.s.m.bin(c, Bin::Shl, field, sh)
                    }
                };
                let f = self
                    .s
                    .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
                float(self, f)
            }
        };
        out.push(x);
    }
    let one = match numeric {
        Numeric::Uint | Numeric::Sint => 1,
        _ => 1.0f32.to_bits(),
    };
    for k in out.len() as u32..channels {
        out.push(self.s.m.i32(if k == 3 { one } else { 0 }));
    }
    out.truncate(channels as usize);
    Ok(out)
}

/// The bits of the float nearest to `a / d`, `d = 2^w - 1`, for codes
/// `0 <= a < d` and `w <= 16`: what the console's buffer unit gives for
/// a normalized code. The host's division is not exact (the RX 6700 XT
/// returns 8-bit codes one ulp high and some 16-bit codes one ulp low),
/// and titles truncate `x * d` back to the code (a material index in a
/// vertex colour's alpha), which a quotient one ulp low turns into the
/// code below.
///
/// `Q = floor(a * 2^32 / d) = a * K + floor(a * r / d)` with `K =
/// floor(2^32 / d)` and `r = 2^32 mod d` (no division when `r` is 1:
/// widths dividing 32). `a / d` is never exact for `0 < a < d` (`d`
/// odd, `r` coprime to it), so `Q` rounds to 24 bits up exactly when
/// its highest dropped bit is set, and the result is that integer (at
/// most 2^24, so its conversion is exact on any host) scaled by a power
/// of two; `Q` itself when it fits, the quotient's further bits then
/// lying below half an ulp. That holds for every code of every width but
/// 11 and 12 (checked for all codes of widths 2 to 16), which take
/// [`Self::exact_norm`]. The host's conversion of a larger integer is
/// not relied on: WARP rounds those above 2^31 otherwise.
pub(super) fn norm_quotient(&mut self, a: V, w: u32) -> V {
    if matches!(w, 11 | 12) {
        return self.exact_norm(a, w);
    }
    let c = self.cur;
    let d = (1u64 << w) - 1;
    let (kk, r) = ((1u64 << 32) / d, (1u64 << 32) % d);
    let k = |l: &mut Self, v: u64| l.s.m.i32(v as u32);
    let (one, kv) = (k(self, 1), k(self, kk));
    let mut q = self.s.m.bin(c, Bin::Mul, a, kv);
    if r != 1 {
        let (rv, dv) = (k(self, r), k(self, d));
        let t = self.s.m.bin(c, Bin::Mul, a, rv);
        let more = self.s.m.bin(c, Bin::UDiv, t, dv);
        q = self.s.m.bin(c, Bin::Add, q, more);
    }
    // The bits to drop (1 to 8) from the exponent of `q >> 8`, which
    // converts exactly (fewer than 25 bits); none when `q` fits.
    let k8 = k(self, 8);
    let top = self.s.m.bin(c, Bin::LShr, q, k8);
    let top = self.s.m.cast(c, Cast::UiToFp, top, self.s.t.f32);
    let top = self.as_int(top);
    let k23 = k(self, 23);
    let e = self.s.m.bin(c, Bin::LShr, top, k23);
    let bias = k(self, 127 + 15);
    let shift = self.s.m.bin(c, Bin::Sub, e, bias);
    let (zero, b24) = (k(self, 0), k(self, 1 << 24));
    let fits = self.s.m.cmp(c, pred::IULT, q, b24);
    let shift = self.s.m.select(c, fits, zero, shift);
    // Rounded up when the highest dropped bit is set: `a / d` is never
    // exact, so a dropped half is more than half, never a tie.
    let up = self.s.m.bin(c, Bin::Shl, q, one);
    let up = self.s.m.bin(c, Bin::LShr, up, shift);
    let up = self.s.m.bin(c, Bin::And, up, one);
    let m = self.s.m.bin(c, Bin::LShr, q, shift);
    let m = self.s.m.bin(c, Bin::Add, m, up);
    // At most 2^24: exact as a float, and so its scale by 2^(shift - 32).
    let f = self.s.m.cast(c, Cast::UiToFp, m, self.s.t.f32);
    let b95 = k(self, 127 - 32);
    let scale = self.s.m.bin(c, Bin::Add, shift, b95);
    let scale = self.s.m.bin(c, Bin::Shl, scale, k23);
    let scale = self.as_float(scale);
    let f = self.s.m.bin(c, Bin::Mul, f, scale);
    self.as_int(f)
}

/// [`Self::norm_quotient`] in integers only, for any width up to 16: `Q`
/// as there, 8 more bits when that leaves fewer than 25 (codes of wide
/// formats near 0), then rounded to 24 bits to nearest even with the
/// remainder as sticky bit, and assembled as float bits.
pub(super) fn exact_norm(&mut self, a: V, w: u32) -> V {
    let c = self.cur;
    let d = (1u64 << w) - 1;
    let (kk, r) = ((1u64 << 32) / d, (1u64 << 32) % d);
    let k = |l: &mut Self, v: u64| l.s.m.i32(v as u32);
    let (one, zero, dv, k8) = (k(self, 1), k(self, 0), k(self, d), k(self, 8));
    let kv = k(self, kk);
    let mut q = self.s.m.bin(c, Bin::Mul, a, kv);
    let mut rem = a;
    if r != 1 {
        let rv = k(self, r);
        let t = self.s.m.bin(c, Bin::Mul, a, rv);
        let more = self.s.m.bin(c, Bin::UDiv, t, dv);
        q = self.s.m.bin(c, Bin::Add, q, more);
        rem = self.s.m.bin(c, Bin::URem, t, dv);
    }
    // The exponent's bias less the 32 (or 40) fraction bits of `q`; the
    // shift below is added.
    let mut bias = k(self, 127 + 23 - 32);
    if kk < 1 << 24 {
        // Fewer than 25 bits for the smallest codes: 8 more.
        let t = self.s.m.bin(c, Bin::Shl, rem, k8);
        let more = self.s.m.bin(c, Bin::UDiv, t, dv);
        let rest = self.s.m.bin(c, Bin::URem, t, dv);
        let wide = self.s.m.bin(c, Bin::Shl, q, k8);
        let wide = self.s.m.bin(c, Bin::Or, wide, more);
        let limit = k(self, 1 << 24);
        let small = self.s.m.cmp(c, pred::IULT, q, limit);
        q = self.s.m.select(c, small, wide, q);
        rem = self.s.m.select(c, small, rest, rem);
        let b40 = k(self, 127 + 23 - 40);
        bias = self.s.m.select(c, small, b40, bias);
    }
    // Bits to drop: the bit length less 24, 1 to 8.
    let mut shift = one;
    for bit in 25..32 {
        let at = k(self, 1 << bit);
        let ge = self.s.m.cmp(c, pred::IUGE, q, at);
        let add = self.s.m.select(c, ge, one, zero);
        shift = self.s.m.bin(c, Bin::Add, shift, add);
    }
    let mant = self.s.m.bin(c, Bin::LShr, q, shift);
    let below = self.s.m.bin(c, Bin::Sub, shift, one);
    let half = self.s.m.bin(c, Bin::LShr, q, below);
    let half = self.s.m.bin(c, Bin::And, half, one);
    let low = self.s.m.bin(c, Bin::Shl, one, below);
    let low = self.s.m.bin(c, Bin::Sub, low, one);
    let low = self.s.m.bin(c, Bin::And, q, low);
    let rest = self.s.m.bin(c, Bin::Or, low, rem);
    let sticky = self.s.m.cmp(c, pred::NE, rest, zero);
    let odd = self.s.m.bin(c, Bin::And, mant, one);
    let tie = self.s.m.select(c, sticky, one, odd);
    let up = self.s.m.bin(c, Bin::And, half, tie);
    let mant = self.s.m.bin(c, Bin::Add, mant, up);
    // Rounding up to 2^24 moves to the next exponent.
    let k24 = k(self, 24);
    let carry = self.s.m.bin(c, Bin::LShr, mant, k24);
    let mant = self.s.m.bin(c, Bin::LShr, mant, carry);
    let e = self.s.m.bin(c, Bin::Add, bias, shift);
    let e = self.s.m.bin(c, Bin::Add, e, carry);
    let k23 = k(self, 23);
    let e = self.s.m.bin(c, Bin::Shl, e, k23);
    let fraction = k(self, 0x7F_FFFF);
    let m = self.s.m.bin(c, Bin::And, mant, fraction);
    let bits = self.s.m.bin(c, Bin::Or, e, m);
    let is_zero = self.s.m.cmp(c, pred::EQ, a, zero);
    self.s.m.select(c, is_zero, zero, bits)
}

/// Channels of buffer format `format`, as [`Self::format_load`] gives
/// them, as d16 data: 16 bits each, two per dword, low half first (an
/// odd last high half 0). Integer formats keep their low 16 bits; the
/// others become f16.
pub(super) fn d16_channels(&mut self, format: u8, channels: Vec<V>) -> Result<Vec<V>, Why> {
    let (_, numeric) = buffer_format(format).ok_or("a buffer format")?;
    let c = self.cur;
    let mut halves = Vec::new();
    for x in channels {
        halves.push(if matches!(numeric, Numeric::Uint | Numeric::Sint) {
            let m = self.s.m.i32(0xFFFF);
            self.s.m.bin(c, Bin::And, x, m)
        } else {
            let (f, i32t) = (self.as_float(x), self.s.t.i32);
            self.s
                .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f])
        });
    }
    let mut out = Vec::new();
    for pair in halves.chunks(2) {
        out.push(match *pair {
            [lo, hi] => {
                let k16 = self.s.m.i32(16);
                let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                self.s.m.bin(c, Bin::Or, lo, hi)
            }
            [lo] => lo,
            _ => unreachable!("chunks of one or two"),
        });
    }
    Ok(out)
}

/// The byte offset a buffer descriptor built around a root descriptor adds
/// (constant and computed parts); none for other descriptors.
pub(super) fn built_offset(&mut self, src: &Source) -> Result<(u32, Option<V>), Why> {
    match src {
        Source::Built { address, .. } => {
            let mut x = None;
            for term in [address.dynamic, address.dynamic2].into_iter().flatten() {
                let term = self.i32_of(term)?;
                x = Some(match x {
                    Some(first) => self.s.m.bin(self.cur, Bin::Add, first, term),
                    None => term,
                });
            }
            if let Some(bias) = self.root_bias(address.param) {
                x = Some(match x {
                    Some(d) => self.s.m.bin(self.cur, Bin::Add, d, bias),
                    None => bias,
                });
            }
            Ok((address.offset, x))
        }
        _ => Ok((0, None)),
    }
}

/// For a root view the host binds as a raw view that may begin before
/// the title's address (`shader.rs` `USER_VIEW_BIAS`): the bytes to add
/// to offsets through it. Every root UAV (root SRVs keep the views they
/// have).
pub(super) fn root_bias(&mut self, param: usize) -> Option<V> {
    use super::shader::USER_VIEW_BIAS;
    let rp = *self.x.native.layout.get(param)?;
    // (Title memory by address where the user-data table is spilled:
    // [`Lower::root_memory`].)
    if rp.root != RootType::Descriptor || crate::spill::is_spilled(self.x.native) {
        return None;
    }
    let kind = self
        .x
        .native
        .used
        .iter()
        .find(|u| u.user_data == rp.user_data)
        .map(|u| u.kind);
    (kind == Some(ResourceType::Uav)).then(|| self.host_word(RootType::Other(USER_VIEW_BIAS), rp.slot, 0))
}
}
