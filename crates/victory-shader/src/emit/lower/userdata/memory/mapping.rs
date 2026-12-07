use super::*;

impl<'a> Lower<'a> {
/// Title memory at the 40-bit address `lo`, `hi` (`shader.rs`
/// `SLOT_MEMORY`): the handle of the raw view of the host copy holding
/// it and the byte in that view. A page without a copy reads zeros
/// (and drops writes) through the null view at the first slot, and its
/// number is left for the host, for lanes that run (`guard`). Goes on in
/// another block.
/// With `store`, a page that is not to be written ([`super::super::super::shader::MEMORY_READ_ONLY`])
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
    use super::super::super::shader::MEMORY_PAGES;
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
    use super::super::super::shader::{MEMORY_FAULTS, MEMORY_READ_ONLY, SLOT_FAULTS, SLOT_MEMORY, USER_MEMORY_BASE};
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
    super::super::super::memory_near() && !crate::spill::is_spilled(self.x.native)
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
}
