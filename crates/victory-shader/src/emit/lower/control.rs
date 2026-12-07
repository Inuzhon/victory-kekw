use super::*;

impl<'a> Lower<'a> {
pub(super) fn guard(&mut self, b: usize, i: usize) -> Result<Option<V>, Why> {
    match self.x.st.guards[b][i] {
        None => Ok(None),
        Some(g) => Ok(Some(self.boolean(g, self.cur)?)),
    }
}

/// Guard for instructions with an observable effect (memory, LDS access,
/// BVH intersection, image or buffer ops): combines [`Self::guard`] with
/// [`Self::partial_active`] so threads past a `DispatchX` count leave no
/// effect while staying alive for barriers and two-wave exchanges.
pub(super) fn effect_guard(&mut self, b: usize, i: usize) -> Result<Option<V>, Why> {
    let g = self.guard(b, i)?;
    Ok(match (g, self.partial_active) {
        (Some(g), Some(a)) => Some(self.s.m.bin(self.cur, Bin::And, g, a)),
        (g, a) => g.or(a),
    })
}

pub(super) fn set(&mut self, v: Option<Value>, val: Val) {
    if let Some(v) = v {
        self.vals.insert(v, val);
    }
}

/// Writes VGPR `reg` (or the SGPR of a lane read), under `guard`.
pub(super) fn write(&mut self, inst: &Inst, reg: Reg, x: V, guard: Option<V>) {
    let x = match (Self::sdwa_dst(inst), reg) {
        (Some((sel, unused)), Reg::V(_)) => self.place_bits(inst, reg, x, sel, unused),
        _ => x,
    };
    self.write_placed(inst, reg, x, guard);
}

/// [`Self::write`] of a dword already placed (SDWA applied).
pub(super) fn write_placed(&mut self, inst: &Inst, reg: Reg, x: V, guard: Option<V>) {
    let Some(new) = inst.write(reg) else { return };
    let x = match (guard, reg) {
        (Some(g), Reg::V(_)) => {
            let old = match inst.read(reg).map(|o| self.i32_of(o)) {
                Some(Ok(o)) => o,
                // The validator refuses reads of undef.
                _ => self.s.m.i32(0),
            };
            let v = self.s.m.select(self.cur, g, x, old);
            self.s.m.tag(v, Tag::Guard);
            v
        }
        _ => x,
    };
    self.vals.insert(new, Val::I32(x));
}

/// The SDWA destination selection: a byte or word, and what the other
/// bits get (0 zeros, 1 the sign above the field, 2 the old bits).
pub(super) fn sdwa_dst(inst: &Inst) -> Option<(u8, u8)> {
    let Fields::Valu(v) = &inst.fields else {
        return None;
    };
    let s = v.sdwa?;
    (s.dst_sel < 6).then_some((s.dst_sel, s.dst_unused))
}

/// The low byte or word of `x` placed at `sel` in VGPR `reg`.
pub(super) fn place_bits(&mut self, inst: &Inst, reg: Reg, x: V, sel: u8, unused: u8) -> V {
    let c = self.cur;
    let (width, at) = if sel < 4 {
        (8u32, 8 * u32::from(sel))
    } else {
        (16, 16 * u32::from(sel - 4))
    };
    let left = self.s.m.i32(32 - width);
    let t = self.s.m.bin(c, Bin::Shl, x, left);
    let right = self.s.m.i32(32 - width - at);
    if unused == 1 {
        // Bits below the field shift in as zeros.
        return self.s.m.bin(c, Bin::AShr, t, right);
    }
    let field = self.s.m.bin(c, Bin::LShr, t, right);
    if unused != 2 {
        return field;
    }
    let old = match inst.read(reg).map(|o| self.i32_of(o)) {
        Some(Ok(o)) => o,
        _ => self.s.m.i32(0),
    };
    let keep = self.s.m.i32(!((((1u64 << width) - 1) as u32) << at));
    let old = self.s.m.bin(c, Bin::And, old, keep);
    self.s.m.bin(c, Bin::Or, old, field)
}

pub(super) fn write_f(&mut self, inst: &Inst, f: V, guard: Option<V>) -> Result<(), Why> {
    let Fields::Valu(v) = &inst.fields else {
        unreachable!()
    };
    let mut f = f;
    match v.omod {
        0 => {}
        k => {
            let factor = [1.0f32, 2.0, 4.0, 0.5][usize::from(k)];
            let c = self.s.m.f32(factor.to_bits());
            f = self.s.m.bin(self.cur, Bin::Mul, f, c);
        }
    }
    if v.clamp {
        f = self.unary(7, f);
    }
    let Some(Operand::Vector { reg, .. }) = v.dst else {
        return Err("a float result outside a VGPR");
    };
    let x = self.as_int(f);
    self.write(inst, Reg::V(reg), x, guard);
    if guard.is_none()
        && Self::sdwa_dst(inst).is_none()
        && let Some(new) = inst.write(Reg::V(reg))
    {
        self.floats.insert(new, f);
    }
    Ok(())
}

pub(super) fn write_i(&mut self, inst: &Inst, x: V, guard: Option<V>) -> Result<(), Why> {
    let Fields::Valu(v) = &inst.fields else {
        unreachable!()
    };
    if v.clamp || v.omod != 0 {
        return Err("integer output modifiers");
    }
    match v.dst {
        Some(Operand::Vector { reg, .. }) => self.write(inst, Reg::V(reg), x, guard),
        Some(Operand::Scalar { code, .. }) => self.write(inst, Reg::S(code), x, None),
        _ => return Err("a result without a register"),
    }
    Ok(())
}

/// Starts code only the lanes where `guard` holds run (a store under a
/// lane guard): returns where it started and the join block.
pub(super) fn begin_guarded(&mut self, guard: Option<V>) -> Option<(usize, usize)> {
    let g = guard?;
    let (then, join) = (self.s.m.new_block(), self.s.m.new_block());
    self.s.m.terminate(self.cur, Term::CondBr(g, then, join));
    let head = self.cur;
    self.cur = then;
    Some((head, join))
}

/// Ends guarded code; each (value inside, value outside) becomes a phi.
pub(super) fn end_guarded(&mut self, at: Option<(usize, usize)>, values: &[(V, V)]) -> Vec<V> {
    let Some((head, join)) = at else {
        return values.iter().map(|v| v.0).collect();
    };
    let then = self.cur;
    self.s.m.terminate(then, Term::Br(join));
    self.cur = join;
    values
        .iter()
        .map(|&(inside, outside)| {
            let ty = self.s.m.type_of(inside);
            let phi = self.s.m.phi(join, ty);
            self.s.m.set_phi(phi, vec![(inside, then), (outside, head)]);
            phi
        })
        .collect()
}

pub(super) fn exit(&mut self, b: usize) -> Result<(), Stop> {
    let offset = self.x.p.blocks[b]
        .insts
        .last()
        .map_or(self.x.p.blocks[b].offset, |i| i.machine.offset);
    let term = match self.x.st.exits[b] {
        LaneExit::Jump(t) if self.counters.contains_key(&t) && self.rpo[t] <= self.rpo[b] => {
            if self.exit_caps.values().any(|&(h, _)| h == t) {
                // The loop's exit stops it (`find_exit_caps`).
                self.count_on(t);
                return self.end_exit(b, Term::Br(self.block[t].expect("reachable")));
            }
            let ok = self.count_iteration(t, pred::IULT);
            let abort = self.abort_block();
            Term::CondBr(ok, self.block[t].expect("reachable"), abort)
        }
        LaneExit::Jump(t) => {
            self.enter_loop(b, t, self.cur);
            Term::Br(self.block[t].expect("reachable"))
        }
        LaneExit::Branch {
            when,
            taken,
            not_taken,
        } => {
            // A negated condition branches the other way round.
            let (cond, taken, not_taken) = match self.x.st.bools.node(when) {
                _ if self.x.st.wide.contains(&b) => {
                    let c = self.wave_wide(b, when).map_err(|w| unsupported(offset, w))?;
                    (c, taken, not_taken)
                }
                Some((atom, Bool::TRUE, Bool::FALSE)) => {
                    let a = self
                        .atom(atom, self.cur)
                        .map_err(|w| unsupported(offset, w))?;
                    (a, not_taken, taken)
                }
                _ => {
                    let c = self
                        .boolean(when, self.cur)
                        .map_err(|w| unsupported(offset, w))?;
                    (c, taken, not_taken)
                }
            };
            // A back edge is taken only below the iteration limit.
            let back =
                |l: &Self, to: usize| l.counters.contains_key(&to) && l.rpo[to] <= l.rpo[b];
            // (No `xor` of a compare: a loop exit testing one hung the
            // AMD driver.)
            let cond = if back(self, taken) {
                let ok = self.count_iteration(taken, pred::IULT);
                self.s.m.bin(self.cur, Bin::And, cond, ok)
            } else if back(self, not_taken) {
                let stop = self.count_iteration(not_taken, pred::IUGE);
                self.s.m.bin(self.cur, Bin::Or, cond, stop)
            } else if let Some(&(h, out)) = self.exit_caps.get(&b) {
                // This exit also leaves once the count reaches the limit.
                if out == taken {
                    let stop = self.limit_test(h, pred::IUGE);
                    self.s.m.bin(self.cur, Bin::Or, cond, stop)
                } else {
                    let ok = self.limit_test(h, pred::IULT);
                    self.s.m.bin(self.cur, Bin::And, cond, ok)
                }
            } else {
                cond
            };
            // Critical edges get a block of their own, so loops have
            // dedicated exits and preheaders as DXC emits them.
            let (t, f) = (self.edge(b, taken), self.edge(b, not_taken));
            for (to, via) in [(taken, t), (not_taken, f)] {
                if !back(self, to) {
                    // From an edge block, or from here.
                    let from = if Some(via) == self.block[to] {
                        self.cur
                    } else {
                        via
                    };
                    self.enter_loop(b, to, from);
                }
            }
            Term::CondBr(cond, t, f)
        }
        LaneExit::End => {
            self.flush_meet_totals();
            if self.s.pixel && !self.exported[b] && !self.has_done_export(b) {
                // A lane leaving without its final export was killed.
                let t = self.s.m.bool(true);
                self.s
                    .op(self.cur, "discard", Attr::NoUnwind, self.s.t.void, 82, &[t]);
            }
            // (a lane leaving takes its half's count of lanes in the program down)
            let here = self.cur;
            self.pair_leave(here);
            Term::Ret
        }
        LaneExit::Indirect => return Err(unsupported(offset, "an indirect jump")),
    };
    let _ = Exit::End;
    self.end_exit(b, term)
}

pub(super) fn end_exit(&mut self, b: usize, term: Term) -> Result<(), Stop> {
    // (the exit's own code may have moved on to a new block: the halves of a console wave
    // meeting for a wave-wide branch, [`Self::meet`]; the edges out leave from there)
    self.tail[b] = Some(self.cur);
    self.s.m.terminate(self.cur, term);
    Ok(())
}

/// Mesh loops that leave through an exit at the limit
/// ([`Self::exit_caps`]). A latch jumping back unconditionally would
/// otherwise leave the program from [`Self::abort_block`]; a `ret` in a
/// mesh loop, even one never taken, lost the group's shared memory and
/// triangles on NVIDIA (RTX 5080, "grid through shared memory" in
/// `diff_tests`; WARP drew them). The exit is a branch out of the loop
/// on every path to every such latch, so every iteration meets it.
pub(super) fn find_exit_caps(&mut self, order: &[usize]) {
    let p = self.x.p;
    let idom = crate::ir::idoms(&p.blocks, order, &self.rpo);
    let reach = |l: &Self, q: usize| l.block[q].is_some();
    let mut headers: Vec<usize> = self.counters.keys().copied().collect();
    headers.sort_unstable();
    for h in headers {
        let back: Vec<usize> = p.blocks[h]
            .preds
            .iter()
            .copied()
            .filter(|&q| reach(self, q) && self.rpo[h] <= self.rpo[q])
            .collect();
        let jumps: Vec<usize> = back
            .iter()
            .copied()
            .filter(|&q| matches!(self.x.st.exits[q], LaneExit::Jump(t) if t == h))
            .collect();
        let Some(&first) = jumps.first() else {
            continue;
        };
        // The loop: what reaches a latch without passing the header.
        let mut body = HashSet::from([h]);
        let mut todo = back.clone();
        while let Some(q) = todo.pop() {
            if body.insert(q) {
                todo.extend(p.blocks[q].preds.iter().copied().filter(|&r| reach(self, r)));
            }
        }
        let dominates = |d: usize, mut q: usize| loop {
            if q == d {
                break true;
            }
            if idom[q] == q || idom[q] == usize::MAX {
                break false;
            }
            q = idom[q];
        };
        // From the latch up to the header, the first block that every
        // latch passes and that branches out of the loop.
        let mut d = first;
        let found = loop {
            if let LaneExit::Branch {
                taken, not_taken, ..
            } = self.x.st.exits[d]
            {
                let out = [taken, not_taken].map(|t| !body.contains(&t));
                let ok = taken != h
                    && not_taken != h
                    && out[0] != out[1]
                    && !self.x.st.wide.contains(&d)
                    && !self.exit_caps.contains_key(&d)
                    && jumps.iter().all(|&j| dominates(d, j));
                if ok {
                    break Some((d, if out[0] { taken } else { not_taken }));
                }
            }
            if d == h || idom[d] == d || idom[d] == usize::MAX {
                break None;
            }
            d = idom[d];
        };
        if let Some((d, out)) = found {
            self.exit_caps.insert(d, (h, out));
        }
    }
}

/// Whether loop `h`'s count, with this iteration, compares with the
/// limit by `p` (see [`Self::count_iteration`]).
pub(super) fn limit_test(&mut self, h: usize, p: u8) -> V {
    let c = self.cur;
    let (phi, _) = self.counters[&h];
    let one = self.s.m.i32(1);
    let next = self.s.m.bin(c, Bin::Add, phi, one);
    self.s.m.tag(next, Tag::Counter);
    let limit = self.loop_cap(h);
    let limit = self.s.m.i32(limit);
    let t = self.s.m.cmp(c, p, next, limit);
    self.s.m.tag(t, Tag::Counter);
    t
}

/// A forward edge into loop header `to` (from DXIL block `via`) starts
/// its count at 0.
pub(super) fn enter_loop(&mut self, _from: usize, to: usize, via: usize) {
    if let Some((_, incoming)) = self.counters.get_mut(&to) {
        let z = self.s.m.i32(0);
        incoming.push((z, via));
    }
}

/// A back edge to header `to` (a back edge keeps its block, no
/// critical-edge block): the count goes up; the result compares it with
/// [`LOOP_LIMIT`] by `p` (below: go on; at or above: stop).
pub(super) fn count_iteration(&mut self, to: usize, p: u8) -> V {
    let c = self.cur;
    let next = self.count_on(to);
    let limit = self.loop_cap(to);
    let limit = self.s.m.i32(limit);
    let over = self.s.m.cmp(c, p, next, limit);
    self.s.m.tag(over, Tag::Counter);
    over
}

/// A back edge to header `to`: the count goes up by one.
pub(super) fn count_on(&mut self, to: usize) -> V {
    let c = self.cur;
    let (phi, _) = self.counters[&to];
    let one = self.s.m.i32(1);
    let next = self.s.m.bin(c, Bin::Add, phi, one);
    self.s.m.tag(phi, Tag::Counter);
    self.s.m.tag(next, Tag::Counter);
    self.counters
        .get_mut(&to)
        .expect("header")
        .1
        .push((next, c));
    next
}

/// Loop `h`'s iteration limit: the stage's, or the loop's own trip
/// count where the program fixes it ([`Self::trips`]) and no switch
/// names a limit.
pub(super) fn loop_cap(&self, h: usize) -> u32 {
    // Per stage unless the switch names one: a loop that never meets its
    // exit (a count read from a buffer the host has not got yet, say)
    // runs to the limit in every lane. A million iterations a pixel
    // hung the GPU for seconds a draw until Windows reset it
    // (PS_Textured_Eight, 2026-11-24, run 12).
    // shortcut: a pixel loop past 128 iterations, a vertex or mesh loop
    // past 256 or a compute loop past 4,096 is cut short. (They were
    // 1,024, 4,096 and 65,536: the opening cutscene then lost the card
    // 14-25 frames in, in a minimap or shadow mesh draw; with every
    // loop cut at 64 it ran 90 frames. Raise them again once shaders
    // stop reading data that is not there yet.) A loop whose count the
    // program fixes cannot run away on missing data, so it runs that
    // count (at most `trips::TRIP_CEILING`): PS_IntegrateEnvBRDF's 256
    // and 512 samples a texel were cut to 128.
    let own = self.trips.get(&h).copied().unwrap_or(0);
    match super::loop_limit() {
        LOOP_LIMIT if self.s.pixel => own.max(1 << 7),
        LOOP_LIMIT if self.s.mesh.is_some() || self.s.threads.is_none() => own.max(1 << 8),
        LOOP_LIMIT => own.max(1 << 12),
        named => named,
    }
}

/// Loop headers' constant trip counts ([`Self::trips`]): loops of one
/// back edge only.
pub(super) fn find_trips(&mut self) {
    if self.counters.is_empty() {
        return;
    }
    let p = self.x.p;
    let defs = trips::defs(p);
    let reach = |l: &Self, q: usize| l.block[q].is_some();
    let mut headers: Vec<usize> = self.counters.keys().copied().collect();
    headers.sort_unstable();
    for h in headers {
        let (back, entries): (Vec<usize>, Vec<usize>) = p.blocks[h]
            .preds
            .iter()
            .copied()
            .filter(|&q| reach(self, q))
            .partition(|&q| self.rpo[h] <= self.rpo[q]);
        if let [latch] = back[..]
            && let Some(n) = trips::constant_trip(p, &defs, h, latch, &entries)
        {
            self.trips.insert(h, n);
        }
    }
}

/// The block a lane stopped by [`LOOP_LIMIT`] leaves through.
pub(super) fn abort_block(&mut self) -> usize {
    if let Some(a) = self.abort {
        return a;
    }
    let a = self.s.m.new_block();
    if self.s.pixel {
        let t = self.s.m.bool(true);
        self.s
            .op(a, "discard", Attr::NoUnwind, self.s.t.void, 82, &[t]);
    }
    self.pair_leave(a);
    self.s.m.terminate(a, Term::Ret);
    self.abort = Some(a);
    a
}

/// The DXIL block a branch from IR block `from` to `to` goes to.
pub(super) fn edge(&mut self, from: usize, to: usize) -> usize {
    let target = self.block[to].expect("reachable");
    let preds = self.x.p.blocks[to]
        .preds
        .iter()
        .filter(|&&q| self.block[q].is_some())
        .count();
    // Back edges stay as they are: the exiting block is the latch.
    if preds < 2 || self.rpo[to] <= self.rpo[from] {
        return target;
    }
    let e = self.s.m.new_block();
    self.s.m.terminate(e, Term::Br(target));
    self.edges.insert((from, to), e);
    e
}

pub(super) fn fill_phis(&mut self) -> Result<(), Stop> {
    let p = self.x.p;
    // Lane-mask joins first (what an edge brings may ask for more joins,
    // of masks and of numbers): each edge's mask as the structure
    // tracked it, a constant or a scalar-built one included.
    let st = self.x.st;
    while let Some((v, b, i)) = self.pending_masks.pop() {
        let phi = &p.blocks[b].phis[i];
        let offset = p.blocks[b].offset;
        let args = st
            .phi_masks
            .get(&phi.value)
            .ok_or_else(|| unsupported(offset, "a lane-mask join of an untracked mask"))?;
        let mut incoming = Vec::new();
        for (n, &q) in p.blocks[b].preds.iter().enumerate() {
            // (a lifted query's header has no back edge left)
            if self.rq.by_header.contains_key(&b) && self.rq.skipped_blocks.contains(&q) {
                continue;
            }
            let Some(qb) = self.tail[q] else { continue };
            let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
            let x = self.boolean(args[n], qb).map_err(|w| unsupported(offset, w))?;
            incoming.push((x, qb));
        }
        self.s.m.set_phi(v, incoming);
    }
    // A join that only another join reads is read wherever that one is. Left
    // unmarked, a value without a DXIL form coming into it became zero without a
    // word (the looked-up tint of the material resolve programs, whose size
    // computation had no value, was zero in every lane that way).
    // shortcut: only with `VICTORY_STRICT_JOINS` set (the offline pack
    // listing sets it to count them): 40 programs that translate today
    // stop by name with it (vehicle paint pixel shaders at "the first
    // half of an interpolation", foliage mesh shaders); until those are
    // lowered they keep drawing with that zero.
    static STRICT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let strict = *STRICT.get_or_init(|| std::env::var_os("VICTORY_STRICT_JOINS").is_some());
    // A folded program (`crate::fold`) reads its EXEC pair as a number wherever the console
    // reads a first lane (`s_cmp_lg_u32 E.lo, 0`: which half holds the first lane). Where
    // that pair comes through a join that only a loop header's join reads, the zero above
    // said "no lane in the lower half" from the second iteration on: the read took the
    // upper half's first lane, and with no lane there a stale one. A word loop's counter
    // read so never moved (`ptfx_CS_lightAtlas_Sprite`: every wave of 32 sprites or fewer
    // ran to the iteration limit, 60-80 ms of the card each, and its lanes left without
    // their store). So there the joins of lane masks are read too, whatever the switch:
    // a mask has a DXIL form, the ballot of its lanes. (18 of the title's programs come
    // out otherwise: the particles' light atlas, the shadow masks, the water's volume
    // light, the scattering gather and the particle updates; all 26,084 still translate.)
    let folded = FOLDED.get();
    let mut work: Vec<Value> = if strict || folded {
        self.read_phis.iter().copied().collect()
    } else {
        Vec::new()
    };
    while let Some(v) = work.pop() {
        let Some(&(b, i)) = self.phi_at.get(&v) else {
            continue;
        };
        for &a in &p.blocks[b].phis[i].args {
            let taken = strict || st.masks.contains_key(&a) || st.highs.contains_key(&a);
            if taken && self.phi_at.contains_key(&a) && self.read_phis.insert(a) {
                work.push(a);
            }
        }
    }
    for (v, b, i) in std::mem::take(&mut self.data_phis) {
        let phi = &p.blocks[b].phis[i];
        let bit = phi.reg == Reg::Scc;
        // A join of numbers with dead registers (`dead`): the paths that bring those
        // never read the result, so they bring zero. Not for a join that is itself a
        // lane mask (a ballot gives that one as data).
        let st = self.x.st;
        let numbers = !bit
            && !st.masks.contains_key(&phi.value)
            && !st.highs.contains_key(&phi.value)
            && phi
                .args
                .iter()
                .any(|a| matches!(self.vals.get(a), Some(Val::I32(_))));
        let mut incoming = Vec::new();
        for (n, &q) in p.blocks[b].preds.iter().enumerate() {
            if self.rq.by_header.contains_key(&b) && self.rq.skipped_blocks.contains(&q) {
                continue;
            }
            let Some(qb) = self.tail[q] else { continue };
            let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
            let arg = phi.args[n];
            if self.read_phis.contains(&phi.value) && !self.vals.contains_key(&arg) {
                let _ = self.lazy_barycentric(arg);
                // A root parameter nothing read before the join (user
                // data is loaded on first use, in the entry block).
                if !self.vals.contains_key(&arg)
                    && let Some(&(param, dword)) = self.params.get(&arg)
                {
                    let val = self.user(param, dword);
                    self.vals.insert(arg, val);
                }
            }
            let x = match (self.vals.get(&arg).copied(), bit) {
                (Some(Val::I32(x)), false) | (Some(Val::Bit(x)), true) => x,
                (Some(Val::Missing(_)) | None, false)
                    if numbers && self.dead(arg, &mut Vec::new()) =>
                {
                    self.s.m.i32(0)
                }
                // A lane mask joined with numbers (a traversal that keeps its lanes' masks on
                // a stack with its node numbers): the mask comes as the number it is, the
                // ballot of its lanes where it is written.
                (Some(Val::Missing(_)) | None, false)
                    if self.read_phis.contains(&phi.value)
                        && self.mask_data == MaskData::Console
                        && (st.masks.contains_key(&arg) || st.highs.contains_key(&arg)) =>
                {
                    match self.mask_dword(arg) {
                        Ok(x) => x,
                        Err(why) => return Err(Stop::Retry(phi.value, why)),
                    }
                }
                // SCC of a mask operation ("some lane is left") joined with a scalar test:
                // the compiler branches around code that sets SCC and tests SCC after it,
                // the skip bringing "no lane" along. As data it is "some lane of the wave
                // has the bit" - right only if the wave took that skip together, as the
                // console does: a lane that skipped alone would bring "some lane" where the
                // console has the skipped code's SCC. So the branch must be one the wave
                // takes together; else its region is named for `emit`'s retry to widen it.
                (Some(Val::Missing(_)) | None, true)
                    if self.read_phis.contains(&phi.value)
                        && self.mask_data == MaskData::Console
                        && st.scc_some.contains_key(&arg) =>
                {
                    let per_lane = (!st.wide.contains(&q) || st.host_wide.contains(&q))
                        && matches!(st.exits[q], LaneExit::Branch { when, .. }
                            if !st.bools.support(when).iter().all(|a| matches!(a, Atom::Uniform(_))));
                    if per_lane {
                        for &other in p.blocks[b].preds.iter().filter(|&&o| o != q) {
                            need(other);
                        }
                        return Err(Stop::Retry(phi.value, LANE_MASK));
                    }
                    match self.scc_some(arg) {
                        Ok(x) => x,
                        Err(why) => return Err(Stop::Retry(phi.value, why)),
                    }
                }
                (Some(Val::Bit(_)), false) if self.read_phis.contains(&phi.value) => {
                    return Err(Stop::Retry(phi.value, "an SCC joined with SGPR values"));
                }
                (Some(Val::Missing(why)), _) if self.read_phis.contains(&phi.value) => {
                    return Err(Stop::Retry(phi.value, why));
                }
                _ if self.read_phis.contains(&phi.value) => {
                    return Err(Stop::Retry(phi.value, "a join of mismatched values"));
                }
                _ if bit => self.s.m.bool(false),
                _ => self.s.m.i32(0),
            };
            incoming.push((x, qb));
        }
        self.s.m.set_phi(v, incoming);
    }
    // A merged query's selector: which query brought each edge (none: a miss).
    for (midx, phi_v) in std::mem::take(&mut self.rq_merge_phis) {
        let mq = &self.rq.merged_queries[midx];
        let b = mq.merge_block;
        let mut incoming = Vec::new();
        for (n, &q) in p.blocks[b].preds.iter().enumerate() {
            if self.rq.by_header.contains_key(&b) && self.rq.skipped_blocks.contains(&q) {
                continue;
            }
            let Some(qb) = self.tail[q] else { continue };
            let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
            let tag = mq.pred_query[n].map_or(u32::MAX, |qi| qi as u32);
            incoming.push((self.s.m.i32(tag), qb));
        }
        self.s.m.set_phi(phi_v, incoming);
    }
    for (phi, incoming) in std::mem::take(&mut self.counters).into_values() {
        self.s.m.set_phi(phi, incoming);
    }
    Ok(())
}
}
