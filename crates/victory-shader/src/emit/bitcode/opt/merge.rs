use super::*;

impl Module {
/// What kind of instruction `i` is for merging.
pub(super) fn class(&self, effects: &[Effect], i: u32) -> Effect {
    match &self.insts[i as usize].op {
        Op::Bin(..)
        | Op::Cast(..)
        | Op::Cmp(..)
        | Op::Select(..)
        | Op::Extract(..)
        | Op::Gep(..) => Effect::Pure,
        Op::VolatileLoad(_) => Effect::Reads,
        Op::Load(p) => {
            // A constant table reads the same whatever is stored (walk
            // arbitrarily deep GEP chains).
            let mut cur = *p;
            for _ in 0..=self.insts.len() {
                match cur {
                    V::Global(g) if self.globals[g as usize].init.is_some() => {
                        return Effect::Pure;
                    }
                    V::Inst(g) => match &self.insts[g as usize].op {
                        Op::Gep(_, base, _) => cur = *base,
                        _ => break,
                    },
                    _ => break,
                }
            }
            Effect::Reads
        }
        Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Effect::Writes,
        Op::Phi(_) => Effect::Lanes,
        Op::Call(f, _) => effects[*f as usize],
    }
}

pub(super) fn key(&self, i: u32) -> Option<Key> {
    let inst = &self.insts[i as usize];
    Some(match &inst.op {
        Op::Bin(op, a, b) => {
            // Integer sums, products and bit operations whichever way
            // round; float ones as written (which NaN an operation of
            // two NaNs gives is the hardware's choice by operand).
            let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && self.int_bits(inst.ty).is_some();
            let (a, b) = if commutes && b < a {
                (*b, *a)
            } else {
                (*a, *b)
            };
            Key::Bin(*op as u8, a, b)
        }
        Op::Cast(op, v) => Key::Cast(*op as u8, inst.ty, *v),
        Op::Cmp(p, a, b) => {
            let (cp, ca, cb) = canonical_cmp(*p, *a, *b);
            Key::Cmp(cp, ca, cb)
        }
        Op::Select(c, t, f) => Key::Select(*c, *t, *f),
        Op::Extract(a, n) => Key::Extract(*a, *n),
        Op::Call(f, args) => Key::Call(*f, args.clone()),
        Op::Gep(ty, p, idx) => Key::Gep(*ty, *p, idx.clone()),
        Op::Load(p) => Key::Load(*p),
        _ => return None,
    })
}

/// [`FOLD`], [`REUSE`], [`FACTS`], [`LOADS`] and [`BARRIERS`]: one walk
/// over the dominator tree. Returns whether anything changed.
pub(super) fn merge(&mut self, passes: u32) -> bool {
    if self.blocks.is_empty() {
        return false;
    }
    let effects = self.effects();
    let tree = self.dominator_tree();
    let escaped = self.escaped_globals(&tree.order);
    let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
    let mut changed = false;
    // Joins of one value: until none is left (one gone can leave
    // another with one value).
    if passes & FOLD != 0 {
        let mut again = true;
        while again {
            again = false;
            for &b in &tree.order {
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    let mut one = None;
                    let mut same = true;
                    for &(v, _) in incoming {
                        let v = resolve(&repl, v);
                        if v == V::Inst(p) {
                            continue;
                        }
                        match one {
                            None => one = Some(v),
                            Some(o) if o == v => {}
                            Some(_) => same = false,
                        }
                    }
                    if let (true, Some(v)) = (same, one) {
                        repl[p as usize] = Some(v);
                        again = true;
                        changed = true;
                    }
                }
            }
        }
    }
    // The values every path to the block being walked has computed
    // (those of the blocks above it in the tree, and its own so far).
    let mut known: HashMap<Key, V> = HashMap::new();
    // Per-block resource memory reads (`dx.op.*` with `Effect::Reads`).
    let mut read_mem: HashMap<Key, V> = HashMap::new();
    // Per-block wave/quad lane ops (`Effect::Lanes`).
    let mut read_lanes: HashMap<Key, V> = HashMap::new();
    // Per-block shared memory (LDS, space 3) tracked values.
    let mut shared_const: HashMap<(u32, Vec<u64>), V> = HashMap::new();
    let mut shared_dyn: HashMap<(u32, V, Ty), V> = HashMap::new();
    // Per-block escaped/unknown pointer loads.
    let mut unknown_loads: HashMap<V, V> = HashMap::new();
    // Per-block un-observed local/shared stores eligible for overwritten DSE.
    let mut pending_const_stores: HashMap<(u32, Vec<u64>), usize> = HashMap::new();
    let mut pending_dyn_stores: HashMap<(u32, V, Ty), usize> = HashMap::new();
    // Exit state of non-escaping thread-private globals for single-pred children.
    let mut exit_private: Vec<Option<PrivateVals>> = vec![None; self.blocks.len()];
    let mut facts = Facts::default();
    let (yes, no) = (self.bool(true), self.bool(false));
    enum Step {
        Enter(usize),
        Leave(usize, Vec<Key>, Learned),
    }
    let mut steps = vec![Step::Enter(0)];
    while let Some(step) = steps.pop() {
        let b = match step {
            Step::Enter(b) => b,
            Step::Leave(b, keys, learned) => {
                for k in keys {
                    known.remove(&k);
                }
                for v in learned.bits {
                    facts.bits.remove(&v);
                }
                for k in learned.compares {
                    facts.compares.remove(&k);
                }
                exit_private[b] = None;
                continue;
            }
        };
        let mut added = Vec::new();
        // Reached from one block alone, by one side of its branch: the
        // condition is that side's, here and in every block below.
        let mut learned = Learned::default();
        if passes & FACTS != 0
            && let [p] = tree.preds[b][..]
            && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
            && t != f
        {
            self.learn(&repl, c, b == t, &mut facts, &mut learned, 8);
        }
        let known_bit = |facts: &Facts, v: V| match facts.bits.get(&v) {
            Some(true) => yes,
            Some(false) => no,
            None => v,
        };
        read_mem.clear();
        read_lanes.clear();
        shared_const.clear();
        shared_dyn.clear();
        unknown_loads.clear();
        pending_const_stores.clear();
        pending_dyn_stores.clear();
        let mut priv_vals = if passes & LOADS != 0
            && let [p] = tree.preds[b][..]
        {
            exit_private[p].clone().unwrap_or_default()
        } else {
            PrivateVals::default()
        };
        let mut barriers = BarrierState::default();
        let mut dropped_kept = false;
        // Two joins of the same values from the same blocks are one.
        if passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
            let mut joins: HashMap<Vec<(usize, V)>, V> = HashMap::new();
            for &p in &self.blocks[b].phis {
                if repl[p as usize].is_some() {
                    continue;
                }
                let ty = self.insts[p as usize].ty;
                let Op::Phi(incoming) = &self.insts[p as usize].op else {
                    continue;
                };
                let mut key: Vec<(usize, V)> = incoming
                    .iter()
                    .map(|&(v, from)| (from, resolve(&repl, v)))
                    .collect();
                key.sort();
                // The type too: an undefined value of one type is not
                // that of another.
                key.push((ty.0 as usize, V::Global(u32::MAX)));
                match joins.get(&key) {
                    Some(&first) => {
                        repl[p as usize] = Some(first);
                        changed = true;
                    }
                    None => {
                        joins.insert(key, V::Inst(p));
                    }
                }
            }
        }
        let body = std::mem::take(&mut self.blocks[b].body);
        let mut kept = Vec::with_capacity(body.len());
        for i in body {
            map_operands(&mut self.insts[i as usize].op, |v| {
                let v = resolve(&repl, v);
                let bit = known_bit(&facts, v);
                changed |= bit != v;
                bit
            });
            if passes & FACTS != 0
                && let Op::Cmp(p, x, y) = self.insts[i as usize].op
                && let Some(&holds) = facts.compares.get(&canonical_cmp(p, x, y))
            {
                repl[i as usize] = Some(if holds { yes } else { no });
                changed = true;
                continue;
            }
            if passes & FOLD != 0
                && let Some(v) = self.simplify(i, &mut changed)
            {
                repl[i as usize] = Some(v);
                changed = true;
                continue;
            }
            if passes & FOLD != 0 && passes & REUSE != 0 {
                let mut folded_sel = false;
                while let Op::Select(c1, t, f) = self.insts[i as usize].op {
                    if let V::Inst(x) = t
                        && let Op::Select(c2, t2, f2) = self.insts[x as usize].op
                        && c1 != c2
                        && f2 == f
                        && let Some(&both) = known.get(&Key::Bin(
                            Bin::And as u8,
                            c1.min(c2),
                            c1.max(c2),
                        ))
                    {
                        self.insts[i as usize].op = Op::Select(both, t2, f);
                        changed = true;
                        folded_sel = true;
                        continue;
                    }
                    if let V::Inst(x) = f
                        && let Op::Select(c2, t2, f2) = self.insts[x as usize].op
                        && c1 != c2
                        && t2 == t
                        && let Some(&either) = known.get(&Key::Bin(
                            Bin::Or as u8,
                            c1.min(c2),
                            c1.max(c2),
                        ))
                    {
                        self.insts[i as usize].op = Op::Select(either, t, f2);
                        changed = true;
                        folded_sel = true;
                        continue;
                    }
                    break;
                }
                if folded_sel
                    && let Some(v) = self.simplify(i, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
            }
            if passes & FACTS != 0
                && let Op::Cmp(p, x, y) = self.insts[i as usize].op
                && let Some(&holds) = facts.compares.get(&canonical_cmp(p, x, y))
            {
                repl[i as usize] = Some(if holds { yes } else { no });
                changed = true;
                continue;
            }
            let class = self.class(&effects, i);
            if passes & REUSE != 0
                && class == Effect::Pure
                && let Some(key) = self.key(i)
            {
                if let Some(&first) = known.get(&key) {
                    repl[i as usize] = Some(first);
                    changed = true;
                    continue;
                }
                known.insert(key.clone(), V::Inst(i));
                added.push(key);
            }
            match self.insts[i as usize].op.clone() {
                Op::Load(_) if class == Effect::Pure => {
                    barriers.on_load(PtrRoot::ConstGlobal(0));
                }
                Op::Load(ptr) => {
                    if passes & (LOADS | BARRIERS) != 0 {
                        let val_ty = self.insts[i as usize].ty;
                        let (root, raw_path) = self.trace_ptr(ptr, &escaped);
                        if passes & LOADS != 0 {
                            let path = match raw_path {
                                PtrPath::Const(leaf_ty, cp) if leaf_ty == val_ty => {
                                    PtrPath::Const(leaf_ty, cp)
                                }
                                _ => PtrPath::Dynamic,
                            };
                            match root {
                                PtrRoot::PrivateGlobal(g) => {
                                    let hit = match &path {
                                        PtrPath::Const(_, cp) => {
                                            priv_vals.const_vals.get(&(g, cp.clone())).copied()
                                        }
                                        PtrPath::Dynamic => {
                                            priv_vals.dyn_vals.get(&(g, ptr, val_ty)).copied()
                                        }
                                    };
                                    if let Some(v) = hit {
                                        repl[i as usize] = Some(v);
                                        changed = true;
                                        continue;
                                    }
                                    match path {
                                        PtrPath::Const(_, cp) => {
                                            pending_const_stores
                                                .retain(|(pg, pp), _| !(*pg == g && *pp == cp));
                                            pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                            priv_vals.const_vals.insert((g, cp), V::Inst(i));
                                        }
                                        PtrPath::Dynamic => {
                                            pending_const_stores.retain(|(pg, _), _| *pg != g);
                                            pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                            priv_vals
                                                .dyn_vals
                                                .insert((g, ptr, val_ty), V::Inst(i));
                                        }
                                    }
                                }
                                PtrRoot::SharedGlobal(g) => {
                                    let hit = match &path {
                                        PtrPath::Const(_, cp) => {
                                            shared_const.get(&(g, cp.clone())).copied()
                                        }
                                        PtrPath::Dynamic => {
                                            shared_dyn.get(&(g, ptr, val_ty)).copied()
                                        }
                                    };
                                    if let Some(v) = hit {
                                        repl[i as usize] = Some(v);
                                        changed = true;
                                        continue;
                                    }
                                    match path {
                                        PtrPath::Const(_, cp) => {
                                            pending_const_stores
                                                .retain(|(pg, pp), _| !(*pg == g && *pp == cp));
                                            pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                            shared_const.insert((g, cp), V::Inst(i));
                                        }
                                        PtrPath::Dynamic => {
                                            pending_const_stores.retain(|(pg, _), _| *pg != g);
                                            pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                            shared_dyn.insert((g, ptr, val_ty), V::Inst(i));
                                        }
                                    }
                                }
                                PtrRoot::Unknown => {
                                    if let Some(&first) = unknown_loads.get(&ptr)
                                        && self.type_of(first) == val_ty
                                    {
                                        repl[i as usize] = Some(first);
                                        changed = true;
                                        continue;
                                    }
                                    unknown_loads.insert(ptr, V::Inst(i));
                                }
                                PtrRoot::ConstGlobal(_) => {}
                            }
                        }
                        barriers.on_load(root);
                    } else {
                        barriers.reset();
                    }
                }
                Op::Store(ptr, val) => {
                    if passes & LOADS != 0 {
                        let val_ty = self.type_of(val);
                        let (root, raw_path) = self.trace_ptr(ptr, &escaped);
                        let path = match raw_path {
                            PtrPath::Const(leaf_ty, cp) if leaf_ty == val_ty => {
                                PtrPath::Const(leaf_ty, cp)
                            }
                            _ => PtrPath::Dynamic,
                        };
                        match root {
                            PtrRoot::PrivateGlobal(g) => match path {
                                PtrPath::Const(_, cp) => {
                                    let slot = (g, cp);
                                    if priv_vals.const_vals.get(&slot) == Some(&val) {
                                        changed = true;
                                        continue;
                                    }
                                    if let Some(prev) = pending_const_stores.remove(&slot) {
                                        kept[prev] = u32::MAX;
                                        dropped_kept = true;
                                        changed = true;
                                    }
                                    priv_vals.dyn_vals.retain(|(pg, _, _), _| *pg != g);
                                    pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                    priv_vals.const_vals.insert(slot.clone(), val);
                                    let pos = kept.len();
                                    kept.push(i);
                                    pending_const_stores.insert(slot, pos);
                                    barriers.reset();
                                    continue;
                                }
                                PtrPath::Dynamic => {
                                    let slot = (g, ptr, val_ty);
                                    if priv_vals.dyn_vals.get(&slot) == Some(&val) {
                                        changed = true;
                                        continue;
                                    }
                                    if let Some(prev) = pending_dyn_stores.remove(&slot) {
                                        kept[prev] = u32::MAX;
                                        dropped_kept = true;
                                        changed = true;
                                    }
                                    pending_const_stores.retain(|(pg, _), _| *pg != g);
                                    pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                    priv_vals.const_vals.retain(|(pg, _), _| *pg != g);
                                    priv_vals.dyn_vals.retain(|(pg, _, _), _| *pg != g);
                                    priv_vals.dyn_vals.insert(slot, val);
                                    let pos = kept.len();
                                    kept.push(i);
                                    pending_dyn_stores.insert(slot, pos);
                                    barriers.reset();
                                    continue;
                                }
                            },
                            PtrRoot::SharedGlobal(g) => match path {
                                PtrPath::Const(_, cp) => {
                                    let slot = (g, cp);
                                    if let Some(prev) = pending_const_stores.remove(&slot) {
                                        kept[prev] = u32::MAX;
                                        dropped_kept = true;
                                        changed = true;
                                    }
                                    shared_dyn.retain(|(pg, _, _), _| *pg != g);
                                    pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                    // Do not forward space-3 store -> load: without a
                                    // barrier, another lane in the same wave can write the
                                    // same LDS slot (`lds[bucket] = lane; if (lds[bucket] == lane)`).
                                    shared_const.remove(&slot);
                                    let pos = kept.len();
                                    kept.push(i);
                                    pending_const_stores.insert(slot, pos);
                                    barriers.reset();
                                    continue;
                                }
                                PtrPath::Dynamic => {
                                    let slot = (g, ptr, val_ty);
                                    if let Some(prev) = pending_dyn_stores.remove(&slot) {
                                        kept[prev] = u32::MAX;
                                        dropped_kept = true;
                                        changed = true;
                                    }
                                    pending_const_stores.retain(|(pg, _), _| *pg != g);
                                    pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                    shared_const.retain(|(pg, _), _| *pg != g);
                                    shared_dyn.retain(|(pg, _, _), _| *pg != g);
                                    // Do not insert into `shared_dyn` on store (same
                                    // intra-wave LDS race as const-indexed stores).
                                    let pos = kept.len();
                                    kept.push(i);
                                    pending_dyn_stores.insert(slot, pos);
                                    barriers.reset();
                                    continue;
                                }
                            },
                            PtrRoot::Unknown | PtrRoot::ConstGlobal(_) => {
                                unknown_loads.clear();
                            }
                        }
                    }
                    barriers.reset();
                }
                Op::AtomicRmw(_, ptr, _) | Op::CmpXchg(ptr, _, _) => {
                    if passes & LOADS != 0 {
                        let (root, _) = self.trace_ptr(ptr, &escaped);
                        match root {
                            PtrRoot::PrivateGlobal(g) => {
                                priv_vals.const_vals.retain(|(pg, _), _| *pg != g);
                                priv_vals.dyn_vals.retain(|(pg, _, _), _| *pg != g);
                                pending_const_stores.retain(|(pg, _), _| *pg != g);
                                pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                            }
                            PtrRoot::SharedGlobal(g) => {
                                shared_const.retain(|(pg, _), _| *pg != g);
                                shared_dyn.retain(|(pg, _, _), _| *pg != g);
                                pending_const_stores.retain(|(pg, _), _| *pg != g);
                                pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                            }
                            PtrRoot::Unknown | PtrRoot::ConstGlobal(_) => {
                                unknown_loads.clear();
                            }
                        }
                    }
                    barriers.reset();
                }
                Op::Call(f, args) => match class {
                    Effect::Reads => {
                        if passes & LOADS != 0
                            && let Some(key) = self.key(i)
                        {
                            if let Some(&first) = read_mem.get(&key) {
                                repl[i as usize] = Some(first);
                                changed = true;
                                continue;
                            }
                            read_mem.insert(key, V::Inst(i));
                        }
                        barriers.reset();
                    }
                    Effect::Lanes => {
                        if passes & LOADS != 0
                            && let Some(key) = self.key(i)
                        {
                            if let Some(&first) = read_lanes.get(&key) {
                                repl[i as usize] = Some(first);
                                changed = true;
                                continue;
                            }
                            read_lanes.insert(key, V::Inst(i));
                        }
                        barriers.reset();
                    }
                    Effect::Writes => match write_kind(&self.funcs[f as usize]) {
                        WriteKind::Barrier => {
                            let mode = if args.len() == 2
                                && self.int_k(args[0]).is_some_and(|(_, op)| op == 80)
                            {
                                self.int_k(args[1]).map(|(_, m)| m)
                            } else {
                                None
                            };
                            if passes & BARRIERS != 0
                                && self.is_void(self.insts[i as usize].ty)
                            {
                                if let (Some(prev), Some(m)) = (barriers.adj, mode)
                                    && (prev & m) == m
                                {
                                    changed = true;
                                    continue;
                                }
                                if let Some(m) = mode {
                                    let next_pos = kept.len();
                                    barriers.rar = match barriers.rar {
                                        RarState::AfterAnchor {
                                            anchor_mode,
                                            saw_lds_load: true,
                                        } if (m & 9) != 0 && (anchor_mode & m) == m => {
                                            RarState::AfterMid {
                                                anchor_mode,
                                                mid_mode: m,
                                                mid_pos: next_pos,
                                                saw_lds_load: false,
                                            }
                                        }
                                        RarState::AfterMid {
                                            anchor_mode,
                                            mid_mode,
                                            mid_pos,
                                            saw_lds_load: true,
                                        } => {
                                            if (m & 9) == 9 && (m & mid_mode) == mid_mode {
                                                kept[mid_pos] = u32::MAX;
                                                dropped_kept = true;
                                                changed = true;
                                                if (anchor_mode & m) == m {
                                                    RarState::AfterMid {
                                                        anchor_mode,
                                                        mid_mode: m,
                                                        mid_pos: next_pos,
                                                        saw_lds_load: false,
                                                    }
                                                } else {
                                                    RarState::AfterAnchor {
                                                        anchor_mode: m,
                                                        saw_lds_load: false,
                                                    }
                                                }
                                            } else if (mid_mode & 9) == 9
                                                && (m & 9) != 0
                                                && (mid_mode & m) == m
                                            {
                                                RarState::AfterMid {
                                                    anchor_mode: mid_mode,
                                                    mid_mode: m,
                                                    mid_pos: next_pos,
                                                    saw_lds_load: false,
                                                }
                                            } else if (m & 9) == 9 {
                                                RarState::AfterAnchor {
                                                    anchor_mode: m,
                                                    saw_lds_load: false,
                                                }
                                            } else {
                                                RarState::None
                                            }
                                        }
                                        _ if (m & 9) == 9 => RarState::AfterAnchor {
                                            anchor_mode: m,
                                            saw_lds_load: false,
                                        },
                                        _ => RarState::None,
                                    };
                                    barriers.adj = Some(m);
                                } else {
                                    barriers.reset();
                                }
                            } else {
                                barriers.reset();
                            }
                            if passes & LOADS != 0 {
                                let touches_lds = mode.is_none_or(|m| m & (1 | 8) != 0);
                                let touches_uav = mode.is_none_or(|m| m & (1 | 2 | 4) != 0);
                                if touches_lds {
                                    shared_const.clear();
                                    shared_dyn.clear();
                                    unknown_loads.clear();
                                    pending_const_stores.retain(|(pg, _), _| {
                                        self.globals[*pg as usize].space == 0
                                    });
                                    pending_dyn_stores.retain(|(pg, _, _), _| {
                                        self.globals[*pg as usize].space == 0
                                    });
                                }
                                if touches_uav {
                                    read_mem.clear();
                                }
                            }
                        }
                        WriteKind::OutputOnly => {
                            barriers.on_non_lds_sink_store();
                        }
                        WriteKind::ResourceMemory => {
                            read_mem.clear();
                            let name = self.funcs[f as usize]
                                .name
                                .strip_prefix("dx.op.")
                                .unwrap_or(&self.funcs[f as usize].name);
                            if name.starts_with("atomic") {
                                barriers.reset();
                            } else {
                                barriers.on_non_lds_sink_store();
                            }
                        }
                        WriteKind::All => {
                            let is_discard = self.funcs[f as usize]
                                .name
                                .strip_prefix("dx.op.")
                                .unwrap_or(&self.funcs[f as usize].name)
                                == "discard";
                            read_mem.clear();
                            read_lanes.clear();
                            shared_const.clear();
                            shared_dyn.clear();
                            unknown_loads.clear();
                            pending_const_stores.clear();
                            pending_dyn_stores.clear();
                            if !is_discard {
                                priv_vals = PrivateVals::default();
                            }
                            barriers.reset();
                        }
                    },
                    Effect::Pure => {
                        if self.funcs[f as usize].attr != Some(Attr::ReadNone) {
                            barriers.reset();
                        }
                    }
                },
                Op::Phi(_) => barriers.reset(),
                _ => {}
            }
            kept.push(i);
        }
        if passes & BARRIERS != 0 && matches!(self.blocks[b].term, Some(Term::Ret)) {
            match barriers.rar {
                RarState::AfterMid {
                    mid_mode,
                    mid_pos,
                    saw_lds_load: true,
                    ..
                } if (mid_mode & 1) != 0 && mid_mode & !(1 | 8) == 0 => {
                    kept[mid_pos] = u32::MAX;
                    dropped_kept = true;
                    changed = true;
                }
                RarState::TailBeforeRet { mid_pos } => {
                    kept[mid_pos] = u32::MAX;
                    dropped_kept = true;
                    changed = true;
                }
                _ => {}
            }
        }
        if dropped_kept {
            kept.retain(|&id| id != u32::MAX);
        }
        self.blocks[b].body = kept;
        if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
            let c = known_bit(&facts, resolve(&repl, c));
            self.blocks[b].term = Some(Term::CondBr(c, t, f));
        }
        if passes & LOADS != 0
            && (!priv_vals.const_vals.is_empty() || !priv_vals.dyn_vals.is_empty())
            && tree.children[b].iter().any(|&c| tree.preds[c].len() == 1)
        {
            exit_private[b] = Some(priv_vals);
        }
        steps.push(Step::Leave(b, added, learned));
        for &c in tree.children[b].iter().rev() {
            steps.push(Step::Enter(c));
        }
    }
    if !changed {
        return false;
    }
    // Everything that read a replaced value reads its replacement
    // (joins read values from blocks walked after them).
    for blk in &mut self.blocks {
        blk.phis.retain(|&p| repl[p as usize].is_none());
        if let Some(Term::CondBr(c, t, f)) = blk.term {
            blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
        }
    }
    let (blocks, insts) = (&self.blocks, &mut self.insts);
    for blk in blocks {
        for &i in blk.phis.iter().chain(&blk.body) {
            map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
        }
    }
    true
}

/// Whether a `dx.op.*` name is a pure value-only math intrinsic safe to
/// execute speculatively (never accesses descriptors, resources, inputs,
/// or memory, and never traps on any bit pattern).
pub(super) fn is_speculatable_pure_call(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name);
    matches!(
        base,
        "unary"
            | "unaryBits"
            | "binary"
            | "tertiary"
            | "quaternary"
            | "isSpecialFloat"
            | "legacyF16ToF32"
            | "legacyF32ToF16"
            | "makeDouble"
            | "splitDouble"
            | "dot2"
            | "dot3"
            | "dot4"
    )
}

/// Whether instruction `i` inside a loop is pure, non-trapping, and safe to
/// hoist to the loop preheader (`guaranteed`: `i` executes on every entry
/// to the loop with the exact same active lanes as the preheader, before
/// any `dx.op.discard` or unknown side-effecting call).
pub(super) fn can_hoist(&self, effects: &[Effect], i: u32, guaranteed: bool) -> bool {
    match &self.insts[i as usize].op {
        Op::Bin(Bin::UDiv | Bin::URem, _, rhs) => {
            self.int_k(*rhs).is_some_and(|(_, k)| k != 0)
        }
        Op::Bin(Bin::SDiv, _, rhs) => self
            .int_k(*rhs)
            .is_some_and(|(bits, k)| k != 0 && signed(bits, k) != -1),
        Op::Bin(..)
        | Op::Cast(..)
        | Op::Cmp(..)
        | Op::Select(..)
        | Op::Extract(..)
        | Op::Gep(..) => true,
        Op::Load(p) => {
            self.class(effects, i) == Effect::Pure
                && (guaranteed
                    || self.is_in_bounds_const_global_ptr(*p, self.insts[i as usize].ty))
        }
        Op::Call(f, _) => {
            if effects[*f as usize] != Effect::Pure {
                return false;
            }
            if guaranteed {
                return true;
            }
            let name = self.funcs[*f as usize].name.as_str();
            let name = name.strip_prefix("dx.op.").unwrap_or(name);
            Self::is_speculatable_pure_call(name)
        }
        // A volatile load reads memory other lanes or groups write: never moved.
        Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) | Op::Phi(_) | Op::VolatileLoad(_) => false,
    }
}

/// Whether every operand of instruction `i` is defined outside the loop
/// `in_loop` and dominates `dom_target`.
pub(super) fn operands_invariant(
    &self,
    i: u32,
    in_loop: &[bool],
    def_block: &[usize],
    idom: &[usize],
    dom_target: usize,
) -> bool {
    let mut ok = true;
    for_each_operand(&self.insts[i as usize].op, |v| {
        if let V::Inst(op) = v {
            let b = def_block[op as usize];
            if b == usize::MAX || in_loop[b] || !dominates(idom, b, dom_target) {
                ok = false;
            }
        }
    });
    ok
}
}
