use super::super::*;

impl<'a> Lower<'a> {
/// Title memory at the 40-bit address `lo`, `hi` (`shader.rs`
/// `SLOT_MEMORY`): the handle of the raw view of the host copy holding
/// it and the byte in that view. A page without a copy reads zeros
/// (and drops writes) through the null view at the first slot, and its
/// number is left for the host, for lanes that run (`guard`). Goes on in
/// another block.
/// With `store`, a page that is not to be written ([`super::super::shader::MEMORY_READ_ONLY`])
/// is the null view.
pub(crate) fn memory(&mut self, lo: V, hi: V, guard: Option<V>, store: bool) -> (V, V) {
    let page = self.memory_page(lo, hi);
    let (slot, start, there) = self.memory_entry(page, guard, store);
    self.page_there = Some(there);
    self.memory_view(slot, start, lo)
}

/// The number of the 64 KiB page of the address `lo`, `hi`: its entry in
/// the directory.
pub(crate) fn memory_page(&mut self, lo: V, hi: V) -> V {
    use super::super::shader::MEMORY_PAGES;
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
pub(crate) fn memory_entry(&mut self, page: V, guard: Option<V>, store: bool) -> (V, V, V) {
    use super::super::shader::{MEMORY_FAULTS, MEMORY_READ_ONLY, SLOT_FAULTS, SLOT_MEMORY, USER_MEMORY_BASE};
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
pub(crate) fn align4(&mut self, byte: V) -> V {
    if let Some(k) = self.s.m.int_value(byte) {
        return if k & 3 == 0 { byte } else { self.s.m.i32(k as u32 & !3) };
    }
    let mask = self.s.m.i32(!3);
    self.s.m.bin(self.cur, Bin::And, byte, mask)
}

/// The raw view at heap slot `slot` and the byte in it of the address
/// whose low dword is `lo`, for a page that begins at byte `start` there
/// ([`Lower::memory_entry`]).
pub(crate) fn memory_view(&mut self, slot: V, start: V, lo: V) -> (V, V) {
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
pub(crate) fn memory_shares(&self) -> bool {
    super::super::memory_near() && !crate::spill::is_spilled(self.x.native)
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
pub(crate) fn memory_near(&mut self, lo: V, hi: V, base: (V, V), guard: Option<V>) -> (V, V) {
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
pub(crate) fn memory_joined(&mut self, join: usize, near: (usize, V, V, V), far: (usize, V, V, V)) -> (V, V, V) {
    let (i32t, i1t) = (self.s.t.i32, self.s.t.i1);
    let mut joined = |ty, a: V, b: V| {
        let phi = self.s.m.phi(join, ty);
        self.s.m.set_phi(phi, vec![(a, near.0), (b, far.0)]);
        phi
    };
    (joined(i32t, near.1, far.1), joined(i32t, near.2, far.2), joined(i1t, near.3, far.3))
}

/// `n` dwords at `byte` of the raw view `h`, read by one call.
pub(crate) fn memory_words(&mut self, h: V, byte: V, n: u8) -> Vec<V> {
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
pub(crate) fn memory_near_words(&mut self, lo: V, hi: V, base: (V, V), guard: Option<V>, n: u8) -> Vec<V> {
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
pub(crate) fn memory_handle(&mut self, block: usize, slot: V) -> V {
    let coherent = if crate::spill::is_spilled(self.x.native) { 0x4000 } else { 0 };
    self.s.heap_handle(block, slot, false, true, (11 | 0x1000 | coherent, 0))
}

/// The earlier look (its place in `looks`) a read from `base` in the
/// block being lowered may take its page from ([`Lower::memory_near`]):
/// the first one from the same address registers (a record's dwords: its
/// view serves them all), else the latest.
pub(crate) fn look_before(&mut self, base: (V, V)) -> Option<usize> {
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
pub(crate) fn root_address(&mut self, src: &Source) -> Option<(V, V)> {
    use super::super::shader::USER_ROOT_ADDRESS;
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
pub(crate) fn root_memory(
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
    if super::super::builder_bounds() {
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

/// `count` dwords from byte `addr` on of the raw view `h`, as integers,
/// read in the current block by one call for every four of them
/// ([`Self::wide_loads`]). They are the dwords of ONE console load,
/// which the console reads as one (address plus 4, 8, ... without
/// wrapping at 32 bits): the same bytes as a call a dword reads. Loads
/// of different console instructions are never joined: the program
/// computes their offsets in 32-bit registers, and `x - 4` and `x` at
/// `x = 0` are one dword out of the view and its first one, where one
/// call from `x - 4` on would read both out of it.
pub(crate) fn raw_dwords(&mut self, h: V, addr: V, count: u32) -> Vec<V> {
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

pub(crate) fn smem(&mut self, inst: &Inst, site: Site) -> Result<(), Why> {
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
        let as_raw = super::super::shader::constants_raw() && super::super::shader::raw_views() != 0;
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
            && super::super::builder_bounds();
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
pub(crate) fn code_smem(&mut self, inst: &Inst, a: Address) -> Result<(), Why> {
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
            d = if self.s.pixel && super::super::helper_own() {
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

/// Renderer port 5 (`VICTORY_PORT_CBV=1`, [`super::super::shader::constants_raw`]):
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
///   of its slot ([`super::super::shader::raw_views`]), which the host makes a
///   raw view of the same bytes; a twin's reads end where the view does,
///   as a constant buffer's do;
/// - a root one: as the root SRV `t<slot>` in [`super::super::shader::ROOT_CBV_SPACE`],
///   which the host binds at the title's address like any root SRV.
///
/// Anything else (a descriptor built otherwise, or chosen between kinds of
/// parameter) stays a constant buffer.
pub(crate) fn constants_raw(&mut self, site: Site, src: &Source) -> Result<Option<V>, Why> {
    if !super::super::shader::constants_raw() {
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
    if super::super::shader::raw_views() == 0 {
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
pub(crate) fn cbuffer_dword(&mut self, h: V, a: V) -> V {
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
}

impl<'a> Lower<'a> {
pub(crate) fn memory_flat(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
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

pub(crate) fn memory_smem(&mut self, inst: &Inst) -> Result<(), Why> {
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
}
