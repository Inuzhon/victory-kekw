use super::*;

impl<'a> Lower<'a> {
/// The used-resource entry a descriptor loaded from a table falls in.
pub(super) fn used_kind(&self, src: &Source) -> Option<&'a UsedResource> {
    if let Source::Phi { args, .. } | Source::Select { args, .. } | Source::Lanes { args, .. } =
        src
    {
        return self.used_kind(args.first()?);
    }
    if let Source::LanePhi { args, .. } = src {
        return args.iter().flatten().find_map(|a| self.used_kind(a));
    }
    if let Source::Built { address, .. } = src {
        let rp = self.x.native.layout.get(address.param)?;
        return self
            .x
            .native
            .used
            .iter()
            .find(|u| u.root == RootType::Descriptor && u.user_data == rp.user_data);
    }
    let (Source::Loaded { load, first } | Source::Fetched { load, first }) = src else {
        return None;
    };
    let a = self.scalar.get(load)?;
    let rp = self.x.native.layout.get(a.param)?;
    if rp.root != RootType::Table {
        return None;
    }
    let dword = (a.offset / 4) + u32::from(*first);
    self.x
        .native
        .used
        .iter()
        .filter(|u| {
            u.root == RootType::Table
                && u.user_data == rp.user_data
                && u.table_offset_dwords <= dword
        })
        .max_by_key(|u| u.table_offset_dwords)
}

/// [`super::shader::Shader::heap_handle_at`] in the current block; with
/// [`sampled_marks_on`], a texture's heap index is kept for
/// [`Lower::mark_sampled`].
pub(super) fn heap_handle_noted(
    &mut self,
    index: V,
    sampler: bool,
    per_lane: bool,
    props: (u32, u32),
    bounded: bool,
    mark_key: Option<MarkKey>,
) -> V {
    let h = self.s.heap_handle_at(self.cur, index, sampler, per_lane, props, bounded);
    // A texture (kinds 1 to 9) that is read, not written (no UAV bit).
    let texture = matches!(props.0 & 0xff, 1..=9) && props.0 & 0x1000 == 0;
    if !sampler && !bounded && texture && sampled_marks_on() {
        self.heap_indices.insert(h, (index, per_lane, mark_key));
    }
    h
}

/// Canonical [`MarkKey`] for a scalar descriptor load (`Source::Loaded`).
pub(super) fn loaded_mark_key(&self, load: Site, first: u8) -> MarkKey {
    let li = &self.x.p.blocks[load.0].insts[load.1];
    let Fields::Smem { base, offset, soffset, .. } = &li.fields else {
        return MarkKey::LoadedSite(load, first);
    };
    let Operand::Scalar { code, .. } = *base else {
        return MarkKey::LoadedSite(load, first);
    };
    let Some(base) = li.read(Reg::S(code)) else {
        return MarkKey::LoadedSite(load, first);
    };
    let k = (*offset as u32).wrapping_add(4 * u32::from(first));
    match *soffset {
        Operand::Scalar { code: NULL, .. } => MarkKey::LoadedExpr {
            base,
            byte_off: k,
            soff: None,
        },
        Operand::Scalar { code, .. } => match li.read(Reg::S(code)) {
            Some(v) => MarkKey::LoadedExpr {
                base,
                byte_off: k,
                soff: Some(v),
            },
            None => MarkKey::LoadedSite(load, first),
        },
        Operand::Literal(x) => MarkKey::LoadedExpr {
            base,
            byte_off: k.wrapping_add(x),
            soff: None,
        },
        Operand::Const(c)
            if c != 253 && !(c == POPS_EXITING && !self.ordered.is_empty()) =>
        {
            match crate::resource::inline(c) {
                Some(x) => MarkKey::LoadedExpr {
                    base,
                    byte_off: k.wrapping_add(x),
                    soff: None,
                },
                None => MarkKey::LoadedSite(load, first),
            }
        }
        _ => MarkKey::LoadedSite(load, first),
    }
}

/// Whether every SSA definition feeding `key` dominates `prev_b`, so `key`
/// cannot be redefined between `prev_b` and any block `prev_b` dominates
/// without re-executing `prev_b`.
pub(super) fn mark_key_dominates(&self, idom: &[usize], key: MarkKey, prev_b: usize) -> bool {
    let def_b = |v: Value| self.def_block.get(&v).copied().unwrap_or(0);
    match key {
        MarkKey::LoadedExpr { base, soff, .. } => {
            ir_dominates(idom, def_b(base), prev_b)
                && soff.is_none_or(|v| ir_dominates(idom, def_b(v), prev_b))
        }
        MarkKey::LoadedSite(load, _) | MarkKey::FetchedSite(load, _) => {
            ir_dominates(idom, load.0, prev_b)
        }
        MarkKey::Select(scc, a, _, b, _) => {
            ir_dominates(idom, def_b(scc), prev_b)
                && ir_dominates(idom, a.0, prev_b)
                && ir_dominates(idom, b.0, prev_b)
        }
    }
}

/// With [`sampled_marks_on`]: sets the bit of the heap slot that texture
/// handle `h` was picked from in [`super::shader::SLOT_SAMPLED`]. For
/// wave-uniform handles (`!per_lane`, the vast majority of texture
/// samples), only the first active lane in the wave runs (`WaveIsFirstLane`),
/// cutting shader ALU and L1/L2 traffic by 32x. The dword is read first,
/// and the atomic OR runs only for a bit not set yet. Skips emitting a
/// duplicate mark when a dominating IR block already marked the same slot.
pub(super) fn mark_sampled(&mut self, h: V) {
    use super::shader::{SAMPLED_MARKS, SLOT_SAMPLED};
    let Some(&(index, per_lane, key)) = self.heap_indices.get(&h) else {
        return;
    };
    if let Some(key) = key {
        let cur_ir = self.cur_ir;
        if let Some(blocks) = self.marked_slots.get(&(key, per_lane)) {
            if blocks.contains(&cur_ir) {
                return;
            }
            if self.idom.is_none() {
                let p = self.x.p;
                let order = crate::ir::reverse_postorder(&p.blocks);
                self.idom = Some(crate::ir::idoms(&p.blocks, &order, &self.rpo));
            }
            let idom = self.idom.as_ref().expect("made above");
            if blocks.iter().any(|&prev_b| {
                ir_dominates(idom, prev_b, cur_ir)
                    && self.mark_key_dominates(idom, key, prev_b)
            }) {
                return;
            }
        }
        self.marked_slots
            .entry((key, per_lane))
            .or_default()
            .push(cur_ir);
    }
    let wave_at = if !per_lane {
        let first = self.s.op(self.cur, "waveIsFirstLane", Attr::NoUnwind, self.s.t.i1, 110, &[]);
        self.s.flags |= flags::WAVE_OPS;
        Some(self.begin_guarded(Some(first)))
    } else {
        None
    };
    let (i32t, res) = (self.s.t.i32, self.s.t.res_ret);
    let marks = self.s.root_uav_handle(SLOT_SAMPLED);
    let c = self.cur;
    let (k5, k31, k2, one) = (self.s.m.i32(5), self.s.m.i32(31), self.s.m.i32(2), self.s.m.i32(1));
    let last = self.s.m.i32(SAMPLED_MARKS - 1);
    let word = self.s.m.bin(c, Bin::LShr, index, k5);
    let word = self.s.m.bin(c, Bin::And, word, last);
    let byte = self.s.m.bin(c, Bin::Shl, word, k2);
    let shift = self.s.m.bin(c, Bin::And, index, k31);
    let bit = self.s.m.bin(c, Bin::Shl, one, shift);
    let (iu, mask, align) = (self.s.m.undef(i32t), self.s.m.i8(1), self.s.m.i32(4));
    let r = self
        .s
        .op(c, "rawBufferLoad.f32", Attr::ReadOnly, res, 139, &[marks, byte, iu, mask, align]);
    let was = self.s.m.extract(c, r, 0);
    let was = self.as_int(was);
    let has = self.s.m.bin(c, Bin::And, was, bit);
    let zero = self.s.m.i32(0);
    let missing = self.s.m.cmp(c, pred::EQ, has, zero);
    let at = self.begin_guarded(Some(missing));
    let or = self.s.m.i32(2);
    self.s
        .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &[marks, or, byte, iu, iu, bit]);
    self.end_guarded(at, &[]);
    if let Some(wave_at) = wave_at {
        self.end_guarded(wave_at, &[]);
    }
}

/// A handle for the descriptor `src` read at `site`.
pub(super) fn handle(
    &mut self,
    site: Site,
    src: &Source,
    sampler: bool,
    props: (u32, u32),
) -> Result<V, Why> {
    match src {
        Source::Loaded { load, first } => {
            let key = (self.cur, *load, *first, sampler, props);
            if let Some(&h) = self.handles.get(&key) {
                return Ok(h);
            }
            let index = self.heap_index(*load, *first, sampler)?;
            let (index, bounded) = self.raw_twin(src, index, sampler, props);
            // A waterfall loop's load at the first lane's offset reads
            // each lane's own entry (see `resource::Waterfall`).
            let per_lane = self.x.res.waterfall.loads.contains(load);
            let mark_key = (!sampler && !bounded).then(|| self.loaded_mark_key(*load, *first));
            let h = self.heap_handle_noted(index, sampler, per_lane, props, bounded, mark_key);
            self.handles.insert(key, h);
            Ok(h)
        }
        Source::Constant(words) if sampler => {
            let n = self.register_sampler(words, props.0 & 0x8000 != 0)?;
            Ok(self.s.sampler_handle(self.cur, n))
        }
        Source::Constant(_) => Err("a constant resource descriptor"),
        Source::Built { .. } if self.root_copy.is_some() => self.root_copy.ok_or("no copy"),
        Source::Built { address, .. } => {
            let rp = *self
                .x
                .native
                .layout
                .get(address.param)
                .ok_or("a descriptor built around a table in the code")?;
            let kind = self
                .x
                .native
                .used
                .iter()
                .find(|u| u.user_data == rp.user_data)
                .map(|u| u.kind);
            match (rp.root, kind, props.0) {
                (RootType::Descriptor, Some(ResourceType::Cbv) | None, 13) => {
                    Ok(self.s.root_cbv_handle(rp.slot))
                }
                (RootType::Descriptor, Some(ResourceType::Srv), 11) => {
                    Ok(self.s.root_srv_handle(rp.slot))
                }
                // A root UAV: a raw buffer whether the access reads
                // (11) or writes (11 with the UAV bit). Indexed
                // accesses reach here as raw ones at index times the
                // entry's stride (`buffer`).
                (RootType::Descriptor, Some(ResourceType::Uav), 11 | 0x100b) => {
                    Ok(self.s.root_uav_handle(rp.slot))
                }
                (RootType::Descriptor, Some(ResourceType::Srv), 0x100b) => {
                    Err("a write through a root SRV")
                }
                _ => Err("a typed root view"),
            }
        }
        Source::Phi { block, args } => {
            let _ = site;
            let phi = self.descriptor_phi(*block, args, sampler, 8)?;
            let (index, bounded) = self.raw_twin(src, phi, sampler, props);
            Ok(self.heap_handle_noted(index, sampler, false, props, bounded, None))
        }
        Source::Select { scc, args } => {
            // The heap index of each choice, picked by SCC (uniform).
            let [
                Source::Loaded { load: a, first: fa },
                Source::Loaded { load: b, first: fb },
            ] = args[..]
            else {
                return Err("a descriptor chosen by a condition");
            };
            let cond = match self.get(*scc)? {
                Val::Bit(x) => x,
                _ => return Err("SCC without a value"),
            };
            let set = self.heap_index(a, fa, sampler)?;
            let clear = self.heap_index(b, fb, sampler)?;
            let index = self.s.m.select(self.cur, cond, set, clear);
            let (index, bounded) = self.raw_twin(src, index, sampler, props);
            let mark_key = (!sampler && !bounded).then_some(MarkKey::Select(*scc, a, fa, b, fb));
            Ok(self.heap_handle_noted(index, sampler, false, props, bounded, mark_key))
        }
        Source::Fetched { .. } | Source::Lanes { .. } | Source::LanePhi { .. } => {
            // A descriptor each lane has its own of (a waterfall loop
            // reads it from the first active lane): each lane's heap
            // index, non-uniform.
            let index = self.lane_heap_index(src, sampler)?;
            let (index, bounded) = self.raw_twin(src, index, sampler, props);
            let mark_key = match src {
                Source::Fetched { load, first } if !sampler && !bounded => {
                    Some(MarkKey::FetchedSite(*load, *first))
                }
                _ => None,
            };
            Ok(self.heap_handle_noted(index, sampler, true, props, bounded, mark_key))
        }
    }
}

/// The heap index to read descriptor `src` at, `index` being the title's:
/// for a buffer read as raw bytes, through a table or picked from the
/// heap itself (or picked and read as a constant buffer), the host's raw
/// twin of that slot ([`super::shader::raw_views`]), whose reads end where
/// the view does. Everything else (textures, typed buffers, tables'
/// constant buffers) stays in place. And whether it is a twin's (inside
/// the host's heap).
///
/// Tables too: a view that does not begin on 16 bytes cannot be raw, and
/// a pixel program of the main pass (3711fdad456538a1, stopped at in the
/// device losses of runs n03 and n04) reads a structured one of 8 byte
/// elements at 8 as raw bytes per lane.
pub(super) fn raw_twin(&mut self, src: &Source, index: V, sampler: bool, props: (u32, u32)) -> (V, bool) {
    // Raw and constant buffers (DXIL resource kinds 11 and 13).
    const RAW: u32 = 11;
    const CONSTANT: u32 = 13;
    let first = super::shader::raw_views();
    let picked = |leaf: &&Source| {
        let (Source::Loaded { load, .. } | Source::Fetched { load, .. }) = leaf else {
            return false;
        };
        self.scalar
            .get(load)
            .and_then(|a| self.x.native.layout.get(a.param))
            .is_some_and(|p| {
                p.root == RootType::ResourceHeap || (p.root == RootType::Table && props.0 & 0xFF == RAW)
            })
    };
    if first == 0 || sampler || !matches!(props.0 & 0xFF, RAW | CONSTANT) || !src.leaves().iter().all(picked) {
        return (index, false);
    }
    let c = self.cur;
    let (last, first) = (self.s.m.i32(first - 1), self.s.m.i32(first));
    let i32t = self.s.t.i32;
    // (As `dx.op.binary` UMin, see `heap_handle`.)
    let index = self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[index, last]);
    self.s.m.tag(index, Tag::Clamp);
    (self.s.m.bin(c, Bin::Or, index, first), true)
}

/// The heap index a descriptor phi picks. Each predecessor computes its
/// heap index at its end and the join picks one with a phi; a
/// predecessor whose descriptor is itself chosen by control flow (a
/// phi of an earlier join, which dominates it) gives that join's phi,
/// at most `depth` joins deep.
pub(super) fn descriptor_phi(
    &mut self,
    block: usize,
    args: &[Source],
    sampler: bool,
    depth: u32,
) -> Result<V, Why> {
    const WHY: Why = "a descriptor chosen by control flow";
    let p = self.x.p;
    let mut incoming = Vec::new();
    for (&q, arg) in p.blocks[block].preds.iter().zip(args) {
        if self.block[q].is_none() {
            continue;
        }
        let tail = self.tail[q].ok_or(WHY)?;
        let at = self.edges.get(&(q, block)).copied().unwrap_or(tail);
        let index = match arg {
            Source::Loaded { load, first } => {
                let here = std::mem::replace(&mut self.cur, at);
                let index = self.heap_index(*load, *first, sampler);
                self.cur = here;
                index?
            }
            Source::Phi { block: inner, args: inner_args } if depth > 0 => {
                self.descriptor_phi(*inner, inner_args, sampler, depth - 1)?
            }
            _ => return Err(WHY),
        };
        incoming.push((index, at));
    }
    let join = self.block[block].ok_or(WHY)?;
    let phi = self.s.m.phi(join, self.s.t.i32);
    self.s.m.set_phi(phi, incoming);
    Ok(phi)
}

/// Registers an immediate sampler constant and returns its slot index: a
/// constant used with and without comparison takes one slot for each.
pub(super) fn register_sampler(&mut self, words: &[u32], cmp: bool) -> Result<u32, Why> {
    let words: [u32; 4] = words
        .get(..4)
        .and_then(|w| w.try_into().ok())
        .ok_or("a sampler constant")?;
    let slot = self
        .samplers
        .iter()
        .enumerate()
        .position(|(n, w)| *w == words && (self.s.cmp_samplers >> n & 1 != 0) == cmp);
    let n = match slot {
        Some(n) => n,
        None => {
            let n = self.samplers.len();
            if n >= u64::BITS as usize {
                return Err("more than 64 immediate sampler slots");
            }
            self.samplers.push(words);
            self.s.cmp_samplers |= u64::from(cmp) << n;
            n
        }
    };
    Ok(n as u32)
}

/// Resolves a control-flow phi of immediate sampler constants into either a
/// single static sampler register (`One`) or a uniform `i32` phi index over
/// `regs` (`Many`) for branch dispatch at the sample site.
pub(super) fn sampler_phi_choice(
    &mut self,
    block: usize,
    args: &[Source],
    cmp: bool,
    depth: u32,
) -> Result<(Option<V>, Vec<u32>), Why> {
    const WHY: Why = "a descriptor chosen by control flow";
    let mut distinct: Vec<[u32; 4]> = Vec::new();
    self.collect_constant_samplers(block, args, depth, &mut distinct)?;
    if distinct.is_empty() {
        return Err(WHY);
    }
    let mut regs = Vec::with_capacity(distinct.len());
    for w in &distinct {
        regs.push(self.register_sampler(w, cmp)?);
    }
    if regs.len() == 1 {
        return Ok((None, regs));
    }
    let idx = self.sampler_index_phi(block, args, 0, &distinct, depth)?;
    Ok((Some(idx), regs))
}

pub(super) fn collect_constant_samplers(
    &self,
    block: usize,
    args: &[Source],
    depth: u32,
    distinct: &mut Vec<[u32; 4]>,
) -> Result<(), Why> {
    const WHY: Why = "a descriptor chosen by control flow";
    let p = self.x.p;
    for (&q, arg) in p.blocks[block].preds.iter().zip(args) {
        if self.block[q].is_none() {
            continue;
        }
        match arg {
            Source::Constant(w) if w.len() >= 4 => {
                let k: [u32; 4] = w[..4].try_into().unwrap();
                if !distinct.contains(&k) {
                    distinct.push(k);
                }
            }
            Source::Phi {
                block: inner,
                args: inner_args,
            } if depth > 0 => {
                self.collect_constant_samplers(*inner, inner_args, depth - 1, distinct)?;
            }
            _ => return Err(WHY),
        }
    }
    Ok(())
}

pub(super) fn sampler_index_phi(
    &mut self,
    block: usize,
    args: &[Source],
    lower: u32,
    distinct: &[[u32; 4]],
    depth: u32,
) -> Result<V, Why> {
    const WHY: Why = "a descriptor chosen by control flow";
    let p = self.x.p;
    let mut incoming = Vec::new();
    for (&q, arg) in p.blocks[block].preds.iter().zip(args) {
        if self.block[q].is_none() {
            continue;
        }
        let tail = self.tail[q].ok_or(WHY)?;
        let at = self.edges.get(&(q, block)).copied().unwrap_or(tail);
        let idx = match arg {
            Source::Constant(w) if w.len() >= 4 => {
                let k: [u32; 4] = w[..4].try_into().unwrap();
                let pos = distinct.iter().position(|d| *d == k).ok_or(WHY)? as u32;
                self.s.m.i32(lower + pos)
            }
            Source::Phi {
                block: inner,
                args: inner_args,
            } if depth > 0 => {
                self.sampler_index_phi(*inner, inner_args, lower, distinct, depth - 1)?
            }
            _ => return Err(WHY),
        };
        incoming.push((idx, at));
    }
    let join = self.block[block].ok_or(WHY)?;
    let phi = self.s.m.phi(join, self.s.t.i32);
    self.s.m.set_phi(phi, incoming);
    Ok(phi)
}

/// The bytes per element of the buffer view `src` names, if the program
/// picks it from the view heap at an index it computes (root type
/// `ResourceHeap`): read from the host's table by heap slot in the
/// current block.
pub(super) fn slot_stride(&mut self, src: &Source) -> Result<Option<V>, Why> {
    let word = self.slot_word(src, false)?;
    Ok(word.map(|word| {
        let bits = self.s.m.i32(super::shader::VIEW_STRIDE_BITS);
        self.s.m.bin(self.cur, Bin::And, word, bits)
    }))
}

/// Whether the typed buffer view `src` names is one of an integer format,
/// and whether a signed one (`ResourceHeap` or `Table`).
pub(super) fn integer_view(&mut self, src: &Source) -> Result<Option<(V, V)>, Why> {
    let Some(word) = self.slot_word(src, true)? else {
        return Ok(None);
    };
    let c = self.cur;
    let zero = self.s.m.i32(0);
    let [int, signed] = [super::shader::VIEW_INTEGER, super::shader::VIEW_SIGNED].map(|bit| {
        let bit = self.s.m.i32(bit);
        let x = self.s.m.bin(c, Bin::And, word, bit);
        self.s.m.cmp(c, pred::NE, x, zero)
    });
    Ok(Some((int, signed)))
}

/// The host's word for the buffer view `src` names: its stride and
/// format kind ([`super::shader::SLOT_STRIDES`] for `ResourceHeap`,
/// [`super::shader::SLOT_TABLE_STRIDES`] for `Table` when `allow_table`).
pub(super) fn slot_word(&mut self, src: &Source, allow_table: bool) -> Result<Option<V>, Why> {
    let Source::Loaded { load, first } = src else {
        return Ok(None);
    };
    let srv_slot = match self
        .scalar
        .get(load)
        .and_then(|a| self.x.native.layout.get(a.param))
        .map(|p| p.root)
    {
        Some(RootType::ResourceHeap) => super::shader::SLOT_STRIDES,
        Some(RootType::Table) if allow_table => super::shader::SLOT_TABLE_STRIDES,
        _ => return Ok(None),
    };
    let key = (self.cur, *load, *first);
    if let Some(&v) = self.strides.get(&key) {
        return Ok(Some(v));
    }
    let c = self.cur;
    let slot = self.heap_index(*load, *first, false)?;
    // Inside the table whatever the index (lanes that do not run
    // compute one too): a root view has no bounds of its own.
    let last = self.s.m.i32(super::shader::SLOT_STRIDES_COUNT - 1);
    let i32t = self.s.t.i32;
    let slot = self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[slot, last]);
    self.s.m.tag(slot, Tag::Clamp);
    let two = self.s.m.i32(2);
    let byte = self.s.m.bin(c, Bin::Shl, slot, two);
    let h = self.s.root_srv_handle(srv_slot);
    let iu = self.s.m.undef(self.s.t.i32);
    let mask = self.s.m.i8(1);
    let align = self.s.m.i32(4);
    let r = self.s.op(
        c,
        "rawBufferLoad.f32",
        Attr::ReadOnly,
        self.s.t.res_ret,
        139,
        &[h, byte, iu, mask, align],
    );
    let f = self.s.m.extract(c, r, 0);
    let v = self.as_int(f);
    self.strides.insert(key, v);
    Ok(Some(v))
}

/// The heap index of a descriptor that may differ between lanes,
/// computed in the current block (or, chosen by control flow, at the
/// join).
pub(super) fn lane_heap_index(&mut self, src: &Source, sampler: bool) -> Result<V, Why> {
    match src {
        Source::Loaded { load, first } => self.heap_index(*load, *first, sampler),
        Source::Fetched { load, first } => self.fetched_index(*load, *first, sampler),
        Source::Lanes { mask, args } | Source::Select { scc: mask, args } => {
            let [a, b] = &args[..] else {
                return Err("a descriptor chosen per lane");
            };
            let cond = if matches!(src, Source::Lanes { .. }) {
                let &m = self
                    .x
                    .st
                    .masks
                    .get(mask)
                    .ok_or("a descriptor chosen per lane by an untracked mask")?;
                let on = self.boolean(m, self.cur)?;
                self.launched_mask(self.cur, on, *mask)
            } else {
                match self.get(*mask)? {
                    Val::Bit(x) => x,
                    _ => return Err("SCC without a value"),
                }
            };
            let set = self.lane_heap_index(a, sampler)?;
            let clear = self.lane_heap_index(b, sampler)?;
            Ok(self.s.m.select(self.cur, cond, set, clear))
        }
        Source::LanePhi { block, args } => {
            // Each predecessor computes its heap index at its end (what
            // it reads is there: the dwords are, on that edge); the join
            // picks the one of the edge the lane came by. An edge no
            // lane reading it takes gives index 0.
            let join =
                self.block[*block].ok_or("a per-lane descriptor chosen by control flow")?;
            let mut incoming = Vec::new();
            for (&q, arg) in self.x.p.blocks[*block].preds.iter().zip(args) {
                if self.block[q].is_none() {
                    continue;
                }
                let tail =
                    self.tail[q].ok_or("a per-lane descriptor joined from a later block")?;
                let at = self.edges.get(&(q, *block)).copied().unwrap_or(tail);
                let index = match arg {
                    Some(arg) => {
                        let here = std::mem::replace(&mut self.cur, at);
                        let index = self.lane_heap_index(arg, sampler);
                        self.cur = here;
                        index?
                    }
                    None => self.s.m.i32(0),
                };
                incoming.push((index, at));
            }
            let phi = self.s.m.phi(join, self.s.t.i32);
            self.s.m.set_phi(phi, incoming);
            Ok(phi)
        }
        _ => Err("a per-lane descriptor from neither a heap load nor a choice of them"),
    }
}

/// The heap index of the descriptor at dword `first` of what the global
/// load at `load` reads, in each lane: its address (base plus offsets)
/// over the descriptor size.
pub(super) fn fetched_index(&mut self, load: Site, first: u8, sampler: bool) -> Result<V, Why> {
    const WHY: Why = "a per-lane descriptor load";
    let a = *self
        .scalar
        .get(&load)
        .ok_or("an untracked descriptor load")?;
    match self.x.native.layout.get(a.param).map(|p| p.root) {
        Some(RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap) => {}
        _ => return Err("a descriptor outside the heaps"),
    }
    let li: &Inst = &self.x.p.blocks[load.0].insts[load.1];
    let Fields::Flat {
        addr: Some(Operand::Vector { reg, .. }),
        saddr,
        offset,
        ..
    } = li.fields
    else {
        return Err(WHY);
    };
    let c = self.cur;
    // The low dword of the address: SGPR base plus VGPR offset, or the
    // VGPR pair's low half (heap addresses fit in 32 bits).
    let mut at = self.i32_of(li.read(Reg::V(reg)).ok_or(WHY)?)?;
    if let Some(Operand::Scalar { code, .. }) = saddr
        && code != NULL
    {
        let base = self.i32_of(li.read(Reg::S(code)).ok_or(WHY)?)?;
        at = self.s.m.bin(c, Bin::Add, base, at);
    }
    let k = self
        .s
        .m
        .i32((offset as i32 as u32).wrapping_add(4 * u32::from(first)));
    at = self.s.m.bin(c, Bin::Add, at, k);
    let shift = self.s.m.i32(if sampler { 4 } else { 5 });
    Ok(self.s.m.bin(c, Bin::LShr, at, shift))
}

/// The heap index of the descriptor at dword `first` of what the scalar
/// load at `load` reads, computed in the current block.
pub(super) fn heap_index(&mut self, load: Site, first: u8, sampler: bool) -> Result<V, Why> {
    let a = *self
        .scalar
        .get(&load)
        .ok_or("an untracked descriptor load")?;
    match self.x.native.layout.get(a.param).map(|p| p.root) {
        Some(RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap) => {}
        _ => return Err("a descriptor outside the heaps"),
    }
    let li: &Inst = &self.x.p.blocks[load.0].insts[load.1];
    let Fields::Smem {
        base,
        offset,
        soffset,
        ..
    } = &li.fields
    else {
        return Err("a descriptor load");
    };
    let Operand::Scalar { code, .. } = *base else {
        return Err("a descriptor load");
    };
    let c = self.cur;
    let base = li.read(Reg::S(code)).ok_or("a descriptor load")?;
    let mut addr = self.i32_of(base)?;
    let k = self
        .s
        .m
        .i32((*offset as u32).wrapping_add(4 * u32::from(first)));
    addr = self.s.m.bin(c, Bin::Add, addr, k);
    if !matches!(soffset, Operand::Scalar { code: NULL, .. }) {
        let so = self.operand(li, soffset)?;
        addr = self.s.m.bin(c, Bin::Add, addr, so);
    }
    let shift = self.s.m.i32(if sampler { 4 } else { 5 });
    Ok(self.s.m.bin(c, Bin::LShr, addr, shift))
}
}
