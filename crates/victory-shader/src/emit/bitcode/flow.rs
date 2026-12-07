use super::*;

impl Module {
pub fn set_phi(&mut self, phi: V, incoming: Vec<(V, usize)>) {
    let V::Inst(i) = phi else { panic!() };
    self.insts[i as usize].op = Op::Phi(incoming);
}

pub fn terminate(&mut self, block: usize, t: Term) {
    self.blocks[block].term = Some(t);
}

/// Gives every loop header one back edge and every block at most one.
///
/// vkd3d-proton's dxil-spirv conversion treats any additional edge as a
/// forward edge and can then recurse indefinitely over the cycle it
/// creates. Multiple edges into one header join in a new latch, including
/// their phi values. If one block branches back to nested headers, its
/// outer edge gets a dedicated latch and the block stays the inner loop's
/// exiting latch, as in DXC output.
///
/// Adapted from powplusplus's 364c1bc and desplmfao's 91e3bdf in
/// Marvisak/VIctory#2309 (head ec845d633b47e4f98789a8f0353c172f3070d942).
pub fn single_latches(&mut self) {
    let n = self.blocks.len();
    if n == 0 {
        return;
    }
    // Depth-first from the entry: an edge to a block still on the stack
    // is a back edge (the control flow is reducible).
    let mut state = vec![0u8; n];
    let mut stack = vec![(0usize, 0usize)];
    state[0] = 1;
    // When each block was reached: an outer loop's header before its
    // inner loops' headers.
    let mut reached = vec![0; n];
    let mut next = 1;
    let mut latches: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    while let Some(top) = stack.last_mut() {
        let (b, k) = *top;
        let succ = self.successors(b);
        if k < succ.len() {
            top.1 += 1;
            let t = succ[k];
            match state[t] {
                0 => {
                    state[t] = 1;
                    reached[t] = next;
                    next += 1;
                    stack.push((t, 0));
                }
                1 => latches.entry(t).or_default().push(b),
                _ => {}
            }
        } else {
            state[b] = 2;
            stack.pop();
        }
    }

    // Back edges left as they are: (latch, header).
    let mut kept = Vec::new();
    for (header, mut from) in latches {
        from.sort_unstable();
        from.dedup();
        if let [b] = from[..] {
            kept.push((b, reached[header], header));
        }
        if from.len() < 2 {
            continue;
        }
        let latch = self.new_block();
        for &b in &from {
            self.redirect(b, header, latch);
        }
        self.blocks[latch].term = Some(Term::Br(header));
        for id in self.blocks[header].phis.clone() {
            let Op::Phi(incoming) = self.insts[id as usize].op.clone() else {
                continue;
            };
            let ty = self.insts[id as usize].ty;
            let (back, mut rest): (Vec<_>, Vec<_>) =
                incoming.into_iter().partition(|(_, b)| from.contains(b));
            if back.is_empty() {
                continue;
            }
            let joined = self.phi(latch, ty);
            self.set_phi(joined, back);
            rest.push((joined, latch));
            self.insts[id as usize].op = Op::Phi(rest);
        }
    }

    // A block has two successors, so at most one pair per block. Move
    // the edge to the outer header (reached first).
    kept.sort_unstable();
    for pair in kept.windows(2) {
        let [(b, _, header), (also, ..)] = *pair else {
            unreachable!()
        };
        if b != also {
            continue;
        }
        let latch = self.new_block();
        self.redirect(b, header, latch);
        self.blocks[latch].term = Some(Term::Br(header));
        for &id in &self.blocks[header].phis {
            if let Op::Phi(incoming) = &mut self.insts[id as usize].op {
                for (_, from) in incoming.iter_mut().filter(|(_, from)| *from == b) {
                    *from = latch;
                }
            }
        }
    }
}

pub(crate) fn successors(&self, b: usize) -> Succs {
    successors(self.blocks[b].term)
}

/// Makes `b`'s edges to `from` go to `to`.
pub(crate) fn redirect(&mut self, b: usize, from: usize, to: usize) {
    let redirect = |t: usize| if t == from { to } else { t };
    self.blocks[b].term = match self.blocks[b].term {
        Some(Term::Br(t)) => Some(Term::Br(redirect(t))),
        Some(Term::CondBr(c, t, f)) => Some(Term::CondBr(c, redirect(t), redirect(f))),
        other => other,
    };
}

pub fn md_str(&mut self, s: &str) -> Md {
    self.mds.push(MdDef::Str(s.into()));
    Md(self.mds.len() as u32 - 1)
}

pub fn md_value(&mut self, v: V) -> Md {
    let ty = self.type_of(v);
    self.mds.push(MdDef::Value(ty, v));
    Md(self.mds.len() as u32 - 1)
}

pub fn md_node(&mut self, ops: Vec<Option<Md>>) -> Md {
    self.mds.push(MdDef::Node(ops));
    Md(self.mds.len() as u32 - 1)
}

pub fn named_md(&mut self, name: &str, nodes: Vec<Md>) {
    self.named.push((name.into(), nodes));
}

/// The module as bitcode.
/// Which instructions are written: every body instruction, the branch
/// conditions, and whatever they read, transitively (a phi nothing reads
/// is dropped). A worklist visits each instruction once, so a long chain
/// of merges costs one pass, not one pass per merge.
pub(crate) fn live(&self) -> Vec<bool> {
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
    for b in &self.blocks {
        for &i in &b.body {
            mark(&mut live, &mut work, V::Inst(i));
        }
        if let Some(Term::CondBr(c, ..)) = b.term {
            mark(&mut live, &mut work, c);
        }
    }
    while let Some(i) = work.pop() {
        for_each_operand(&self.insts[i as usize].op, |v| {
            mark(&mut live, &mut work, v)
        });
    }
    live
}

#[cfg(test)]
pub(crate) fn cmp_preds(&self) -> Vec<u8> {
    self.insts
        .iter()
        .filter_map(|i| {
            if let Op::Cmp(p, ..) = &i.op {
                Some(*p)
            } else {
                None
            }
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn select_count(&self) -> usize {
    self.insts
        .iter()
        .filter(|i| matches!(i.op, Op::Select(..)))
        .count()
}

#[cfg(test)]
pub(crate) fn select_operands(&self, v: V) -> Option<(V, V, V)> {
    let V::Inst(i) = v else {
        return None;
    };
    match self.insts.get(i as usize)?.op {
        Op::Select(c, t, f) => Some((c, t, f)),
        _ => None,
    }
}
}
