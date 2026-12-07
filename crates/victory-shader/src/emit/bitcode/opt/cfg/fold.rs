use super::*;

impl Module {
/// [`FOLD`]: backward guarded-demand simplification.
///
/// When an instruction's result is only observed under a conjunction of `i1`
/// guards (or a single negated guard), any pure, non-trapping, per-lane
/// instruction feeding it may unwrap matching or logically implied
/// `select(c, t, f)` operands directly to `t` (or `f`) and fold implied `i1`
/// operands to constants. This breaks long `bitcast -> op -> bitcast ->
/// select(g, _, old)` chains—including across narrowed nested guards
/// `and(g, inner)`—so `simplify` cancels paired bitcasts and `DEAD` drops
/// intermediate guarded selects.
pub(crate) fn simplify_guarded_uses(&mut self) -> bool {
    const MAX_CONJ: usize = 8;

    /// Small sorted, deduplicated set of `i1` `V::Inst` atoms known to be `true`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Conj {
        items: [u32; MAX_CONJ],
        len: u8,
    }

    impl Conj {
        const EMPTY: Self = Self {
            items: [0; MAX_CONJ],
            len: 0,
        };

        fn contains(&self, id: u32) -> bool {
            self.items[..self.len as usize].binary_search(&id).is_ok()
        }

        fn insert(&mut self, id: u32) {
            let slice = &self.items[..self.len as usize];
            if let Err(pos) = slice.binary_search(&id)
                && (self.len as usize) < MAX_CONJ
            {
                let len = self.len as usize;
                self.items.copy_within(pos..len, pos + 1);
                self.items[pos] = id;
                self.len += 1;
            }
        }

        fn from_value(insts: &[super::super::super::Inst], v: V) -> Self {
            let mut out = Self::EMPTY;
            let mut stack = [(v, 8u8); 16];
            let mut sp = 1usize;
            while sp > 0 {
                sp -= 1;
                let (cur, depth) = stack[sp];
                let V::Inst(id) = cur else { continue };
                if depth > 0
                    && let Op::Bin(Bin::And, a, b) = insts[id as usize].op
                    && sp + 2 <= stack.len()
                {
                    stack[sp] = (b, depth - 1);
                    stack[sp + 1] = (a, depth - 1);
                    sp += 2;
                } else {
                    out.insert(id);
                }
            }
            out
        }

        fn intersect(self, other: Self) -> Self {
            let mut out = Self::EMPTY;
            let (mut i, mut j) = (0usize, 0usize);
            let (a, b) = (
                &self.items[..self.len as usize],
                &other.items[..other.len as usize],
            );
            while i < a.len() && j < b.len() {
                match a[i].cmp(&b[j]) {
                    std::cmp::Ordering::Less => i += 1,
                    std::cmp::Ordering::Greater => j += 1,
                    std::cmp::Ordering::Equal => {
                        out.items[out.len as usize] = a[i];
                        out.len += 1;
                        i += 1;
                        j += 1;
                    }
                }
            }
            out
        }

        fn union(mut self, other: Self) -> Self {
            for &id in &other.items[..other.len as usize] {
                self.insert(id);
            }
            self
        }

        fn filter_dom(self, def_block: &[usize], idom: &[usize], b: usize) -> Self {
            let mut out = Self::EMPTY;
            for &id in &self.items[..self.len as usize] {
                let gb = def_block[id as usize];
                if gb != usize::MAX && gb != b && dominates(idom, gb, b) {
                    out.items[out.len as usize] = id;
                    out.len += 1;
                }
            }
            out
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Demand {
        Unused,
        UnderTrue(Conj),
        UnderFalse(u32),
        Any,
    }

    impl Demand {
        fn join(self, other: Self) -> Self {
            match (self, other) {
                (Self::Unused, x) | (x, Self::Unused) => x,
                (Self::UnderTrue(a), Self::UnderTrue(b)) => {
                    let inter = a.intersect(b);
                    if inter.len > 0 {
                        Self::UnderTrue(inter)
                    } else {
                        Self::Any
                    }
                }
                (Self::UnderFalse(a), Self::UnderFalse(b)) if a == b => Self::UnderFalse(a),
                _ => Self::Any,
            }
        }
    }

    fn implied_true(insts: &[super::super::super::Inst], v: V, s: &Conj, depth: u8) -> bool {
        let V::Inst(id) = v else { return false };
        if s.contains(id) {
            return true;
        }
        if depth == 0 {
            return false;
        }
        match insts[id as usize].op {
            Op::Bin(Bin::And, a, b) => {
                implied_true(insts, a, s, depth - 1) && implied_true(insts, b, s, depth - 1)
            }
            Op::Bin(Bin::Or, a, b) => {
                implied_true(insts, a, s, depth - 1) || implied_true(insts, b, s, depth - 1)
            }
            _ => false,
        }
    }

    fn implied_false_from_true(
        insts: &[super::super::super::Inst],
        types: &[TypeDef],
        consts: &[(Ty, Const)],
        v: V,
        s: &Conj,
        depth: u8,
    ) -> bool {
        let V::Inst(id) = v else { return false };
        if depth == 0 {
            return false;
        }
        match insts[id as usize].op {
            Op::Bin(Bin::Xor, a, b)
                if matches!(types[insts[id as usize].ty.0 as usize], TypeDef::Int(1)) =>
            {
                let is_true = |x: V| match x {
                    V::Const(c) => matches!(
                        consts.get(c as usize),
                        Some((t, Const::Int(k)))
                            if matches!(types[t.0 as usize], TypeDef::Int(1)) && (*k & 1) != 0
                    ),
                    _ => false,
                };
                (is_true(b) && implied_true(insts, a, s, depth - 1))
                    || (is_true(a) && implied_true(insts, b, s, depth - 1))
            }
            Op::Bin(Bin::And, a, b) => {
                implied_false_from_true(insts, types, consts, a, s, depth - 1)
                    || implied_false_from_true(insts, types, consts, b, s, depth - 1)
            }
            _ => false,
        }
    }

    fn implied_false_from_false(insts: &[super::super::super::Inst], v: V, g_false: u32, depth: u8) -> bool {
        let V::Inst(id) = v else { return false };
        if id == g_false {
            return true;
        }
        if depth == 0 {
            return false;
        }
        if let Op::Bin(Bin::And, a, b) = insts[id as usize].op {
            return implied_false_from_false(insts, a, g_false, depth - 1)
                || implied_false_from_false(insts, b, g_false, depth - 1);
        }
        false
    }

    fn implied_cond(
        insts: &[super::super::super::Inst],
        types: &[TypeDef],
        consts: &[(Ty, Const)],
        c: V,
        d: Demand,
    ) -> Option<bool> {
        match d {
            Demand::UnderTrue(ref s) if implied_true(insts, c, s, 8) => Some(true),
            Demand::UnderTrue(ref s)
                if implied_false_from_true(insts, types, consts, c, s, 8) =>
            {
                Some(false)
            }
            Demand::UnderFalse(gf) if implied_false_from_false(insts, c, gf, 8) => Some(false),
            _ => None,
        }
    }

    fn unwrap_select(
        insts: &[super::super::super::Inst],
        types: &[TypeDef],
        consts: &[(Ty, Const)],
        mut v: V,
        d: Demand,
    ) -> V {
        while let V::Inst(s) = v
            && let Op::Select(c, t, f) = insts[s as usize].op
            && let Some(want) = implied_cond(insts, types, consts, c, d)
        {
            v = if want { t } else { f };
        }
        v
    }

    fn can_propagate(
        insts: &[super::super::super::Inst],
        types: &[TypeDef],
        funcs: &[Func],
        effects: &[Effect],
        i: u32,
    ) -> bool {
        let inst = &insts[i as usize];
        match &inst.op {
            Op::Bin(Bin::UDiv | Bin::SDiv | Bin::URem, _, _)
                if matches!(types[inst.ty.0 as usize], TypeDef::Int(_)) =>
            {
                false
            }
            Op::Bin(..) | Op::Cmp(..) | Op::Cast(..) | Op::Extract(..) | Op::Select(..) => true,
            Op::Call(f, _) => {
                if effects[*f as usize] != Effect::Pure {
                    return false;
                }
                let name = funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                Module::is_speculatable_pure_call(name)
            }
            _ => false,
        }
    }

    if self.blocks.is_empty() || self.insts.is_empty() {
        return false;
    }
    let tree = self.dominator_tree();
    let effects = self.effects();
    let mut def_block = vec![usize::MAX; self.insts.len()];
    for &b in &tree.order {
        for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
            def_block[i as usize] = b;
        }
    }

    let mut demand = vec![Demand::Unused; self.insts.len()];
    let mut in_work = vec![false; self.insts.len()];
    let mut work: Vec<u32> = Vec::new();
    let push = |demand: &mut [Demand],
                in_work: &mut [bool],
                work: &mut Vec<u32>,
                v: V,
                d: Demand| {
        if let V::Inst(idx) = v {
            let u = idx as usize;
            if def_block[u] != usize::MAX {
                let merged = demand[u].join(d);
                if merged != demand[u] {
                    demand[u] = merged;
                    if !in_work[u] {
                        in_work[u] = true;
                        work.push(idx);
                    }
                }
            }
        }
    };

    for &b in &tree.order {
        for &i in &self.blocks[b].body {
            if self.has_effect(&effects, i) {
                push(&mut demand, &mut in_work, &mut work, V::Inst(i), Demand::Any);
            }
        }
        if let Some(Term::CondBr(c, ..)) = self.blocks[b].term {
            push(&mut demand, &mut in_work, &mut work, c, Demand::Any);
        }
    }

    while let Some(i) = work.pop() {
        in_work[i as usize] = false;
        let d = demand[i as usize];
        match &self.insts[i as usize].op {
            Op::Select(c, t, f) => {
                if let Some(want) =
                    implied_cond(&self.insts, &self.types, &self.consts, *c, d)
                {
                    push(&mut demand, &mut in_work, &mut work, *c, Demand::Any);
                    let active = if want { *t } else { *f };
                    push(&mut demand, &mut in_work, &mut work, active, d);
                } else {
                    match d {
                        Demand::UnderTrue(s) => {
                            push(&mut demand, &mut in_work, &mut work, *c, d);
                            let c_conj = Conj::from_value(&self.insts, *c);
                            let td = Demand::UnderTrue(s.union(c_conj));
                            push(&mut demand, &mut in_work, &mut work, *t, td);
                            push(&mut demand, &mut in_work, &mut work, *f, d);
                        }
                        Demand::UnderFalse(_) => {
                            push(&mut demand, &mut in_work, &mut work, *c, d);
                            push(&mut demand, &mut in_work, &mut work, *t, d);
                            push(&mut demand, &mut in_work, &mut work, *f, d);
                        }
                        Demand::Any => {
                            push(&mut demand, &mut in_work, &mut work, *c, Demand::Any);
                            let c_conj = Conj::from_value(&self.insts, *c);
                            let td = if c_conj.len > 0 {
                                Demand::UnderTrue(c_conj)
                            } else {
                                Demand::Any
                            };
                            let fd = match *c {
                                V::Inst(cid) => Demand::UnderFalse(cid),
                                _ => Demand::Any,
                            };
                            push(&mut demand, &mut in_work, &mut work, *t, td);
                            push(&mut demand, &mut in_work, &mut work, *f, fd);
                        }
                        Demand::Unused => {}
                    }
                }
            }
            Op::Bin(Bin::And, a, b)
                if matches!(self.types[self.insts[i as usize].ty.0 as usize], TypeDef::Int(1)) =>
            {
                let (first, second) = if *a <= *b { (*a, *b) } else { (*b, *a) };
                push(&mut demand, &mut in_work, &mut work, first, d);
                let f_conj = Conj::from_value(&self.insts, first);
                let second_d = match d {
                    Demand::UnderTrue(s) => Demand::UnderTrue(s.union(f_conj)),
                    Demand::Any if f_conj.len > 0 => Demand::UnderTrue(f_conj),
                    _ => d,
                };
                push(&mut demand, &mut in_work, &mut work, second, second_d);
            }
            Op::Phi(inc) => {
                let pb = def_block[i as usize];
                let prop = match d {
                    Demand::UnderTrue(s) => {
                        let dom = s.filter_dom(&def_block, &tree.idom, pb);
                        if dom.len > 0 {
                            Demand::UnderTrue(dom)
                        } else {
                            Demand::Any
                        }
                    }
                    Demand::UnderFalse(gf) => {
                        let gb = def_block[gf as usize];
                        if gb != usize::MAX && gb != pb && dominates(&tree.idom, gb, pb) {
                            Demand::UnderFalse(gf)
                        } else {
                            Demand::Any
                        }
                    }
                    _ => Demand::Any,
                };
                for &(v, _) in inc {
                    push(&mut demand, &mut in_work, &mut work, v, prop);
                }
            }
            op => {
                let prop = if can_propagate(&self.insts, &self.types, &self.funcs, &effects, i) {
                    d
                } else {
                    Demand::Any
                };
                for_each_operand(op, |v| {
                    push(&mut demand, &mut in_work, &mut work, v, prop);
                });
            }
        }
    }

    if !demand
        .iter()
        .any(|d| matches!(d, Demand::UnderTrue(_) | Demand::UnderFalse(_)))
    {
        return false;
    }
    let (true_k, false_k) = (self.bool(true), self.bool(false));
    let subst_val = |insts: &[super::super::super::Inst],
                     types: &[TypeDef],
                     consts: &[(Ty, Const)],
                     v: V,
                     d: Demand|
     -> V {
        let nv = unwrap_select(insts, types, consts, v, d);
        match implied_cond(insts, types, consts, nv, d) {
            Some(true) => true_k,
            Some(false) => false_k,
            None => nv,
        }
    };
    let mut changed = false;

    // Rewrite phis first (they only mutate `Op::Phi`), then walk bodies in
    // reverse RPO and reverse instruction order so every consumer inspects
    // `Select`/`Bin` definitions before those definitions are mutated.
    for &b in &tree.order {
        for n in 0..self.blocks[b].phis.len() {
            let p = self.blocks[b].phis[n];
            let pd = match demand[p as usize] {
                Demand::UnderTrue(s) => {
                    let dom = s.filter_dom(&def_block, &tree.idom, b);
                    if dom.len > 0 {
                        Demand::UnderTrue(dom)
                    } else {
                        continue;
                    }
                }
                Demand::UnderFalse(gf) => {
                    let gb = def_block[gf as usize];
                    if gb != usize::MAX && gb != b && dominates(&tree.idom, gb, b) {
                        Demand::UnderFalse(gf)
                    } else {
                        continue;
                    }
                }
                _ => continue,
            };
            let Op::Phi(ref inc) = self.insts[p as usize].op else {
                continue;
            };
            let mut updated: Option<Vec<(V, usize)>> = None;
            for (idx, &(v, _)) in inc.iter().enumerate() {
                let nv = subst_val(&self.insts, &self.types, &self.consts, v, pd);
                if nv != v {
                    let buf = updated.get_or_insert_with(|| inc.clone());
                    buf[idx].0 = nv;
                }
            }
            if let Some(buf) = updated {
                self.insts[p as usize].op = Op::Phi(buf);
                changed = true;
            }
        }
    }

    for &b in tree.order.iter().rev() {
        for n in (0..self.blocks[b].body.len()).rev() {
            let i = self.blocks[b].body[n];
            let d = demand[i as usize];
            if d == Demand::Unused {
                continue;
            }
            match self.insts[i as usize].op {
                Op::Select(c, t, f) => {
                    if implied_cond(&self.insts, &self.types, &self.consts, c, d).is_some() {
                        // Every live consumer unwraps `i` directly.
                        continue;
                    }
                    match d {
                        Demand::UnderTrue(s) => {
                            let c_conj = Conj::from_value(&self.insts, c);
                            let td = Demand::UnderTrue(s.union(c_conj));
                            let nc = subst_val(&self.insts, &self.types, &self.consts, c, d);
                            let nt = subst_val(&self.insts, &self.types, &self.consts, t, td);
                            let nf = subst_val(&self.insts, &self.types, &self.consts, f, d);
                            if (nc, nt, nf) != (c, t, f) {
                                self.insts[i as usize].op = Op::Select(nc, nt, nf);
                                changed = true;
                            }
                        }
                        Demand::UnderFalse(_) => {
                            let nc = subst_val(&self.insts, &self.types, &self.consts, c, d);
                            let nt = subst_val(&self.insts, &self.types, &self.consts, t, d);
                            let nf = subst_val(&self.insts, &self.types, &self.consts, f, d);
                            if (nc, nt, nf) != (c, t, f) {
                                self.insts[i as usize].op = Op::Select(nc, nt, nf);
                                changed = true;
                            }
                        }
                        Demand::Any => {
                            let c_conj = Conj::from_value(&self.insts, c);
                            let nt = if c_conj.len > 0 {
                                subst_val(
                                    &self.insts,
                                    &self.types,
                                    &self.consts,
                                    t,
                                    Demand::UnderTrue(c_conj),
                                )
                            } else {
                                t
                            };
                            let nf = match c {
                                V::Inst(cid) => subst_val(
                                    &self.insts,
                                    &self.types,
                                    &self.consts,
                                    f,
                                    Demand::UnderFalse(cid),
                                ),
                                _ => f,
                            };
                            if (nt, nf) != (t, f) {
                                self.insts[i as usize].op = Op::Select(c, nt, nf);
                                changed = true;
                            }
                        }
                        Demand::Unused => {}
                    }
                }
                Op::Bin(Bin::And, a, b)
                    if matches!(
                        self.types[self.insts[i as usize].ty.0 as usize],
                        TypeDef::Int(1)
                    ) =>
                {
                    let (a_is_first, first, second) = if a <= b {
                        (true, a, b)
                    } else {
                        (false, b, a)
                    };
                    let f_conj = Conj::from_value(&self.insts, first);
                    let second_d = match d {
                        Demand::UnderTrue(s) => Demand::UnderTrue(s.union(f_conj)),
                        Demand::Any if f_conj.len > 0 => Demand::UnderTrue(f_conj),
                        _ => d,
                    };
                    let nfirst = match d {
                        Demand::UnderTrue(_) | Demand::UnderFalse(_) => {
                            subst_val(&self.insts, &self.types, &self.consts, first, d)
                        }
                        _ => first,
                    };
                    let nsecond = match second_d {
                        Demand::UnderTrue(_) | Demand::UnderFalse(_) => {
                            subst_val(&self.insts, &self.types, &self.consts, second, second_d)
                        }
                        _ => second,
                    };
                    let (na, nb) = if a_is_first {
                        (nfirst, nsecond)
                    } else {
                        (nsecond, nfirst)
                    };
                    if (na, nb) != (a, b) {
                        self.insts[i as usize].op = Op::Bin(Bin::And, na, nb);
                        changed = true;
                    }
                }
                _ => {
                    if !matches!(d, Demand::UnderTrue(_) | Demand::UnderFalse(_))
                        || !can_propagate(&self.insts, &self.types, &self.funcs, &effects, i)
                    {
                        continue;
                    }
                    let mut op = self.insts[i as usize].op.clone();
                    let mut inst_changed = false;
                    map_operands(&mut op, |v| {
                        let nv = subst_val(&self.insts, &self.types, &self.consts, v, d);
                        if nv != v {
                            inst_changed = true;
                        }
                        nv
                    });
                    if inst_changed {
                        self.insts[i as usize].op = op;
                        changed = true;
                    }
                }
            }
        }
    }
    changed
}

/// [`FOLD`]: a branch on a constant goes one way. The side not taken
/// loses the branching block's values at its joins, and so do the joins
/// of blocks that nothing reaches any more. Returns whether a branch
/// changed.
pub(crate) fn prune(&mut self) -> bool {
    let mut changed = false;
    for b in 0..self.blocks.len() {
        let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
            continue;
        };
        // Both sides one block: two edges into it, left as they are.
        if t == f {
            continue;
        }
        let Some((_, k)) = self.int_k(c) else {
            continue;
        };
        let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
        self.blocks[b].term = Some(Term::Br(taken));
        changed = true;
        for n in 0..self.blocks[not].phis.len() {
            let p = self.blocks[not].phis[n];
            if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                incoming.retain(|&(_, from)| from != b);
            }
        }
    }
    if !changed {
        return false;
    }
    let reached = self.reached();
    let (blocks, insts) = (&self.blocks, &mut self.insts);
    for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
        for &p in &blk.phis {
            if let Op::Phi(incoming) = &mut insts[p as usize].op {
                incoming.retain(|&(_, from)| reached[from]);
            }
        }
    }
    true
}
}
