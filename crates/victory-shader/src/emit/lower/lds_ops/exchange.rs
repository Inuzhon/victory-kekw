use super::*;

impl<'a> Lower<'a> {
/// With console waves meeting on their own: the ballots of the lane masks `inst` reads as
/// numbers, and "some lane" of the SCC it reads, exchanged before its own code is lowered.
/// Their meetings start new blocks ([`Self::meet`]), and an instruction's code goes on in
/// the block it began in; made here, its code finds them made. What fails here fails
/// again, and is told, where the instruction reads it.
pub(crate) fn exchange_first(&mut self, inst: &Inst) {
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
pub(crate) fn meet(&mut self) -> Option<V> {
    if self.pairs.is_none() {
        let c = self.cur;
        self.group_sync(c);
        return None;
    }
    self.meet_pair()
}

/// With `pairs`: the LDS dword of this console wave's meeting counter (made in the entry
/// block).
pub(crate) fn meeting_index(&mut self) -> V {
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
pub(crate) fn exchange_dword(&mut self) -> V {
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
pub(crate) fn exchange_pairs(&mut self, mine: &[V]) -> Vec<(V, V)> {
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
pub(crate) fn hoist_lds_inits(&mut self) {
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
pub(crate) fn group_sync(&mut self, block: usize) {
    #[cfg(test)]
    {
        self.group_barriers += 1;
    }
    let mode = self.s.m.i32(meeting_mode());
    let void = self.s.t.void;
    self.s.op(block, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
}

/// Every thread of the group runs the IR block now being lowered.
pub(crate) fn reached_by_group(&self) -> bool {
    self.group_all.get(self.cur_ir).copied().unwrap_or(false)
}

/// Both halves of each console wave run `block` (a wave-wide branch counts; the other
/// console wave of the group need not).
pub(crate) fn both_halves(&self, block: usize) -> bool {
    self.wave_all.get(block).copied().unwrap_or(false)
}

/// A group barrier when every thread arrives, otherwise a meet of this console wave's two
/// halves. A meet in a block a half does not run is refused: the wait would not finish.
pub(crate) fn order_waves(&mut self, block: usize, everyone: bool) -> usize {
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
}
