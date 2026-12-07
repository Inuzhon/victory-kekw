use super::*;

impl Module {
/// [`FOLD`]: simplifies the reachable CFG by folding same-target
/// conditional branches (`CondBr(_, t, t)` -> `Br(t)`), threading empty
/// phi-free trampolines into phi-free targets, and coalescing
/// single-predecessor unconditional chains (`a: Br(b)` into `a`).
///
/// Keeping fallthrough blocks unified exposes cross-block [`LOADS`] reuse
/// and [`BARRIERS`] coalescing on the next round and trims DXIL blocks.
pub(crate) fn simplify_cfg(&mut self) -> bool {
    let n = self.blocks.len();
    if n <= 1 {
        return false;
    }
    let mut reached = self.reached();
    let mut pred_count = vec![0usize; n];
    for b in 0..n {
        if !reached[b] {
            continue;
        }
        for &s in successors(self.blocks[b].term).iter() {
            pred_count[s] += 1;
        }
    }
    let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
    let mut any_changed = false;
    let mut any_phi_replaced = false;

    loop {
        let mut round = false;

        // 1. Fold `CondBr(_, t, t)` -> `Br(t)` when every phi in `t`
        // agrees on a single incoming value for `b`.
        for b in 0..n {
            if !reached[b] {
                continue;
            }
            let Some(Term::CondBr(_, t, f)) = self.blocks[b].term else {
                continue;
            };
            if t != f {
                continue;
            }
            let mut can_fold = true;
            for &p in &self.blocks[t].phis {
                let Op::Phi(incoming) = &self.insts[p as usize].op else {
                    can_fold = false;
                    break;
                };
                let mut vals = incoming
                    .iter()
                    .filter(|&&(_, from)| from == b)
                    .map(|&(v, _)| resolve(&repl, v));
                if let Some(first) = vals.next()
                    && !vals.all(|v| v == first)
                {
                    can_fold = false;
                    break;
                }
            }
            if !can_fold {
                continue;
            }
            for &p in &self.blocks[t].phis {
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    let mut kept_one = false;
                    incoming.retain(|&(_, from)| {
                        if from == b {
                            if kept_one {
                                return false;
                            }
                            kept_one = true;
                        }
                        true
                    });
                }
            }
            self.blocks[b].term = Some(Term::Br(t));
            pred_count[t] -= 1;
            round = true;
            any_changed = true;
        }

        // 2. Coalesce single-predecessor unconditional fallthrough `a -> b`
        // first so chains stay anchored at their head block without an
        // extra predecessor scan.
        for a in 0..n {
            if !reached[a] {
                continue;
            }
            while let Some(Term::Br(b)) = self.blocks[a].term {
                if b == 0 || b == a || pred_count[b] != 1 {
                    break;
                }
                let mut phi_vals: Vec<(u32, V)> = Vec::new();
                let mut ok = true;
                for &p in &self.blocks[b].phis {
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        ok = false;
                        break;
                    };
                    let mut from_a = incoming
                        .iter()
                        .filter(|&&(_, from)| from == a)
                        .map(|&(v, _)| resolve(&repl, v));
                    let Some(first) = from_a.next() else {
                        ok = false;
                        break;
                    };
                    if !from_a.all(|v| v == first) {
                        ok = false;
                        break;
                    }
                    if let V::Inst(id) = first
                        && self.blocks[b].phis.contains(&id)
                    {
                        ok = false;
                        break;
                    }
                    phi_vals.push((p, first));
                }
                if !ok {
                    break;
                }
                for (p, v) in phi_vals {
                    repl[p as usize] = Some(v);
                    any_phi_replaced = true;
                }
                let b_body = std::mem::take(&mut self.blocks[b].body);
                let b_term = self.blocks[b].term.take();
                self.blocks[b].phis.clear();
                self.blocks[a].body.extend(b_body);
                self.blocks[a].term = b_term;
                reached[b] = false;
                pred_count[b] = 0;

                let succs = successors(b_term);
                for (idx, &s) in succs.iter().enumerate() {
                    if succs[..idx].contains(&s) {
                        continue;
                    }
                    for &q in &self.blocks[s].phis {
                        if let Op::Phi(incoming) = &mut self.insts[q as usize].op {
                            for (_, from) in incoming.iter_mut() {
                                if *from == b {
                                    *from = a;
                                }
                            }
                        }
                    }
                }
                round = true;
                any_changed = true;
            }
        }

        // 3. Thread jumps through empty phi-free trampolines (`e: Br(t)`)
        // into phi-free targets `t` (`e != 0`, `t != e`).
        for e in 1..n {
            if !reached[e] {
                continue;
            }
            if !self.blocks[e].phis.is_empty() || !self.blocks[e].body.is_empty() {
                continue;
            }
            let Some(Term::Br(t)) = self.blocks[e].term else {
                continue;
            };
            if t == e || !self.blocks[t].phis.is_empty() {
                continue;
            }
            for p in 0..n {
                if !reached[p] || p == e {
                    continue;
                }
                match self.blocks[p].term {
                    Some(Term::Br(dst)) if dst == e => {
                        self.blocks[p].term = Some(Term::Br(t));
                        pred_count[e] -= 1;
                        pred_count[t] += 1;
                    }
                    Some(Term::CondBr(c, mut a, mut b)) if a == e || b == e => {
                        if a == e {
                            a = t;
                            pred_count[e] -= 1;
                            pred_count[t] += 1;
                        }
                        if b == e {
                            b = t;
                            pred_count[e] -= 1;
                            pred_count[t] += 1;
                        }
                        self.blocks[p].term = Some(Term::CondBr(c, a, b));
                    }
                    _ => {}
                }
            }
            debug_assert_eq!(pred_count[e], 0);
            reached[e] = false;
            self.blocks[e].term = None;
            pred_count[t] -= 1;
            round = true;
            any_changed = true;
        }

        if !round {
            break;
        }
    }

    if any_phi_replaced {
        for b in 0..n {
            if !reached[b] {
                continue;
            }
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                self.blocks[b].term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (b, blk) in blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
    }

    any_changed
}

/// Whether instruction `i` must stay whatever reads it.
pub(crate) fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
    match &self.insts[i as usize].op {
        Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
        Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
        _ => false,
    }
}

/// Removes dead instructions and phis from reachable blocks and empties
/// unreachable blocks (leaving function/global tables to [`Self::drop_dead`]).
pub(crate) fn drop_dead_insts(&mut self) {
    let effects = self.effects();
    let reached = self.reached();
    let mut live = vec![false; self.insts.len()];
    let mut work: Vec<u32> = Vec::new();
    let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
        if let V::Inst(i) = v
            && !live[i as usize]
        {
            live[i as usize] = true;
            work.push(i);
        }
    };
    for (b, blk) in self.blocks.iter().enumerate() {
        if !reached[b] {
            continue;
        }
        for &i in &blk.body {
            if self.has_effect(&effects, i) {
                mark(&mut live, &mut work, V::Inst(i));
            }
        }
        if let Some(Term::CondBr(c, ..)) = blk.term {
            mark(&mut live, &mut work, c);
        }
    }
    while let Some(i) = work.pop() {
        for_each_operand(&self.insts[i as usize].op, |v| {
            mark(&mut live, &mut work, v)
        });
    }
    for (b, blk) in self.blocks.iter_mut().enumerate() {
        if reached[b] {
            blk.body.retain(|&i| live[i as usize]);
            blk.phis.retain(|&i| live[i as usize]);
        } else {
            blk.body.clear();
            blk.phis.clear();
        }
    }
}

/// [`DEAD`]: keeps the instructions with an effect, the branch
/// conditions, and what they read, transitively; the rest leave their
/// blocks. Blocks no branch reaches are emptied (they are not written).
pub(crate) fn drop_dead(&mut self) {
    self.drop_dead_insts();
    self.drop_unused_functions();
    self.drop_unused_globals();
}
}
