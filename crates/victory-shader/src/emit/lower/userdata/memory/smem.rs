use super::*;

impl<'a> Lower<'a> {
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
    use super::super::super::shader::USER_ROOT_ADDRESS;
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
    if super::super::super::builder_bounds() {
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
        let as_raw = super::super::super::shader::constants_raw() && super::super::super::shader::raw_views() != 0;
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
            && super::super::super::builder_bounds();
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
            d = if self.s.pixel && super::super::super::helper_own() {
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

/// Renderer port 5 (`VICTORY_PORT_CBV=1`, [`super::super::super::shader::constants_raw`]):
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
///   of its slot ([`super::super::super::shader::raw_views`]), which the host makes a
///   raw view of the same bytes; a twin's reads end where the view does,
///   as a constant buffer's do;
/// - a root one: as the root SRV `t<slot>` in [`super::super::super::shader::ROOT_CBV_SPACE`],
///   which the host binds at the title's address like any root SRV.
///
/// Anything else (a descriptor built otherwise, or chosen between kinds of
/// parameter) stays a constant buffer.
pub(crate) fn constants_raw(&mut self, site: Site, src: &Source) -> Result<Option<V>, Why> {
    if !super::super::super::shader::constants_raw() {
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
    if super::super::super::shader::raw_views() == 0 {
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
