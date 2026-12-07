use super::*;

impl Module {
/// Splits conditional entry edge `entry_pred -> header` into
/// `entry_pred -> ph -> header`, updating header phis, `tree`, and outer
/// loop memberships.
pub(crate) fn split_preheader(
    &mut self,
    entry_pred: usize,
    header: usize,
    tree: &mut Tree,
    loops: &mut [NaturalLoop],
    cur_idx: usize,
) -> usize {
    let ph = self.new_block();
    self.blocks[ph].term = Some(Term::Br(header));
    match self.blocks[entry_pred].term {
        Some(Term::CondBr(c, t, f)) => {
            let t = if t == header { ph } else { t };
            let f = if f == header { ph } else { f };
            self.blocks[entry_pred].term = Some(Term::CondBr(c, t, f));
        }
        _ => unreachable!("split_preheader called on non-CondBr predecessor"),
    }
    for n in 0..self.blocks[header].phis.len() {
        let p = self.blocks[header].phis[n];
        if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
            for (_, from) in incoming {
                if *from == entry_pred {
                    *from = ph;
                }
            }
        }
    }
    tree.idom.push(entry_pred);
    tree.idom[header] = ph;
    tree.preds.push(vec![entry_pred]);
    for p in &mut tree.preds[header] {
        if *p == entry_pred {
            *p = ph;
        }
    }
    tree.children.push(vec![header]);
    for c in &mut tree.children[entry_pred] {
        if *c == header {
            *c = ph;
        }
    }
    if let Some(pos) = tree.order.iter().position(|&b| b == header) {
        tree.order.insert(pos, ph);
    }
    for (k, lp) in loops.iter_mut().enumerate() {
        let in_outer = k != cur_idx && lp.in_loop[entry_pred] && lp.in_loop[header];
        lp.in_loop.push(in_outer);
        if in_outer {
            lp.size += 1;
        }
    }
    ph
}

/// [`LICM`]: hoists pure, non-trapping loop-invariant instructions out of
/// natural loops (innermost first) to their dominating preheader.
pub(crate) fn licm(&mut self) -> bool {
    if self.blocks.is_empty() {
        return false;
    }
    let effects = self.effects();
    let mut tree = self.dominator_tree();
    // Group all backedges `(latch -> header)` by header.
    let mut latches_by_header: HashMap<usize, Vec<usize>> = HashMap::new();
    for &b in &tree.order {
        for &s in successors(self.blocks[b].term).iter() {
            if dominates(&tree.idom, s, b) {
                latches_by_header.entry(s).or_default().push(b);
            }
        }
    }
    if latches_by_header.is_empty() {
        return false;
    }
    let n_blocks = self.blocks.len();
    let mut loops: Vec<NaturalLoop> = Vec::with_capacity(latches_by_header.len());
    for (header, latches) in latches_by_header {
        if header == 0 {
            continue;
        }
        let mut in_loop = vec![false; n_blocks];
        in_loop[header] = true;
        let mut work = Vec::new();
        for latch in latches {
            if !in_loop[latch] {
                in_loop[latch] = true;
                work.push(latch);
            }
        }
        while let Some(b) = work.pop() {
            for &p in &tree.preds[b] {
                if !in_loop[p] {
                    in_loop[p] = true;
                    work.push(p);
                }
            }
        }
        let size = in_loop.iter().filter(|&&x| x).count();
        loops.push(NaturalLoop {
            header,
            in_loop,
            size,
        });
    }
    // Innermost loops first, deterministically ordered by header.
    loops.sort_by_key(|l| (l.size, l.header));

    let mut def_block = vec![usize::MAX; self.insts.len()];
    for &b in &tree.order {
        for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
            def_block[i as usize] = b;
        }
    }

    let mut any_changed = false;
    for idx in 0..loops.len() {
        let header = loops[idx].header;
        let outside_preds: Vec<usize> = tree.preds[header]
            .iter()
            .copied()
            .filter(|&p| !loops[idx].in_loop[p])
            .collect();
        if outside_preds.len() != 1 {
            continue;
        }
        let entry_pred = outside_preds[0];
        let mut preheader = match self.blocks[entry_pred].term {
            Some(Term::Br(t)) if t == header => Some(entry_pred),
            Some(Term::CondBr(_, t, f)) if (t == header) != (f == header) => None,
            _ => continue,
        };

        // Blocks reached unconditionally from `header` along a single-pred /
        // single-succ `Term::Br` chain without any intervening
        // `WriteKind::All` call (e.g. `dx.op.discard`). Instructions in
        // these blocks (before any `WriteKind::All` in the block itself)
        // run on every loop entry with the exact same active lanes as the
        // preheader, preserving dynamic uniformity and preventing
        // speculation past conditional branches or discards.
        let mut guaranteed_blocks = vec![false; self.blocks.len()];
        let mut cur = header;
        loop {
            if guaranteed_blocks[cur] {
                break;
            }
            guaranteed_blocks[cur] = true;
            let has_barrier_exit = self.blocks[cur].body.iter().any(|&inst_id| {
                matches!(self.insts[inst_id as usize].op, Op::Call(f, _)
                    if effects[f as usize] == Effect::Writes
                        && write_kind(&self.funcs[f as usize]) == WriteKind::All)
            });
            if has_barrier_exit {
                break;
            }
            match self.blocks[cur].term {
                Some(Term::Br(next))
                    if loops[idx].in_loop[next]
                        && next != header
                        && tree.preds[next].len() == 1
                        && tree.preds[next][0] == cur =>
                {
                    cur = next;
                }
                _ => break,
            }
        }
        let loop_blocks: Vec<usize> = tree
            .order
            .iter()
            .copied()
            .filter(|&b| loops[idx].in_loop[b])
            .collect();

        loop {
            let mut round_changed = false;
            for &b in &loop_blocks {
                let mut guaranteed = guaranteed_blocks[b];
                let body = std::mem::take(&mut self.blocks[b].body);
                let mut kept = Vec::with_capacity(body.len());
                for i in body {
                    if let Op::Call(f, _) = self.insts[i as usize].op
                        && effects[f as usize] == Effect::Writes
                        && write_kind(&self.funcs[f as usize]) == WriteKind::All
                    {
                        guaranteed = false;
                    }
                    let dom_target = preheader.unwrap_or(entry_pred);
                    if self.can_hoist(&effects, i, guaranteed)
                        && self.operands_invariant(
                            i,
                            &loops[idx].in_loop,
                            &def_block,
                            &tree.idom,
                            dom_target,
                        )
                    {
                        let ph = match preheader {
                            Some(ph) => ph,
                            None => {
                                let ph = self.split_preheader(
                                    entry_pred,
                                    header,
                                    &mut tree,
                                    &mut loops,
                                    idx,
                                );
                                preheader = Some(ph);
                                ph
                            }
                        };
                        self.blocks[ph].body.push(i);
                        def_block[i as usize] = ph;
                        round_changed = true;
                        any_changed = true;
                    } else {
                        kept.push(i);
                    }
                }
                self.blocks[b].body = kept;
            }
            if !round_changed {
                break;
            }
        }
    }
    any_changed
}
}
