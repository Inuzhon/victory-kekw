use super::*;

impl Module {
/// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
pub(crate) fn optimise(&mut self, passes: u32) {
    if passes & (FOLD | REUSE | FACTS | LOADS | LICM | BARRIERS) != 0 {
        // Values merged in one round can make two joins the same in
        // the next (a loop's registers that only go round), a branch
        // that goes one way leaves blocks with one way in, and LICM
        // exposes hoisted pure values to REUSE/FOLD outside the loop.
        for _ in 0..4 {
            let mut changed = false;
            if passes & (FOLD | REUSE | FACTS | LOADS | BARRIERS) != 0 {
                changed |= self.merge(passes);
            }
            if passes & FOLD != 0 {
                changed |= self.simplify_guarded_uses();
                changed |= self.prune();
                if passes & DEAD != 0 {
                    // Drop dead ALU and unread phis first so dead diamonds
                    // become empty trampolines for `simplify_cfg`.
                    self.drop_dead_insts();
                }
                changed |= self.simplify_cfg();
            }
            if passes & LICM != 0 {
                changed |= self.licm();
            }
            if !changed {
                break;
            }
        }
    }
    if passes & DEAD != 0 {
        self.drop_dead();
    }
}

/// Per function: what a call of it does.
pub(super) fn effects(&self) -> Vec<Effect> {
    self.funcs.iter().map(effect).collect()
}

/// The blocks reached from the entry.
pub(super) fn reached(&self) -> Vec<bool> {
    let mut seen = vec![false; self.blocks.len()];
    if self.blocks.is_empty() {
        return seen;
    }
    let mut stack = vec![0usize];
    seen[0] = true;
    while let Some(b) = stack.pop() {
        for &s in successors(self.blocks[b].term).iter() {
            if !seen[s] {
                seen[s] = true;
                stack.push(s);
            }
        }
    }
    seen
}

pub(super) fn dominator_tree(&self) -> Tree {
    let n = self.blocks.len();
    let succs = |b: usize| successors(self.blocks[b].term);
    // Reverse postorder, as `write` lays the blocks out.
    let mut seen = vec![false; n];
    let mut post = Vec::new();
    let mut stack = vec![(0usize, 0usize)];
    seen[0] = true;
    while let Some(top) = stack.last_mut() {
        let (b, k) = *top;
        top.1 += 1;
        match succs(b).get(k) {
            Some(&s) if !seen[s] => {
                seen[s] = true;
                stack.push((s, 0));
            }
            Some(_) => {}
            None => {
                post.push(b);
                stack.pop();
            }
        }
    }
    post.reverse();
    let order = post;
    let mut number = vec![usize::MAX; n];
    for (k, &b) in order.iter().enumerate() {
        number[b] = k;
    }
    let mut preds = vec![Vec::new(); n];
    for &b in &order {
        for &s in succs(b).iter() {
            preds[s].push(b);
        }
    }
    // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
    let mut idom = vec![usize::MAX; n];
    idom[0] = 0;
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &order[1..] {
            let mut new = usize::MAX;
            for &p in &preds[b] {
                if idom[p] == usize::MAX {
                    continue;
                }
                if new == usize::MAX {
                    new = p;
                    continue;
                }
                let (mut x, mut y) = (p, new);
                while x != y {
                    while number[x] > number[y] {
                        x = idom[x];
                    }
                    while number[y] > number[x] {
                        y = idom[y];
                    }
                }
                new = x;
            }
            if idom[b] != new {
                idom[b] = new;
                changed = true;
            }
        }
    }
    let mut children = vec![Vec::new(); n];
    for &b in &order[1..] {
        children[idom[b]].push(b);
    }
    Tree {
        order,
        children,
        preds,
        idom,
    }
}

/// Notes that `v` (an i1) is `holds` in the block being walked, and what
/// follows from it for the values `v` was made of.
pub(super) fn learn(
    &self,
    repl: &[Option<V>],
    v: V,
    holds: bool,
    facts: &mut Facts,
    learned: &mut Learned,
    depth: u32,
) {
    let v = resolve(repl, v);
    let V::Inst(i) = v else { return };
    if facts.bits.contains_key(&v) {
        return;
    }
    facts.bits.insert(v, holds);
    learned.bits.push(v);
    if depth == 0 {
        return;
    }
    match self.insts[i as usize].op {
        // Both terms of an `and` that holds hold; neither of an `or`
        // that does not.
        Op::Bin(Bin::And, a, b) if holds => {
            self.learn(repl, a, true, facts, learned, depth - 1);
            self.learn(repl, b, true, facts, learned, depth - 1);
        }
        Op::Bin(Bin::Or, a, b) if !holds => {
            self.learn(repl, a, false, facts, learned, depth - 1);
            self.learn(repl, b, false, facts, learned, depth - 1);
        }
        Op::Bin(Bin::Xor, a, b) => {
            let (a, b) = (resolve(repl, a), resolve(repl, b));
            let (x, k) = match (self.int_k(a), self.int_k(b)) {
                (None, Some((1, k))) => (a, k),
                (Some((1, k)), None) => (b, k),
                _ => return,
            };
            self.learn(repl, x, holds != (k != 0), facts, learned, depth - 1);
        }
        // The comparison itself and its opposite, both canonicalised so
        // flipped operands (`b > a` vs `a < b`) hit the same entry.
        Op::Cmp(p, a, b) => {
            let (a, b) = (resolve(repl, a), resolve(repl, b));
            for (key, val) in [
                (canonical_cmp(p, a, b), holds),
                (canonical_cmp(opposite(p), a, b), !holds),
            ] {
                if let std::collections::hash_map::Entry::Vacant(e) =
                    facts.compares.entry(key)
                {
                    e.insert(val);
                    learned.compares.push(key);
                }
            }
        }
        _ => {}
    }
}
}


/// Whether block `a` dominates block `b` in the dominator tree `idom`.
pub(crate) fn dominates(idom: &[usize], a: usize, b: usize) -> bool {
    if a >= idom.len() || b >= idom.len() || idom[a] == usize::MAX || idom[b] == usize::MAX {
        return false;
    }
    let mut cur = b;
    loop {
        if cur == a {
            return true;
        }
        if cur == 0 {
            return false;
        }
        cur = idom[cur];
    }
}

/// The comparison that holds exactly when `p` does not (floats 0-15,
/// integers 32-41).
pub(crate) fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// Canonical `(pred, a, b)` for comparison equivalence: symmetric predicates
/// order operands `a <= b`, and greater-than predicates flip to less-than by
/// swapping `(a, b)`. Preserves IEEE-754 NaN semantics for every float
/// predicate (ordered stays ordered, unordered stays unordered).
pub(crate) fn canonical_cmp(p: u8, a: V, b: V) -> (u8, V, V) {
    match p {
        pred::EQ
        | pred::NE
        | pred::OEQ
        | pred::UEQ
        | pred::ONE
        | pred::UNE
        | pred::ORD
        | pred::UNO => {
            if b < a {
                (p, b, a)
            } else {
                (p, a, b)
            }
        }
        pred::IUGT => (pred::IULT, b, a),
        pred::IUGE => (pred::IULE, b, a),
        pred::SGT => (pred::SLT, b, a),
        pred::SGE => (pred::SLE, b, a),
        pred::OGT => (pred::OLT, b, a),
        pred::OGE => (pred::OLE, b, a),
        pred::UGT => (pred::ULT, b, a),
        pred::UGE => (pred::ULE, b, a),
        _ => (p, a, b),
    }
}
