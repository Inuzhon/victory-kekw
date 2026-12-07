use super::*;

impl Module {
/// Splits conditional entry edge `entry_pred -> header` into
/// `entry_pred -> ph -> header`, updating header phis, `tree`, and outer
/// loop memberships.
pub(super) fn split_preheader(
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
pub(super) fn licm(&mut self) -> bool {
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
pub(super) fn simplify_guarded_uses(&mut self) -> bool {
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

        fn from_value(insts: &[super::super::Inst], v: V) -> Self {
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

    fn implied_true(insts: &[super::super::Inst], v: V, s: &Conj, depth: u8) -> bool {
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
        insts: &[super::super::Inst],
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

    fn implied_false_from_false(insts: &[super::super::Inst], v: V, g_false: u32, depth: u8) -> bool {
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
        insts: &[super::super::Inst],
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
        insts: &[super::super::Inst],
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
        insts: &[super::super::Inst],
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
    let subst_val = |insts: &[super::super::Inst],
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
pub(super) fn prune(&mut self) -> bool {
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

/// [`FOLD`]: simplifies the reachable CFG by folding same-target
/// conditional branches (`CondBr(_, t, t)` -> `Br(t)`), threading empty
/// phi-free trampolines into phi-free targets, and coalescing
/// single-predecessor unconditional chains (`a: Br(b)` into `a`).
///
/// Keeping fallthrough blocks unified exposes cross-block [`LOADS`] reuse
/// and [`BARRIERS`] coalescing on the next round and trims DXIL blocks.
pub(super) fn simplify_cfg(&mut self) -> bool {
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
pub(super) fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
    match &self.insts[i as usize].op {
        Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
        Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
        _ => false,
    }
}

/// Removes dead instructions and phis from reachable blocks and empties
/// unreachable blocks (leaving function/global tables to [`Self::drop_dead`]).
pub(super) fn drop_dead_insts(&mut self) {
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
pub(super) fn drop_dead(&mut self) {
    self.drop_dead_insts();
    self.drop_unused_functions();
    self.drop_unused_globals();
}

/// See [`Usage`]: over the blocks reached from the entry.
pub(crate) fn usage(&self) -> Usage {
    let mut u = Usage::default();
    let reached = self.reached();
    let wide = |ty: Ty| self.types[ty.0 as usize] == TypeDef::Int(64);
    // The first field of a handle's annotation: its kind, with the UAV
    // bit; the second: the component type and count.
    let annotation = |h: V| -> Option<(i64, i64)> {
        let V::Inst(a) = h else { return None };
        let Op::Call(f, args) = &self.insts[a as usize].op else {
            return None;
        };
        if self.funcs[*f as usize].name != "dx.op.annotateHandle" {
            return None;
        }
        let V::Const(props) = *args.get(2)? else {
            return None;
        };
        let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
            return None;
        };
        match (
            &self.consts[fields[0] as usize].1,
            &self.consts[fields[1] as usize].1,
        ) {
            (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
            _ => None,
        }
    };
    for (_, blk) in self.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
        for &i in blk.phis.iter().chain(&blk.body) {
            let inst = &self.insts[i as usize];
            u.int64 |= wide(inst.ty);
            for_each_operand(&inst.op, |v| u.int64 |= wide(self.type_of(v)));
            let Op::Call(f, args) = &inst.op else {
                continue;
            };
            let name = self.funcs[*f as usize].name.as_str();
            let name = name.strip_prefix("dx.op.").unwrap_or(name);
            if name.starts_with("wave") || name.starts_with("quad") {
                u.wave_ops = true;
            } else if name == "createHandleFromHeap" {
                match args.get(2).and_then(|&s| self.int_k(s)) {
                    Some((_, 0)) => u.heap_views = true,
                    _ => u.heap_samplers = true,
                }
            } else if name == "annotateHandle" {
                u.rovs |= annotation(V::Inst(i)).is_some_and(|(kind, _)| kind & 0x2000 != 0);
            } else if name.starts_with("atomic") && name.ends_with(".i64") {
                u.atomic64 = true;
            } else if name == "allocateRayQuery" || name.starts_with("rayQuery_") {
                u.raytracing_tier_1_1 = true;
            } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                u.typed_uav_loads |= args.get(1).and_then(|&h| annotation(h)).is_none_or(
                    |(kind, components)| kind & 0x1000 != 0 && components >> 8 & 0xff > 1,
                );
            }
        }
    }
    u
}

/// The DXIL validator rejects globals whose last use was removed, including
/// group-shared exchange slots in unreachable blocks.
pub(super) fn drop_unused_globals(&mut self) {
    if self.globals.is_empty() {
        return;
    }
    let mut used = vec![false; self.globals.len()];
    for blk in &self.blocks {
        for &i in blk.phis.iter().chain(&blk.body) {
            for_each_operand(&self.insts[i as usize].op, |v| {
                if let V::Global(g) = v {
                    used[g as usize] = true;
                }
            });
        }
    }
    for md in &self.mds {
        if let MdDef::Value(_, V::Global(g)) = md {
            used[*g as usize] = true;
        }
    }
    if used.iter().all(|&u| u) {
        return;
    }
    let mut new = vec![u32::MAX; used.len()];
    for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
        new[old] = next as u32;
    }
    let mut old = 0;
    self.globals.retain(|_| {
        old += 1;
        used[old - 1]
    });
    let renumber = |v: V| match v {
        V::Global(g) if used[g as usize] => V::Global(new[g as usize]),
        v => v,
    };
    for inst in &mut self.insts {
        map_operands(&mut inst.op, renumber);
    }
    for md in &mut self.mds {
        if let MdDef::Value(_, v) = md {
            *v = renumber(*v);
        }
    }
}

/// Declarations no remaining call names leave the module (the validator
/// refuses an external function nothing uses); the others keep their
/// order, so `main` stays function 0.
pub(super) fn drop_unused_functions(&mut self) {
    let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
    for blk in &self.blocks {
        for &i in blk.phis.iter().chain(&blk.body) {
            if let Op::Call(f, _) = self.insts[i as usize].op {
                used[f as usize] = true;
            }
        }
    }
    for md in &self.mds {
        if let MdDef::Value(_, V::Func(f)) = md {
            used[*f as usize] = true;
        }
    }
    if used.iter().all(|&u| u) {
        return;
    }
    let mut new = vec![u32::MAX; used.len()];
    for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
        new[old] = next as u32;
    }
    let mut old = 0;
    self.funcs.retain(|_| {
        old += 1;
        used[old - 1]
    });
    self.func_ids = self
        .funcs
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.clone(), i as u32))
        .collect();
    // Instructions that left their block keep a stale number: nothing
    // reads them again.
    for inst in &mut self.insts {
        if let Op::Call(f, _) = &mut inst.op
            && used[*f as usize]
        {
            *f = new[*f as usize];
        }
    }
    for md in &mut self.mds {
        if let MdDef::Value(_, V::Func(f)) = md {
            *f = new[*f as usize];
        }
    }
}
}
