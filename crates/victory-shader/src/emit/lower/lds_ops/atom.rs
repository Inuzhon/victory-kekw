use super::*;

impl<'a> Lower<'a> {
pub(crate) fn atom(&mut self, atom: Atom, at: usize) -> Result<V, Why> {
    match atom {
        Atom::Lane(v) => self.lane_bits.get(&v).copied().ok_or_else(|| {
            self.lane_fail
                .get(&v)
                .copied()
                .unwrap_or("a lane mask from a carry")
        }),
        Atom::Uniform(v) => match self.get(v)? {
            Val::Bit(x) => Ok(x),
            Val::I32(x) => {
                let z = self.s.m.i32(0);
                Ok(self.s.m.cmp(at, pred::NE, x, z))
            }
            Val::Missing(w) => Err(w),
        },
        Atom::Phi(id) => {
            if let Some(&v) = self.mask_phis.get(&id) {
                return Ok(v);
            }
            let &(b, i) = self
                .phi_at
                .get(&id)
                .ok_or("a lane-mask join without a phi")?;
            let blk = self.block[b].ok_or("an unreachable join")?;
            let v = self.s.m.phi(blk, self.s.t.i1);
            self.mask_phis.insert(id, v);
            self.pending_masks.push((v, b, i));
            Ok(v)
        }
        // shortcut: "some lane of the quad is set" is taken as true: the
        // lanes it adds only feed derivatives, and exports keep their own
        // masks. Wrong if such a section had a side effect.
        Atom::Quad(_) => Ok(self.s.m.bool(true)),
        // The console's EXEC prologue selects the lanes with primitives.
        // Every DXIL geometry invocation has one of those primitives.
        Atom::Opaque(v) if self.geometry.as_ref().is_some_and(|s| s.primitive_masks.contains(&v)) => {
            Ok(self.s.m.bool(true))
        }
        // With console lanes, a mask held as a number is the console's:
        // the lane tests its own bit.
        Atom::Opaque(v) if self.console_lanes => {
            let hi = match self.pair_high(v) {
                Some(h) => Some(self.get(h)?),
                None => None,
            };
            let lo = self.get(v)?;
            let word = |w: Val| match w {
                Val::I32(x) => Ok(x),
                _ => Err("an opaque lane mask"),
            };
            let lo = word(lo)?;
            let hi = hi.map(word).transpose()?;
            Ok(self.lane_bit(at, lo, hi))
        }
        Atom::Constant(k) if self.console_lanes => {
            let lo = self.s.m.i32(k as u32);
            let hi = self.s.m.i32((k >> 32) as u32);
            Ok(self.lane_bit(at, lo, Some(hi)))
        }
        Atom::Opaque(_) => Err("an opaque lane mask"),
        Atom::Constant(_) => Err("a constant lane mask"),
    }
}

/// A console wave64 program in host waves of 32: the first console thread of this host wave
/// (0, 32, 64, ...). A GPU need not give a host wave consecutive thread indices (NVIDIA's
/// 8 x 8 groups), so each wave takes the next 32 from an LDS counter instead: every thread
/// zeroes it, the group meets, each wave's first lane adds 32 and the wave takes what it
/// found. Branch-free, in the entry block, which every thread runs.
pub(crate) fn wave_base(&mut self) -> Option<V> {
    let slot = self.halves.or(self.ticket)?;
    if let Some(v) = self.wave_base {
        return Some(v);
    }
    let (e, i32t) = (self.s.entry, self.s.t.i32);
    let w = self.s.wave_size.unwrap_or(32);
    let group: u32 = self.s.threads.map_or(w, |t| t.iter().product());
    let lds = self.s.lds();
    let k = self.s.m.i32(slot);
    let ptr = self.s.m.element(e, lds, k);
    let zero = self.s.m.i32(0);
    self.s.m.store(e, ptr, zero);
    if let (Some(first), StageIo::Cs(cs)) = (self.pairs, &self.x.native.io) {
        // the console waves' meeting counters too: thread n zeroes counter n (the last one
        // past them)
        let waves = cs.threads.iter().product::<u32>() / 64;
        let i32t = self.s.t.i32;
        let flat = self.s.op(e, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[]);
        let last = self.s.m.i32(waves - 1);
        let past = self.s.m.cmp(e, pred::IUGT, flat, last);
        let n = self.s.m.select(e, past, last, flat);
        let first = self.s.m.i32(first);
        let at = self.s.m.bin(e, Bin::Add, first, n);
        let ptr = self.s.m.element(e, lds, at);
        self.s.m.store(e, ptr, zero);
        self.pair_zero(e);
    }
    self.group_sync(e);
    let one = self.s.m.i32(1);
    let (sum, unsigned) = (self.s.m.i8(0), self.s.m.i8(1));
    let count = self.s.op(e, "waveActiveOp.i32", Attr::NoUnwind, i32t, 119, &[one, sum, unsigned]);
    let rank = self.s.op(e, "wavePrefixOp.i32", Attr::NoUnwind, i32t, 121, &[one, sum, unsigned]);
    let kw = self.s.m.i32(w);
    let full = self.s.m.cmp(e, pred::EQ, count, kw);
    let first = self.s.m.cmp(e, pred::EQ, rank, zero);
    let sixteen = self.s.m.i32(16);
    let high = self.s.m.bin(e, Bin::Shl, count, sixteen);
    let take = self.s.m.select(e, full, kw, high);
    let add = self.s.m.select(e, first, take, zero);
    let ptr = self.s.m.element(e, lds, k);
    let old = self.s.m.atomic(e, Rmw::Add, ptr, add);
    let found = self.s.op(e, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[old]);
    let low_mask = self.s.m.i32(0xffff);
    let low = self.s.m.bin(e, Bin::And, found, low_mask);
    let past = self.s.m.bin(e, Bin::LShr, found, sixteen);
    let blocks = self.s.m.i32(group / w * w);
    let tail = self.s.m.bin(e, Bin::Add, blocks, past);
    let base = self.s.m.select(e, full, low, tail);
    self.s.flags |= flags::WAVE_OPS;
    self.wave_base = Some(base);
    self.wave_rank = Some(rank);
    Some(base)
}

/// The console thread index of this thread in the group: `wave_base` plus the host lane
/// (host waves of 32), else the wave's first thread index rounded down plus the lane.
pub(crate) fn console_thread(&mut self) -> V {
    let (e, i32t) = (self.s.entry, self.s.t.i32);
    if let Some(base) = self.wave_base() {
        let rank = self.wave_rank.expect("made with the base");
        return self.s.m.bin(e, Bin::Add, base, rank);
    }
    let lane = self.s.op(e, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
    let flat = self.s.op(e, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[]);
    let first = self.s.op(e, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[flat]);
    let wave = self.s.wave_size.unwrap_or(32);
    let mask = self.s.m.i32(!(wave - 1));
    let base = self.s.m.bin(e, Bin::And, first, mask);
    self.s.m.bin(e, Bin::Add, base, lane)
}

/// This thread's console lane (0..63): its relabelled thread index (`thread_id`), whose host
/// wave holds a 32-aligned run of console lanes. Without `exchange` or `halves`: the host lane.
pub(crate) fn console_lane(&mut self) -> V {
    if let Some(v) = self.clane {
        return v;
    }
    let (e, i32t) = (self.s.entry, self.s.t.i32);
    let cl = if self.exchange.is_none() && self.halves.is_none() {
        if self.s.mesh.is_some() {
            self.lane_index()
        } else {
            self.s.flags |= flags::WAVE_OPS;
            self.s.op(e, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[])
        }
    } else {
        let f = self.console_thread();
        let k63 = self.s.m.i32(63);
        self.s.flags |= flags::WAVE_OPS;
        self.s.m.bin(e, Bin::And, f, k63)
    };
    self.clane = Some(cl);
    cl
}
}
