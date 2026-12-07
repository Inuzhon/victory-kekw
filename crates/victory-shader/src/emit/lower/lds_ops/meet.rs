use super::*;

impl<'a> Lower<'a> {
/// 人脸重定位的 128 线程组按每个 32-lane Wave 独立会合；这里生成该 Wave 的等待块。
/// One visit of this console wave, in its own pair of LDS dwords, with its own wait block.
/// The first lane of each half publishes the next count; the other half reads that dword
/// until the count has reached this visit. A later visit of a loop does not reuse the count.
pub(crate) fn half_meet_at(&mut self, block: usize) -> usize {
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
pub(crate) fn tally_lane(&mut self, block: usize) -> V {
    let thread = self.console_thread();
    let zero = self.s.m.i32(0);
    self.s.m.cmp(block, pred::EQ, thread, zero)
}

/// Thread 0 adds `value` into tally dword `slot` (0 meetings, 1 polls, 2 wait atomics).
pub(crate) fn lds_tally(&mut self, block: usize, slot: u32, value: V) {
    let lds = self.s.lds();
    let idx = self.s.m.i32(self.meet_tally + slot);
    let ptr = self.s.m.element(block, lds, idx);
    let _ = self.s.m.atomic(block, Rmw::Add, ptr, value);
}

/// Adds this group's tally into the counter UAV and clears it, so a second
/// return from the same group adds nothing.
pub(crate) fn flush_meet_totals(&mut self) {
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
pub(crate) fn zero_meet_slots(&mut self) {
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
pub(crate) fn exchange_halves(&mut self, at: usize, mine: V) -> Result<(V, V), Why> {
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
pub(crate) fn exchange_storage(&mut self, at: usize, slot: u32, words_per_wave: u32) -> (V, V) {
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
pub(crate) fn exchange_pair(&mut self, slot: u32) -> V {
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
pub(crate) fn scc_some(&mut self, scc: Value) -> Result<V, Why> {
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
}
