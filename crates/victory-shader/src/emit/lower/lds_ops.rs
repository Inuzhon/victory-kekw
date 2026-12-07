use super::*;

impl<'a> Lower<'a> {
pub(super) fn atom(&mut self, atom: Atom, at: usize) -> Result<V, Why> {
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
pub(super) fn wave_base(&mut self) -> Option<V> {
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
pub(super) fn console_thread(&mut self) -> V {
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
pub(super) fn console_lane(&mut self) -> V {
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

/// With console waves meeting on their own: the ballots of the lane masks `inst` reads as
/// numbers, and "some lane" of the SCC it reads, exchanged before its own code is lowered.
/// Their meetings start new blocks ([`Self::meet`]), and an instruction's code goes on in
/// the block it began in; made here, its code finds them made. What fails here fails
/// again, and is told, where the instruction reads it.
pub(super) fn exchange_first(&mut self, inst: &Inst) {
    let needs = NEEDS.with_borrow(|n| n.clone());
    let st = self.x.st;
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let ops: Vec<Operand> = match &inst.fields {
        Fields::Sop { src, .. } => src.clone(),
        Fields::Valu(v) => v.src.clone(),
        _ => Vec::new(),
    };
    for op in ops {
        let Operand::Scalar { code, .. } = op else { continue };
        if code == NULL {
            continue;
        }
        for c in [code, code + 1] {
            if let Some(v) = inst.read(Reg::S(c)).filter(|&v| is_mask(v)) {
                let lo = st.highs.get(&v).copied().unwrap_or(v);
                if !self.ballots.contains_key(&lo) {
                    let _ = self.mask_dword(v);
                }
            }
        }
    }
    if let Some(v) = inst.read(Reg::Scc)
        && st.scc_some.contains_key(&v)
        && matches!(self.vals.get(&v), None | Some(Val::Missing(_)))
        && let Ok(x) = self.scc_some(v)
    {
        self.vals.insert(v, Val::Bit(x));
    }
    NEEDS.with_borrow_mut(|n| *n = needs);
}

/// The two host waves of this thread's console wave meet: what either wrote to LDS
/// before is seen by both after. A group barrier with an LDS fence; with
/// [`with_pair_meetings`], the console wave's own meeting ([`Self::meet_pair`], in
/// `pair.rs`: the first lane of each host wave counts it in on the console wave's LDS
/// counter, two a meeting, and the wave reads the counter until it reaches the next even
/// number, at most [`MEETING_POLLS`] times). (The first form counted each of the 64 lanes
/// in with an atomic and polled with an atomic per lane: 11.9 ms a frame for
/// `CS_DefragHeap_ComputeRelocations` alone, run 184458.) The code after it is in a new
/// block ([`Self::cur`]). With console waves meeting on their own, what comes back says
/// whether the other half was not met because it had left the program: what it wrote
/// for this meeting is old ([`Self::zero_if_absent`]).
pub(super) fn meet(&mut self) -> Option<V> {
    if self.pairs.is_none() {
        let c = self.cur;
        self.group_sync(c);
        return None;
    }
    self.meet_pair()
}

/// With `pairs`: the LDS dword of this console wave's meeting counter (made in the entry
/// block).
pub(super) fn meeting_index(&mut self) -> V {
    if let Some(v) = self.meeting {
        return v;
    }
    let first = self.pairs.expect("console waves meeting on their own");
    let e = self.s.entry;
    let thread = self.console_thread();
    let six = self.s.m.i32(6);
    let wave = self.s.m.bin(e, Bin::LShr, thread, six);
    let base = self.s.m.i32(first);
    let v = self.s.m.bin(e, Bin::Add, base, wave);
    self.meeting = Some(v);
    v
}

/// With `pairs`: the first dword of this console wave's exchange buffer for the next
/// meeting. Each console wave has two buffers of four dwords past the counters (the lower
/// half's two, then the upper half's), taken in turn by the count of meetings: a half
/// writes one only after the meeting that the other half's reads of it came before, so an
/// exchange is one meeting. (Both halves meet as often; between two of its meetings a half
/// finds the counter at twice its meetings, or one more.)
pub(super) fn exchange_dword(&mut self) -> V {
    let c = self.cur;
    let counter = self.meeting_index();
    let lds = self.s.lds();
    let ptr = self.s.m.element(c, lds, counter);
    let now = self.s.m.load(c, ptr);
    let i32t = self.s.t.i32;
    let now = self.s.op(c, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[now]);
    self.s.flags |= flags::WAVE_OPS;
    let (one, two) = (self.s.m.i32(1), self.s.m.i32(2));
    let met = self.s.m.bin(c, Bin::LShr, now, one);
    let buffer = self.s.m.bin(c, Bin::And, met, one);
    let at = self.s.m.bin(c, Bin::Shl, buffer, two);
    let base = match self.pair_base {
        Some(v) => v,
        None => {
            let (e, waves) = (self.s.entry, self.pair_waves);
            let thread = self.console_thread();
            let (six, three) = (self.s.m.i32(6), self.s.m.i32(3));
            let wave = self.s.m.bin(e, Bin::LShr, thread, six);
            let eight = self.s.m.bin(e, Bin::Shl, wave, three);
            let first = self.s.m.i32(self.pairs.expect("pairs") + waves);
            let v = self.s.m.bin(e, Bin::Add, first, eight);
            self.pair_base = Some(v);
            v
        }
    };
    self.s.m.bin(c, Bin::Add, base, at)
}

/// With `pairs`: each host wave gives the values `mine` (each the same in all its lanes,
/// two at most) for its half; all get (lower half's, upper half's) of each, after one
/// meeting.
pub(super) fn exchange_pairs(&mut self, mine: &[V]) -> Vec<(V, V)> {
    debug_assert!(mine.len() <= 2);
    let at = self.exchange_dword();
    let c = self.cur;
    let cl = self.console_lane();
    let (five, one) = (self.s.m.i32(5), self.s.m.i32(1));
    let half = self.s.m.bin(c, Bin::LShr, cl, five);
    let half = self.s.m.bin(c, Bin::Shl, half, one);
    let own = self.s.m.bin(c, Bin::Add, at, half);
    let lds = self.s.lds();
    for (w, &x) in mine.iter().enumerate() {
        let k = self.s.m.i32(w as u32);
        let dword = self.s.m.bin(c, Bin::Add, own, k);
        let ptr = self.s.m.element(c, lds, dword);
        self.s.m.store(c, ptr, x);
    }
    let absent = self.meet();
    let c = self.cur;
    let two = self.s.m.i32(2);
    let (zero, one) = (self.s.m.i32(0), self.s.m.i32(1));
    (0..mine.len())
        .map(|w| {
            let k = self.s.m.i32(w as u32);
            let lo = self.s.m.bin(c, Bin::Add, at, k);
            let hi = self.s.m.bin(c, Bin::Add, lo, two);
            let (p0, p1) = (self.s.m.element(c, lds, lo), self.s.m.element(c, lds, hi));
            let (lo, hi) = (self.s.m.load(c, p0), self.s.m.load(c, p1));
            // (a half that left before the meeting gives 0, as lanes that left do)
            (self.zero_if_absent(absent, zero, lo), self.zero_if_absent(absent, one, hi))
        })
        .collect()
}

/// The LDS dwords a compute program initialises for accumulation ([`lds_init_hoists`]),
/// stored with their starting values by every thread first thing, then a group barrier:
/// every thread of the group is still here, before any other LDS access.
pub(super) fn hoist_lds_inits(&mut self) {
    let StageIo::Cs(cs) = self.x.native.io else {
        return;
    };
    if self.s.mesh.is_some() || !lds_init_hoist_on() {
        return;
    }
    let inits = lds_init_hoists(self.x.p, cs.lds_bytes() / 4);
    if inits.is_empty() {
        return;
    }
    let e = self.s.entry;
    let lds = self.s.lds();
    for (dword, value) in inits {
        let (at, k) = (self.s.m.i32(dword), self.s.m.i32(value));
        let ptr = self.s.m.element(e, lds, at);
        self.s.m.store(e, ptr, k);
    }
    self.group_sync(e);
}

/// A group barrier with an LDS fence in `block`.
pub(super) fn group_sync(&mut self, block: usize) {
    #[cfg(test)]
    {
        self.group_barriers += 1;
    }
    let mode = self.s.m.i32(meeting_mode());
    let void = self.s.t.void;
    self.s.op(block, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
}

/// Every thread of the group runs the IR block now being lowered.
pub(super) fn reached_by_group(&self) -> bool {
    self.group_all.get(self.cur_ir).copied().unwrap_or(false)
}

/// Both halves of each console wave run `block` (a wave-wide branch counts; the other
/// console wave of the group need not).
pub(super) fn both_halves(&self, block: usize) -> bool {
    self.wave_all.get(block).copied().unwrap_or(false)
}

/// A group barrier when every thread arrives, otherwise a meet of this console wave's two
/// halves. A meet in a block a half does not run is refused: the wait would not finish.
pub(super) fn order_waves(&mut self, block: usize, everyone: bool) -> usize {
    // A meet or a group barrier ends a run of reads: the next access orders again.
    self.lds_run = None;
    let done = if !self.half_meet || everyone {
        #[cfg(test)]
        self.group_sync_blocks.push(self.cur_ir);
        self.group_sync(block);
        block
    } else if !self.both_halves(self.cur_ir) {
        if self.meet_refuse.is_none() {
            need(self.cur_ir);
            self.meet_refuse = Some("a half-meet where not every lane runs");
        }
        block
    } else {
        self.half_meet_at(block)
    };
    if block == self.cur {
        self.cur = done;
    }
    self.sync_block = done;
    done
}

/// 人脸重定位的 128 线程组按每个 32-lane Wave 独立会合；这里生成该 Wave 的等待块。
/// One visit of this console wave, in its own pair of LDS dwords, with its own wait block.
/// The first lane of each half publishes the next count; the other half reads that dword
/// until the count has reached this visit. A later visit of a loop does not reuse the count.
pub(super) fn half_meet_at(&mut self, block: usize) -> usize {
    if self.meets >= self.meet_cap {
        if self.meet_refuse.is_none() {
            self.meet_refuse = Some("more half-meets than the group memory holds");
        }
        return block;
    }
    let site = self.meets;
    self.meets += 1;
    #[cfg(test)]
    {
        self.half_meet_count += 1;
    }
    let thread = self.console_thread();
    let sixty3 = self.s.m.i32(63);
    let in_wave = self.s.m.bin(block, Bin::And, thread, sixty3);
    let five = self.s.m.i32(5);
    let half = self.s.m.bin(block, Bin::LShr, in_wave, five);
    let six = self.s.m.i32(6);
    let wave = self.s.m.bin(block, Bin::LShr, thread, six);
    let per = self.s.m.i32(2 * self.meet_waves);
    let site_v = self.s.m.i32(site);
    let wave_pair = self.s.m.bin(block, Bin::Mul, site_v, per);
    let two = self.s.m.i32(2);
    let base = self.s.m.i32(self.meet_base);
    let at_wave = self.s.m.bin(block, Bin::Add, base, wave_pair);
    let wave_off = self.s.m.bin(block, Bin::Mul, wave, two);
    let at_wave = self.s.m.bin(block, Bin::Add, at_wave, wave_off);
    let index = self.s.m.bin(block, Bin::Add, at_wave, half);
    let one = self.s.m.i32(1);
    let flipped = self.s.m.bin(block, Bin::Xor, half, one);
    let other = self.s.m.bin(block, Bin::Add, at_wave, flipped);
    let thirty1 = self.s.m.i32(31);
    let lane_in_half = self.s.m.bin(block, Bin::And, in_wave, thirty1);
    let zero = self.s.m.i32(0);
    let first = self.s.m.cmp(block, pred::EQ, lane_in_half, zero);
    // Publish on this half's dword, then wait on the other half's. One lane of the
    // half does each: the other lanes take that lane's value. A plain load waits,
    // so the publisher is the only writer of its dword.
    let (yes, no, join) = (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
    self.s.m.terminate(block, Term::CondBr(first, yes, no));
    let lds = self.s.lds();
    let mine = self.s.m.element(yes, lds, index);
    let old_yes = self.s.m.atomic(yes, Rmw::Add, mine, one);
    self.s.m.terminate(yes, Term::Br(join));
    self.s.m.terminate(no, Term::Br(join));
    let i32t = self.s.t.i32;
    let old = self.s.m.phi(join, i32t);
    self.s.m.set_phi(old, vec![(old_yes, yes), (zero, no)]);
    let shared = self.s.op(join, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[old]);
    self.s.flags |= flags::WAVE_OPS;
    let generation = self.s.m.bin(join, Bin::Add, shared, one);
    let (wait, done) = (self.s.m.new_block(), self.s.m.new_block());
    self.s.m.terminate(join, Term::Br(wait));
    let polls = self.s.m.phi(wait, i32t);
    let (lyes, lno, ljoin) = (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
    self.s.m.terminate(wait, Term::CondBr(first, lyes, lno));
    let theirs = self.s.m.element(lyes, lds, other);
    let seen_yes = self.s.m.load_volatile(lyes, theirs);
    self.s.m.terminate(lyes, Term::Br(ljoin));
    self.s.m.terminate(lno, Term::Br(ljoin));
    let seen_lane = self.s.m.phi(ljoin, i32t);
    self.s.m.set_phi(seen_lane, vec![(seen_yes, lyes), (zero, lno)]);
    let seen = self.s.op(ljoin, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[seen_lane]);
    let ready = self.s.m.cmp(ljoin, pred::IUGE, seen, generation);
    let polled = self.s.m.bin(ljoin, Bin::Add, polls, one);
    self.s.m.terminate(ljoin, Term::CondBr(ready, done, wait));
    let start = self.s.m.i32(0);
    self.s.m.set_phi(polls, vec![(start, join), (polled, ljoin)]);
    self.cur = done;
    let who = self.tally_lane(done);
    let guarded = self.begin_guarded(Some(who));
    let here = self.cur;
    self.lds_tally(here, 0, one);
    self.lds_tally(here, 1, polled);
    self.end_guarded(guarded, &[]);
    let after = self.cur;
    // The rest of this instruction was aimed at the block the meet closed.
    self.s.m.continues(block, after);
    after
}

/// Thread 0 of the group: wave 0, half 0, its first lane.
pub(super) fn tally_lane(&mut self, block: usize) -> V {
    let thread = self.console_thread();
    let zero = self.s.m.i32(0);
    self.s.m.cmp(block, pred::EQ, thread, zero)
}

/// Thread 0 adds `value` into tally dword `slot` (0 meetings, 1 polls, 2 wait atomics).
pub(super) fn lds_tally(&mut self, block: usize, slot: u32, value: V) {
    let lds = self.s.lds();
    let idx = self.s.m.i32(self.meet_tally + slot);
    let ptr = self.s.m.element(block, lds, idx);
    let _ = self.s.m.atomic(block, Rmw::Add, ptr, value);
}

/// Adds this group's tally into the counter UAV and clears it, so a second
/// return from the same group adds nothing.
pub(super) fn flush_meet_totals(&mut self) {
    let Some(h) = self.meet_uav else {
        return;
    };
    let who = self.tally_lane(self.cur);
    let guarded = self.begin_guarded(Some(who));
    let block = self.cur;
    let lds = self.s.lds();
    let i32t = self.s.t.i32;
    let iu = self.s.m.undef(i32t);
    let add = self.s.m.i32(0);
    let zero = self.s.m.i32(0);
    for slot in 0..3u32 {
        let idx = self.s.m.i32(self.meet_tally + slot);
        let ptr = self.s.m.element(block, lds, idx);
        let value = self.s.m.load(block, ptr);
        let at = self.s.m.i32(slot * 4);
        self.s.op(
            block,
            "atomicBinOp.i32",
            Attr::NoUnwind,
            i32t,
            78,
            &[h, add, at, iu, iu, value],
        );
        self.s.m.store(block, ptr, zero);
    }
    self.end_guarded(guarded, &[]);
}

/// Zeroes the meet table. Every thread runs it, then one group barrier, before any meet.
pub(super) fn zero_meet_slots(&mut self) {
    if self.meet_cap == 0 {
        return;
    }
    let n = self.meet_cap * 2 * self.meet_waves.max(1) + 3;
    let entry = self.s.entry;
    let (head, done) = (self.s.m.new_block(), self.s.m.new_block());
    self.s.m.terminate(entry, Term::Br(head));
    let i = self.s.m.phi(head, self.s.t.i32);
    let base = self.s.m.i32(self.meet_base);
    let idx = self.s.m.bin(head, Bin::Add, base, i);
    let lds = self.s.lds();
    let ptr = self.s.m.element(head, lds, idx);
    let zero = self.s.m.i32(0);
    self.s.m.store(head, ptr, zero);
    let one = self.s.m.i32(1);
    let next = self.s.m.bin(head, Bin::Add, i, one);
    let last = self.s.m.i32(n);
    let more = self.s.m.cmp(head, pred::IULT, next, last);
    self.s.m.terminate(head, Term::CondBr(more, head, done));
    let start = self.s.m.i32(0);
    self.s.m.set_phi(i, vec![(start, entry), (next, head)]);
    self.group_sync(done);
    self.s.entry = done;
}

/// `exchange`: each host wave gives `mine` (the same in all its lanes) for its half; both get
/// (lower half's, upper half's). A group with no upper half gets 0 for it. The halves
/// meet ([`Self::meet`]): the results are in [`Self::cur`], which may be a new block;
/// with console waves meeting on their own, only where the code is being lowered
/// (`at` is [`Self::cur`]).
pub(super) fn exchange_halves(&mut self, at: usize, mine: V) -> Result<(V, V), Why> {
    self.sync_block = at;
    let Some((slot, small, _)) = self.exchange.as_ref().map(|(a, b, _)| (*a, *b, ())) else {
        let z = self.s.m.i32(0);
        return Ok((mine, z));
    };
    if small {
        let z = self.s.m.i32(0);
        return Ok((mine, z));
    }
    if self.local {
        // each host wave on its own: its half holds `mine`, the other nothing
        let cl = self.console_lane();
        let (k32, z) = (self.s.m.i32(32), self.s.m.i32(0));
        let upper = self.s.m.cmp(at, pred::IUGE, cl, k32);
        let lo = self.s.m.select(at, upper, z, mine);
        let hi = self.s.m.select(at, upper, mine, z);
        return Ok((lo, hi));
    }
    if self.pairs.is_some() {
        if at == self.cur {
            return Ok(self.exchange_pairs(&[mine])[0]);
        }
        // The meeting would split a block lowered already. Where that block is one every
        // thread of the group runs once ([`Self::group_blocks`]: e.g. a ballot in the block
        // before a skip that only the first lane takes, read there by `s_bcnt1`), every
        // console wave is there: the group barriers of the exchange below wait for no one
        // who does not come, and each console wave has its own pair of dwords.
        let ir = (0..self.tail.len()).find(|&b| self.tail[b] == Some(at));
        let whole_group = ir.is_some_and(|b| self.group_blocks.as_ref().is_some_and(|g| g.get(b).copied().unwrap_or(false)));
        if !whole_group {
            return Err("a lane mask exchanged after its block, in a group of several console waves");
        }
    }
    // the pair of dwords of this thread's console wave: its half's, then both
    let (lds, pair) = self.exchange_storage(at, slot, 2);
    let cl = self.console_lane();
    let five = self.s.m.i32(5);
    let half = self.s.m.bin(at, Bin::LShr, cl, five);
    let index = self.s.m.bin(at, Bin::Add, pair, half);
    let ptr = self.s.m.element(at, lds, index);
    self.s.m.store(at, ptr, mine);
    let at = self.order_waves(at, self.reached_by_group());
    let one = self.s.m.i32(1);
    let k1 = self.s.m.bin(at, Bin::Add, pair, one);
    let p0 = self.s.m.element(at, lds, pair);
    let p1 = self.s.m.element(at, lds, k1);
    let lo = self.s.m.load(at, p0);
    let hi = self.s.m.load(at, p1);
    // the slots are written again only after every thread read them
    let _at = self.order_waves(at, self.reached_by_group());
    Ok((lo, hi))
}

/// Keep lane reads and reductions at distinct static sites from overwriting one another.
/// A lane broadcast needs one word per console wave, a pair of partial results needs two.
pub(super) fn exchange_storage(&mut self, at: usize, slot: u32, words_per_wave: u32) -> (V, V) {
    let pair = self.exchange_pair(slot);
    let threads = self.s.threads.expect("compute exchange").iter().product::<u32>();
    let words = words_per_wave * threads.div_ceil(64);
    if self.s.lds_dwords + self.private_exchange_dwords + words > HOST_LDS_DWORDS {
        return (self.s.lds(), pair);
    }
    let ty = self.s.m.array(words, self.s.t.i32);
    let lds = self.s.m.global(&format!("wave_exchange_{}", self.private_exchange_dwords), ty, 3);
    self.private_exchange_dwords += words;
    let base = self.s.m.i32(slot);
    let mut index = self.s.m.bin(at, Bin::Sub, pair, base);
    if words_per_wave == 1 {
        let one = self.s.m.i32(1);
        index = self.s.m.bin(at, Bin::LShr, index, one);
    }
    (lds, index)
}

/// The first of the two exchange dwords of this thread's console wave (made in the entry
/// block): a group of several console waves has a pair for each.
pub(super) fn exchange_pair(&mut self, slot: u32) -> V {
    if let Some(v) = self.pair {
        return v;
    }
    let e = self.s.entry;
    let thread = self.console_thread();
    let six = self.s.m.i32(6);
    let wave = self.s.m.bin(e, Bin::LShr, thread, six);
    let one = self.s.m.i32(1);
    let twice = self.s.m.bin(e, Bin::Shl, wave, one);
    let base = self.s.m.i32(slot);
    let v = self.s.m.bin(e, Bin::Add, base, twice);
    self.pair = Some(v);
    v
}

/// The console's decision of the branch closing IR block `b`, which the wave takes
/// together ([`Structured::wide`]): `when` is the lane's own bit, and the branch is taken
/// when some lane's `when` holds (`execnz`, `vccnz`, SCC of a mask operation set) or
/// when every lane's does (`execz`, `vccz`, that SCC clear), [`Structured::wave_any`].
/// Each host wave asks its lanes and the halves exchange the answers, so both go the
/// same way and can meet again inside the branch.
/// SCC of a mask operation as data ([`Structured::scc_some`]): whether some lane of the
/// console wave has its bit of the result, asked where the operation stands. The lanes
/// that are elsewhere have no bit (the result is ANDed with EXEC or is EXEC), so with
/// the console's waves the host wave's answer is the console's; two host waves of 32
/// exchange theirs, which needs every lane there.
pub(super) fn scc_some(&mut self, scc: Value) -> Result<V, Why> {
    let &m = self.x.st.scc_some.get(&scc).ok_or(LANE_MASK)?;
    // (not for a console wave cut into host waves that do not exchange)
    if !self.console_lanes || self.local || self.exchange.is_none() && self.halves.is_some() {
        return Err(LANE_MASK);
    }
    let made = self.def_block.get(&scc).copied();
    let at = match made {
        None => self.s.entry,
        Some(b) if b == self.cur_ir => self.cur,
        Some(b) => self.tail[b].ok_or("a lane mask written after its use")?,
    };
    let mut bit = self.boolean(m, at)?;
    if let Some(active) = self.partial_active {
        bit = self.s.m.bin(at, Bin::And, bit, active);
    }
    let (i1t, i32t) = (self.s.t.i1, self.s.t.i32);
    let some = self.s.op(at, "waveAnyTrue", Attr::NoUnwind, i1t, 113, &[bit]);
    self.s.flags |= flags::WAVE_OPS;
    if !self.exchange.as_ref().is_some_and(|e| !e.1) {
        return Ok(some);
    }
    if !made.is_none_or(|b| self.all_lanes(b)) {
        need(made.unwrap_or(0));
        return Err(DIVERGENT_MASK_EXCHANGE);
    }
    let some = self.s.m.cast(at, Cast::ZExt, some, i32t);
    let (lo, hi) = self.exchange_halves(at, some)?;
    // (the halves met: on in a new block)
    let at = self.sync_block;
    let both = self.s.m.bin(at, Bin::Or, lo, hi);
    let z = self.s.m.i32(0);
    Ok(self.s.m.cmp(at, pred::NE, both, z))
}

/// LDS (thread-group shared memory) and `ds_swizzle`.
pub(super) fn ds(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
    let Fields::Ds {
        dst,
        addr,
        data,
        offset0,
        offset1,
        gds,
    } = &inst.fields
    else {
        unreachable!()
    };
    if *gds {
        return Err("GDS");
    }
    let name = inst.name();
    if name == "ds_nop" {
        return Ok(());
    }
    // Lanes past a DispatchX count neither read nor write LDS; a swizzle or
    // permute moves registers only, under its own guard.
    let guard = if name == "ds_swizzle_b32" || name.contains("permute") {
        self.guard(b, i)?
    } else {
        self.effect_guard(b, i)?
    };
    let c = self.cur;
    let offset = u32::from(*offset0) | u32::from(*offset1) << 8;
    let dst_reg = match dst {
        Some(Operand::Vector { reg, .. }) => Some(*reg),
        _ => None,
    };
    if name == "ds_permute_b32" {
        // Each active lane sends `data` to the lane its address plus the
        // offset names in dwords, within its 32-lane half (RDNA2 ISA
        // section 10.4.4: in Wave64 mode the permute executes as two
        // independent 32-lane halves 0..31 and 32..63); 0 where no active
        // lane sends.
        self.cross_lane(false)?;
        let a = self.vgprs(inst, addr.as_ref().ok_or("a permute address")?, 1)?[0];
        let x = self.vgprs(inst, data.first().ok_or("a permute source")?, 1)?[0];
        let me = self.lane_index();
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let (o, two, k31, z) = (k(self, offset), k(self, 2), k(self, 31), k(self, 0));
        let at = self.s.m.bin(c, Bin::Add, a, o);
        let to = self.s.m.bin(c, Bin::LShr, at, two);
        let mut to = self.s.m.bin(c, Bin::And, to, k31);
        let host_wave64 = self.s.wave_size == Some(64);
        if host_wave64 {
            let hi = k(self, !31);
            let base = self.s.m.bin(c, Bin::And, me, hi);
            to = self.s.m.bin(c, Bin::Or, base, to);
        }
        let on = guard.unwrap_or_else(|| self.s.m.bool(true));
        let i32t = self.s.t.i32;
        let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
        let ballot = self
            .s
            .op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[on]);
        let (lo, hi) = (
            self.s.m.extract(c, ballot, 0),
            self.s.m.extract(c, ballot, 1),
        );
        let off = self.s.m.bool(false);
        let mut r = z;
        let lanes = if host_wave64 { 64 } else { 32 };
        for src in 0..lanes {
            let ks = k(self, src);
            let word = if src < 32 { lo } else { hi };
            let bit = k(self, 1u32 << (src & 31));
            let m = self.s.m.bin(c, Bin::And, word, bit);
            let running = self.s.m.cmp(c, pred::NE, m, z);
            let t = self.read_lane(to, ks);
            let v = self.read_lane(x, ks);
            let eq = self.s.m.cmp(c, pred::EQ, t, me);
            let hit = self.s.m.select(c, running, eq, off);
            r = self.s.m.select(c, hit, v, r);
        }
        let reg = dst_reg.ok_or("a permute result")?;
        self.write(inst, Reg::V(reg), r, guard);
        return Ok(());
    }
    if name == "ds_swizzle_b32" {
        // Bit 15 set: each lane of a quad picks a lane of it; else lanes
        // of each group of 32 combine their index with and/or/xor masks.
        let quad = offset & 0x8000 != 0
            || offset & 0x1C == 0x1C && offset & 0x380 == 0 && offset >> 10 & 0x1F < 4;
        // Mesh: host quads are threads 4n..4n+3 of a 1D group, as the
        // console's, so quad-local swizzles read through quad operations.
        let mesh_quad = self.s.mesh.is_some() && quad;
        if !mesh_quad {
            self.cross_lane(quad)?;
        }
        // The source sits in the address field.
        let x = self.vgprs(inst, addr.as_ref().ok_or("a swizzle source")?, 1)?[0];
        let lane = self.lane_index();
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let src = if offset & 0x8000 != 0 {
            let (three, one) = (k(self, 3), k(self, 1));
            let sel = self.s.m.bin(c, Bin::And, lane, three);
            let sh = self.s.m.bin(c, Bin::Shl, sel, one);
            let pattern = k(self, offset & 0xFF);
            let pick = self.s.m.bin(c, Bin::LShr, pattern, sh);
            let pick = self.s.m.bin(c, Bin::And, pick, three);
            let not3 = k(self, !3);
            let base = self.s.m.bin(c, Bin::And, lane, not3);
            self.s.m.bin(c, Bin::Or, base, pick)
        } else {
            let and = k(self, offset & 0x1F | !0x1F);
            let or = k(self, offset >> 5 & 0x1F);
            let xor = k(self, offset >> 10 & 0x1F);
            let t = self.s.m.bin(c, Bin::And, lane, and);
            let t = self.s.m.bin(c, Bin::Or, t, or);
            self.s.m.bin(c, Bin::Xor, t, xor)
        };
        let quad_lanes = self.helpers_read(quad).then(|| {
            if offset & 0x8000 != 0 {
                [0, 1, 2, 3].map(|i| (offset >> (2 * i) & 3) as u8)
            } else {
                [0, 1, 2, 3].map(|i| ((i & offset | offset >> 5 & 3) ^ offset >> 10 & 3) as u8 & 3)
            }
        });
        let src_ok = self.src_lane_active(src, guard, mesh_quad, quad_lanes);
        let mut r = if mesh_quad {
            self.quad_pick(x, src)
        } else if let Some(lanes) = quad_lanes {
            self.quad_read(x, lanes)
        } else {
            let safe_src = match src_ok {
                Some(ok) => self.s.m.select(c, ok, src, lane),
                None => src,
            };
            self.read_lane(x, safe_src)
        };
        if let Some(ok) = src_ok {
            let zero = k(self, 0);
            r = self.s.m.select(c, ok, r, zero);
        }
        let reg = dst_reg.ok_or("a swizzle result")?;
        self.write(inst, Reg::V(reg), r, guard);
        return Ok(());
    }
    if name == "ds_bpermute_b32" {
        // RDNA2 ISA section 10.4.4: gather within the caller's 32-lane half.
        // An inactive source yields zero.
        self.cross_lane(false)?;
        let at = self.vgprs(inst, addr.as_ref().ok_or("a permute address")?, 1)?[0];
        let x = self.vgprs(inst, data.first().ok_or("a permute source")?, 1)?[0];
        let o = self.s.m.i32(offset);
        let at = self.s.m.bin(c, Bin::Add, at, o);
        let two = self.s.m.i32(2);
        let src = self.s.m.bin(c, Bin::LShr, at, two);
        let mask = self.s.m.i32(31);
        let local = self.s.m.bin(c, Bin::And, src, mask);
        let lane = self.lane_index();
        let zero = self.s.m.i32(0);
        let live = guard.unwrap_or_else(|| self.s.m.bool(true));
        let four = self.s.m.named_struct("dx.types.fouri32", vec![self.s.t.i32; 4]);
        let ballot = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[live]);
        let low = self.s.m.extract(c, ballot, 0);
        let (source, active) = if self.s.wave_size == Some(64) {
            let half_bit = self.s.m.i32(32);
            let half = self.s.m.bin(c, Bin::And, lane, half_bit);
            let upper = self.s.m.cmp(c, pred::NE, half, zero);
            let high = self.s.m.extract(c, ballot, 1);
            (
                self.s.m.bin(c, Bin::Or, local, half),
                self.s.m.select(c, upper, high, low),
            )
        } else {
            (local, low)
        };
        let one = self.s.m.i32(1);
        let bit = self.s.m.bin(c, Bin::Shl, one, local);
        let selected = self.s.m.bin(c, Bin::And, active, bit);
        let active = self.s.m.cmp(c, pred::NE, selected, zero);
        // WaveReadLaneAt requires an active source even when its result is discarded.
        let source = self.s.m.select(c, active, source, lane);
        let value = self.read_lane(x, source);
        let r = self.s.m.select(c, active, value, zero);
        let reg = dst_reg.ok_or("a permute result")?;
        self.write(inst, Reg::V(reg), r, guard);
        return Ok(());
    }
    if self.s.lds_dwords == 0 {
        return Err("LDS the program does not allocate");
    }
    let a = self.vgprs(inst, addr.as_ref().ok_or("an LDS address")?, 1)?[0];
    // shortcut: LDS addresses are taken as dword-aligned.
    // Outside the program's shared memory the console reads 0 and drops writes; group-shared
    // memory of the host is undefined there (and behind the program's dwords lie ours).
    // So: the dword's place, and whether it is inside (`None`: not asked; the place is then
    // taken as inside, as before 2026-11-27, `VICTORY_LDS_BOUNDS=0`). A place outside is
    // given as the last dword inside: reads of it are replaced by 0, writes left out.
    // Seen in `CS_SortRayTiles` (the cloud pass's sort of its ray tiles, 256 threads a group):
    // a counting sort over 256 bins in LDS, the bin a thread clears and reads addressed by
    // its number in the whole dispatch. Of the 32 groups dispatched only the first has
    // entries of its own to sort; the 31 others clear and read at up to 32 KiB behind their
    // 2.5 KiB.
    // (The squares of clear sky that show in clouds for a second or two after a cut are not
    // this: they were there with and without the bounds, captures cloud3 and cloud4 of
    // 2026-11-27. The list those captures hold, 7,200 dwords, is two lists of 3,600 one
    // behind the other, the tiles with cloud in them and those without; all 3,680 tiles of
    // the frame were in it once each in cloud4.)
    let limit = if lds_bounds() && !(self.s.mesh.is_some() && lds_mesh_free()) {
        CLAMPED.set(CLAMPED.get() + 1);
        CLAMPED_MESH.set(self.s.mesh.is_some());
        self.s.title_lds_dwords
    } else {
        0
    };
    let dword = |l: &mut Self, bytes: u32| -> (V, Option<V>) {
        let c = l.cur;
        let o = l.s.m.i32(bytes);
        let at = l.s.m.bin(c, Bin::Add, a, o);
        let two = l.s.m.i32(2);
        let index = l.s.m.bin(c, Bin::LShr, at, two);
        let lds = l.s.lds();
        if limit == 0 {
            return (l.s.m.element(c, lds, index), None);
        }
        let end = l.s.m.i32(limit);
        let inside = l.s.m.cmp(c, pred::IULT, index, end);
        let last = l.s.m.i32(limit - 1);
        let index = l.s.m.select(c, inside, index, last);
        (l.s.m.element(c, lds, index), Some(inside))
    };
    // (a guard and "inside" together; what a read gives outside)
    let both = |l: &mut Self, guard: Option<V>, inside: Option<V>| -> Option<V> {
        match (guard, inside) {
            (Some(g), Some(i)) => Some(l.s.m.bin(l.cur, Bin::And, g, i)),
            (g, None) => g,
            (None, i) => i,
        }
    };
    let read = |l: &mut Self, x: V, inside: Option<V>| -> V {
        match inside {
            Some(i) => {
                let zero = l.s.m.i32(0);
                l.s.m.select(l.cur, i, x, zero)
            }
            None => x,
        }
    };
    let width = |n: &str| match n.rsplit('_').next() {
        Some("b64") => 2,
        Some("b96") => 3,
        Some("b128") => 4,
        _ => 1,
    };
    // (byte offset, dwords) per element; read2/write2 scale their two
    // offsets by the element size (×64 for st64).
    let pair = |n: &str| -> Vec<(u32, u32)> {
        let w = width(n);
        let scale = 4 * w * if n.contains("st64") { 64 } else { 1 };
        vec![
            (u32::from(*offset0) * scale, w),
            (u32::from(*offset1) * scale, w),
        ]
    };
    // Bytes and halves: the dword holding them, and their bit position
    // in it (naturally aligned, so they never straddle dwords).
    // `_d16` reads fill a register's low half (`_d16_hi` its high half)
    // and keep the other; `_d16_hi` writes take the data's high half.
    let base = name.trim_end_matches("_hi").trim_end_matches("_d16");
    let sub = match base {
        "ds_read_u8" | "ds_read_i8" | "ds_write_b8" => Some(8u32),
        "ds_read_u16" | "ds_read_i16" | "ds_write_b16" => Some(16),
        _ => None,
    };
    let sub = sub.filter(|_| {
        base == name
            || name.ends_with("_d16") && base.starts_with("ds_read")
            || name.ends_with("_d16_hi")
    });
    if let Some(bits) = sub {
        let (p, inside) = dword(self, offset);
        let o = self.s.m.i32(offset);
        let at = self.s.m.bin(c, Bin::Add, a, o);
        let three = self.s.m.i32(3);
        let byte = self.s.m.bin(c, Bin::And, at, three);
        let sh = self.s.m.bin(c, Bin::Shl, byte, three);
        let mask = self.s.m.i32((1u32 << bits) - 1);
        if name.starts_with("ds_read") {
            let reg = dst_reg.ok_or("an LDS read result")?;
            let w = self.s.m.load(c, p);
            let w = read(self, w, inside);
            let x = self.s.m.bin(c, Bin::LShr, w, sh);
            let x = if base.contains("_i") {
                let k = self.s.m.i32(32 - bits);
                let x = self.s.m.bin(c, Bin::Shl, x, k);
                self.s.m.bin(c, Bin::AShr, x, k)
            } else {
                self.s.m.bin(c, Bin::And, x, mask)
            };
            let x = if base == name {
                x
            } else {
                let old = match inst.read(Reg::V(reg)) {
                    Some(v) => self.kept_half(v)?,
                    None => self.s.m.i32(0),
                };
                let half = self.s.m.i32(0xFFFF);
                let x = self.s.m.bin(c, Bin::And, x, half);
                let (x, keep) = if name.ends_with("_hi") {
                    let k16 = self.s.m.i32(16);
                    (self.s.m.bin(c, Bin::Shl, x, k16), half)
                } else {
                    (x, self.s.m.i32(0xFFFF_0000))
                };
                let old = self.s.m.bin(c, Bin::And, old, keep);
                self.s.m.bin(c, Bin::Or, old, x)
            };
            self.write(inst, Reg::V(reg), x, guard);
        } else {
            // Clear, then set: two atomics, so lanes writing other
            // bytes of the dword keep theirs.
            let mut x = self.vgprs(inst, data.first().ok_or("an LDS write")?, 1)?[0];
            if name != base {
                // The data's high half.
                let k16 = self.s.m.i32(16);
                x = self.s.m.bin(c, Bin::LShr, x, k16);
            }
            let x = self.s.m.bin(c, Bin::And, x, mask);
            let x = self.s.m.bin(c, Bin::Shl, x, sh);
            let m = self.s.m.bin(c, Bin::Shl, mask, sh);
            let ones = self.s.m.i32(u32::MAX);
            let keep = self.s.m.bin(c, Bin::Xor, m, ones);
            use super::bitcode::Rmw;
            let guard = both(self, guard, inside);
            let at = self.begin_guarded(guard);
            self.s.m.atomic(self.cur, Rmw::And, p, keep);
            self.s.m.atomic(self.cur, Rmw::Or, p, x);
            self.end_guarded(at, &[]);
        }
        return Ok(());
    }
    if let Some(rest) = name.strip_prefix("ds_read") {
        let elements = if rest.starts_with('2') {
            pair(name)
        } else if matches!(rest, "_b32" | "_b64" | "_b96" | "_b128") {
            vec![(offset, width(name))]
        } else {
            return Err("an LDS read of bytes or halves");
        };
        let reg = dst_reg.ok_or("an LDS read result")?;
        let mut n = 0;
        for (off, w) in elements {
            for k in 0..w {
                let (p, inside) = dword(self, off + 4 * k);
                let x = self.s.m.load(self.cur, p);
                let x = read(self, x, inside);
                self.write(inst, Reg::V(reg + n), x, guard);
                n += 1;
            }
        }
        return Ok(());
    }
    if let Some(rest) = name.strip_prefix("ds_write") {
        let elements = if rest.starts_with('2') {
            pair(name)
        } else if matches!(rest, "_b32" | "_b64" | "_b96" | "_b128") {
            vec![(offset, width(name))]
        } else {
            return Err("an LDS write of bytes or halves");
        };
        if let Some((first, constants)) = self.first_thread_init(b, i, addr.as_ref(), data, &elements) {
            // The group's first thread sets shared memory up, whether its lane runs or not.
            let at = self.begin_guarded(Some(first));
            for (bytes, x) in constants {
                let (index, x) = (self.s.m.i32(bytes / 4), self.s.m.i32(x));
                let lds = self.s.lds();
                let ptr = self.s.m.element(self.cur, lds, index);
                self.s.m.store(self.cur, ptr, x);
            }
            self.end_guarded(at, &[]);
            return Ok(());
        }
        let mut stores = Vec::new();
        for (e, (off, w)) in elements.into_iter().enumerate() {
            let vals = self.vgprs(inst, data.get(e).ok_or("an LDS write")?, w as u8)?;
            for (k, x) in vals.into_iter().enumerate() {
                stores.push((off + 4 * k as u32, x));
            }
        }
        let at = self.begin_guarded(guard);
        for (off, x) in stores {
            let (p, inside) = dword(self, off);
            let here = self.begin_guarded(inside);
            self.s.m.store(self.cur, p, x);
            self.end_guarded(here, &[]);
        }
        self.end_guarded(at, &[]);
        return Ok(());
    }
    // Atomics: the old value returns with `_rtn`.
    let op = name
        .strip_prefix("ds_")
        .map(|n| n.replace("_rtn", ""))
        .ok_or("an LDS operation")?;
    use super::bitcode::Rmw;
    let rmw = match op.as_str() {
        "add_u32" => Some(Rmw::Add),
        // (a compare-exchange loop below: the card's compiler refuses an atomic
        // subtraction on LDS, and an addition of the negated data too)
        "sub_u32" => None,
        "and_b32" => Some(Rmw::And),
        "or_b32" => Some(Rmw::Or),
        "xor_b32" => Some(Rmw::Xor),
        "min_i32" => Some(Rmw::Min),
        "max_i32" => Some(Rmw::Max),
        "min_u32" => Some(Rmw::UMin),
        "max_u32" => Some(Rmw::UMax),
        "wrxchg_b32" => Some(Rmw::Xchg),
        "cmpst_b32" | "max_f32" | "min_f32" => None,
        _ => return Err("an LDS operation"),
    };
    let v0 = self.vgprs(inst, data.first().ok_or("an LDS atomic")?, 1)?[0];
    let v1 = match data.get(1) {
        Some(d) => Some(self.vgprs(inst, d, 1)?[0]),
        None => None,
    };
    let old_reg = dst_reg.and_then(|r| inst.read(Reg::V(r)).map(|v| (r, v)));
    let outside = match old_reg {
        Some((_, v)) => self.i32_of(v).unwrap_or(self.s.m.i32(0)),
        None => self.s.m.i32(0),
    };
    let (p, inside) = dword(self, offset);
    // (outside the memory nothing is done; a lane that runs gets 0 back, as a read does)
    let outside = match inside {
        Some(i) => {
            let zero = self.s.m.i32(0);
            let missed = match guard {
                Some(g) => self.s.m.select(self.cur, g, zero, outside),
                None => zero,
            };
            self.s.m.select(self.cur, i, outside, missed)
        }
        None => outside,
    };
    let guard = both(self, guard, inside);
    if let Some(max) = match op.as_str() {
        "max_f32" => Some(true),
        "min_f32" => Some(false),
        _ => None,
    } {
        let at = self.begin_guarded(guard);
        let r = self.lds_float_min_max(p, v0, max);
        let r = self.end_guarded(at, &[(r, outside)])[0];
        if let Some(reg) = dst_reg {
            self.write(inst, Reg::V(reg), r, None);
        }
        return Ok(());
    }
    let at = self.begin_guarded(guard);
    let r = match rmw {
        None if op == "sub_u32" => self.lds_sub(p, v0),
        Some(op) => self.s.m.atomic(self.cur, op, p, v0),
        // Compare with data0, store data1.
        None => self
            .s
            .m
            .cmpxchg(self.cur, p, v0, v1.ok_or("an LDS compare")?),
    };
    let r = self.end_guarded(at, &[(r, outside)])[0];
    if let Some(reg) = dst_reg {
        self.write(inst, Reg::V(reg), r, None);
    }
    Ok(())
}

/// `ds_max_f32` (`max`) or `ds_min_f32` on the LDS dword at `p` with
/// the float bits `data`; the old bits return.
///
/// DXIL has no float atomics on group-shared memory, so this is a
/// compare-exchange loop around [`Lower::lds_float_pick`], which gives
/// what RDNA2 writes (measured on gfx1036, reported on the pull
/// request): an sNaN, data first, then memory, is written quieted;
/// otherwise a NaN loses to a number (two quiet NaNs give the data);
/// numbers compare as floats with -0 below +0.
// shortcut: f32 denormals compare as kept; with the console's MODE
// flushing them they would order as ±0 first (MODE is not modelled).
pub(super) fn lds_float_min_max(&mut self, p: V, data: V, max: bool) -> V {
    let pre = self.cur;
    let init = self.s.m.load(pre, p);
    let (lp, exit) = (self.s.m.new_block(), self.s.m.new_block());
    self.s.m.terminate(pre, Term::Br(lp));
    let i32t = self.s.t.i32;
    let old = self.s.m.phi(lp, i32t);
    self.cur = lp;
    let new = self.lds_float_pick(old, data, max);
    let prev = self.s.m.cmpxchg(lp, p, old, new);
    let done = self.s.m.cmp(lp, pred::EQ, prev, old);
    self.s.m.set_phi(old, vec![(init, pre), (prev, lp)]);
    self.s.m.terminate(lp, Term::CondBr(done, exit, lp));
    self.cur = exit;
    old
}

/// What `ds_max_f32` (`max`) or `ds_min_f32` writes over the dword
/// `mem` with `data` (float bits; see [`Lower::lds_float_min_max`]).
pub(super) fn lds_float_pick(&mut self, mem: V, data: V, max: bool) -> V {
    let c = self.cur;
    let k = |l: &mut Self, v: u32| l.s.m.i32(v);
    let (abs_mask, inf, quiet, zero) = (
        k(self, 0x7FFF_FFFF),
        k(self, 0x7F80_0000),
        k(self, 0x40_0000),
        k(self, 0),
    );
    let nan = |l: &mut Self, x: V| {
        let m = l.s.m.bin(c, Bin::And, x, abs_mask);
        l.s.m.cmp(c, pred::IUGT, m, inf)
    };
    let snan = |l: &mut Self, x: V| {
        let n = nan(l, x);
        let q = l.s.m.bin(c, Bin::And, x, quiet);
        let sig = l.s.m.cmp(c, pred::EQ, q, zero);
        l.s.m.bin(c, Bin::And, n, sig)
    };
    // A total order of the numbers as signed integers, -0 below +0:
    // negative floats' magnitude bits reversed.
    let key = |l: &mut Self, x: V| {
        let k31 = l.s.m.i32(31);
        let sign = l.s.m.bin(c, Bin::AShr, x, k31);
        let flip = l.s.m.bin(c, Bin::And, sign, abs_mask);
        l.s.m.bin(c, Bin::Xor, x, flip)
    };
    let (dk, mk) = (key(self, data), key(self, mem));
    let take = self
        .s
        .m
        .cmp(c, if max { pred::SGT } else { pred::SLT }, dk, mk);
    let r = self.s.m.select(c, take, data, mem);
    let (dn, mn) = (nan(self, data), nan(self, mem));
    // One NaN: the number; two quiet NaNs: the data.
    let r = self.s.m.select(c, mn, data, r);
    let both = self.s.m.bin(c, Bin::And, dn, mn);
    let only_data = {
        let t = self.s.m.bool(true);
        let not_both = self.s.m.bin(c, Bin::Xor, both, t);
        self.s.m.bin(c, Bin::And, dn, not_both)
    };
    let r = self.s.m.select(c, only_data, mem, r);
    // Signalling NaNs win, quieted: the data's first.
    let qm = self.s.m.bin(c, Bin::Or, mem, quiet);
    let sm = snan(self, mem);
    let r = self.s.m.select(c, sm, qm, r);
    let qd = self.s.m.bin(c, Bin::Or, data, quiet);
    let sd = snan(self, data);
    self.s.m.select(c, sd, qd, r)
}

pub(super) fn inst(&mut self, b: usize, i: usize) -> Result<(), Stop> {
    let inst: &'a Inst = &self.x.p.blocks[b].insts[i];
    let offset = inst.machine.offset;
    if self.geometry.is_some() {
        match inst.fields {
            Fields::Ds { .. } => {
                return self.geometry_lds(inst).map_err(|why| unsupported(offset, why));
            }
            Fields::Sopp { imm } if inst.name() == "s_sendmsg" => {
                return self.geometry_message(imm).map_err(|why| unsupported(offset, why));
            }
            _ => {}
        }
    }
    // A lifted query's leftovers: a constant, or one of its getters.
    if let Some(&val) = self.rq.dead_sites.get(&(b, i)) {
        let k = self.s.m.i32(val);
        for &(r, w) in &inst.writes {
            if !matches!(r, Reg::S(c) if c == EXEC || c == EXEC + 1) && r != Reg::Scc {
                self.vals.insert(w, Val::I32(k));
            }
        }
        return Ok(());
    }
    if self.rq.attr_loads.contains_key(&(b, i)) {
        return self.emit_rq_attr_load(b, i).map_err(|w| unsupported(offset, w));
    }
    let name = inst.name();
    self.local_ok = name.starts_with("s_bcnt1_i32_")
        || name.starts_with("s_ff1_i32_")
        || name.starts_with("v_mbcnt_");
    self.mask_ok = match self.mask_data {
        MaskData::Console => true,
        MaskData::Host => {
            name.starts_with("s_bcnt1_i32_")
                || name.starts_with("s_ff1_i32_")
                || name.starts_with("v_mbcnt_")
                || matches!(
                    name,
                    "s_cmp_eq_u32" | "s_cmp_lg_u32" | "s_cmp_eq_u64" | "s_cmp_lg_u64"
                )
        }
        // Mesh: only "do all lanes hold the first lane's value?" (`uniform_test`), which
        // each host wave answers for itself.
        MaskData::None => self.uniform_test(inst),
    };
    if self.pairs.is_some() && self.mask_ok && reads_mask_as_data(self.x.st, inst) {
        self.exchange_first(inst);
    }
    let effect = has_memory_or_export_side_effect(inst) || name == "s_barrier";
    if self.split_lds
        && matches!(inst.fields, Fields::Ds { .. })
        && !(name.starts_with("ds_swizzle") || name.contains("permute") || name == "ds_nop")
        && !self.lds_unordered.contains(&(b, i))
    {
        if self.lds_looped.contains(&(b, i)) {
            // (in a loop the host waves take each on its own: a fence, no wait)
            let (fence, void) = (self.s.m.i32(8), self.s.t.void);
            self.s.op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[fence]);
        } else if self.lds_meet.as_ref().is_none_or(|(all, _)| all[b]) {
            if self.half_meet {
                // The face-relocation group meets each console wave on its own.
                // Consecutive reads in one block already saw those writes at the first read.
                // A write still meets: the original wave finished the previous access on every
                // lane before the next one, and two writes may name the same dword.
                let write = !name.starts_with("ds_read");
                let owed = write || self.lds_run != Some(false);
                if owed {
                    if !self.reached_by_group() && self.both_halves(self.cur_ir) {
                        if write {
                            self.lds_writes += 1;
                        } else {
                            self.lds_reads += 1;
                        }
                    }
                    self.cur = self.order_waves(self.cur, self.reached_by_group());
                }
                self.lds_run = Some(write);
            } else {
                // the two host waves of a console wave meet before each LDS access: what the
                // other half wrote is visible, and what it still reads is not overwritten
                self.meet();
            }
        }
    }
    let uav_barrier_emitted = if self.uav_before_inst.contains(&(b, i)) {
        self.uav_sync();
        true
    } else if self.uav_fence_before_inst.contains(&(b, i)) {
        self.memory_fence();
        true
    } else {
        false
    };
    // The structure builder's threads take turns through atomics (a tree
    // built from its leaves up): what one wrote before its atomic is
    // seen by the thread that comes after it. The console's program
    // waits for its writes there, and those waits are not in the code
    // here (after beloooo's 72e748ea, VIctory-Belobug-AMD).
    let ordered = (name.starts_with("buffer_atomic") || name.starts_with("global_atomic"))
        && crate::spill::is_spilled(self.x.native)
        && super::builder_fences();
    if ordered && !uav_barrier_emitted {
        self.memory_fence();
    }
    let r = match &inst.fields {
        Fields::Sop { .. } => self.sop(inst),
        Fields::Sopp { .. } if name == "s_barrier" && self.no_barrier.contains(&b) => Ok(()),
        Fields::Sopp { .. } if name == "s_barrier" => {
            // Thread-group sync with a shared-memory fence, and a UAV
            // fence when the program writes UAVs (the waits before an
            // s_barrier make those writes visible on the console).
            let mut mode = if self.writes_uavs { 1 | 2 | 8 } else { 1 | 8 };
            // Without the wait for the group (bit 0) where not every
            // lane arrives, or where the switch says so.
            let waits = match super::group_sync() {
                0 => false,
                1 => !self.fence_only.contains(&b),
                _ => true,
            };
            if !waits {
                mode &= !1;
            }
            if waits && self.half_meet && !self.reached_by_group() {
                if self.writes_uavs {
                    self.memory_fence();
                }
                self.cur = self.order_waves(self.cur, false);
            } else {
                let mode = self.s.m.i32(mode);
                let void = self.s.t.void;
                self.s
                    .op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
                if waits {
                    #[cfg(test)]
                    {
                        self.group_barriers += 1;
                    }
                }
            }
            Ok(())
        }
        Fields::Sopp { .. } => Ok(()),
        Fields::Smem { .. } => self.smem(inst, (b, i)),
        Fields::Valu(_) if name.starts_with("v_interp_") => self.interp(inst, (b, i)),
        Fields::Valu(_) => self.valu(inst, b, i),
        Fields::Vintrp { .. } => self.interp(inst, (b, i)),
        // The ray and node test. A failure is a refusal at once: an
        // instruction without a side effect otherwise only stops the
        // program where its results are needed, and two trace programs
        // came out without their test that way.
        Fields::Image { .. } if name.starts_with("image_bvh") => {
            return self
                .bvh(inst, b, i)
                .map_err(|why| unsupported(offset, why));
        }
        Fields::Image { .. } => {
            let done = self.image(inst, b, i);
            // After the instruction: `image` emits into the block it
            // began in, and a mark branches.
            for h in std::mem::take(&mut self.pending_marks) {
                self.mark_sampled(h);
            }
            done
        }
        Fields::Buffer { .. } => self.buffer(inst, b, i),
        Fields::Exp { .. } => self.export(b, i),
        Fields::Ds { .. } => self.ds(inst, b, i),
        Fields::Flat { .. } if name.starts_with("global_") => self.flat(inst, b, i),
        Fields::Flat { .. } => Err("flat memory"),
    };
    if ordered && r.is_ok() {
        self.memory_fence();
    }
    match r {
        Ok(()) => Ok(()),
        Err(why) if effect => Err(unsupported(offset, why)),
        Err(why) => {
            for &(_, v) in &inst.writes {
                self.vals.insert(v, Val::Missing(why));
            }
            Ok(())
        }
    }
}

/// Writes to buffers made before are seen, by every group, before those made after.
pub(super) fn memory_fence(&mut self) {
    let (mode, void) = (self.s.m.i32(2), self.s.t.void);
    self.s.op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
}

/// A thread-group barrier with a global UAV fence (`dx.op.barrier` mode `1 | 2`): orders
/// cross-half UAV writes before subsequent UAV loads when a console wave64 runs as 32-lane
/// host waves.
pub(super) fn uav_sync(&mut self) {
    let mode = if super::group_sync() == 0 { 2 } else { 1 | 2 };
    if mode & 1 != 0 {
        #[cfg(test)]
        {
            self.group_barriers += 1;
        }
    }
    let (mode, void) = (self.s.m.i32(mode), self.s.t.void);
    self.s
        .op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
}

/// The two host waves of a console wave meet (a group barrier with a shared-memory
/// fence): LDS writes before are seen by reads after.
pub(super) fn lds_meeting(&mut self) {
    if self.half_meet {
        self.cur = self.order_waves(self.cur, self.reached_by_group());
    } else {
        self.meet();
    }
}
}
