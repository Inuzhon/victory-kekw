use super::*;

impl Plan {
pub(crate) fn is_active(&self) -> bool {
    !self.query_list.is_empty()
}

/// The counters of this plan.
pub(crate) fn counts(&self) -> super::super::super::RayQueries {
    super::super::super::RayQueries {
        tlas_srvs: Vec::new(),
        found: self.found,
        lifted: self.lifted,
        why: self.first_skip.clone(),
    }
}

pub(crate) fn skipped(&mut self, tag: &str, reason: &str) {
    if self.first_skip.is_none() {
        let mut s = format!("{tag}: {reason}");
        s.truncate(96);
        self.first_skip = Some(s);
    }
}

/// Whether an instruction at `(b, i)` is completely eliminated (either in
/// a non-callback skipped loop block, or in `dead_sites`, or a replaced
/// `attr_load`). Used by `Lower::new` so lifted software BVH loops don't
/// poison wave64/LDS/barrier detection.
pub(crate) fn is_eliminated(&self, b: usize, i: usize) -> bool {
    if self.dead_sites.contains_key(&(b, i)) || self.attr_loads.contains_key(&(b, i)) {
        return true;
    }
    if self.by_header.contains_key(&b) {
        return true;
    }
    self.skipped_blocks.contains(&b) && !self.callback_blocks.contains(&b)
}
}


impl<'a> IrIndex<'a> {
pub(crate) fn build(p: &'a Program) -> Self {
    let mut def_inst = HashMap::new();
    let mut def_phi = HashMap::new();
    let mut def_block = HashMap::new();
    let mut inst_uses: HashMap<Value, Vec<Site>> = HashMap::new();
    let mut phi_uses: HashMap<Value, Vec<(usize, usize)>> = HashMap::new();
    for (b, block) in p.blocks.iter().enumerate() {
        for (pi, phi) in block.phis.iter().enumerate() {
            def_phi.insert(phi.value, (b, pi));
            def_block.insert(phi.value, b);
            for &arg in &phi.args {
                phi_uses.entry(arg).or_default().push((b, pi));
            }
        }
        for (ii, inst) in block.insts.iter().enumerate() {
            for &(_, w) in &inst.writes {
                def_inst.insert(w, (b, ii));
                def_block.insert(w, b);
            }
            for &(_, r) in &inst.reads {
                inst_uses.entry(r).or_default().push((b, ii));
            }
        }
    }
    let order = crate::ir::reverse_postorder(&p.blocks);
    let mut rpo = vec![usize::MAX; p.blocks.len()];
    for (idx, &b) in order.iter().enumerate() {
        rpo[b] = idx;
    }
    let idom = crate::ir::idoms(&p.blocks, &order, &rpo);
    Self {
        p,
        def_inst,
        def_phi,
        def_block,
        inst_uses,
        phi_uses,
        rpo,
        idom,
    }
}

pub(crate) fn dominates(&self, a: usize, mut b: usize) -> bool {
    if self.rpo.get(a).copied().unwrap_or(usize::MAX) == usize::MAX
        || self.rpo.get(b).copied().unwrap_or(usize::MAX) == usize::MAX
    {
        return false;
    }
    while b != a {
        let next = self.idom[b];
        if next == b || next == usize::MAX {
            return false;
        }
        b = next;
    }
    true
}

pub(crate) fn inst(&self, site: Site) -> &'a Inst {
    &self.p.blocks[site.0].insts[site.1]
}

/// Computes the natural loop for header `h` (union of all back-edges `u -> h`
/// where `h` dominates `u`).
pub(crate) fn natural_loop(&self, h: usize) -> Option<HashSet<usize>> {
    let mut back_edges = Vec::new();
    for &pred in &self.p.blocks[h].preds {
        if self.dominates(h, pred) {
            back_edges.push(pred);
        }
    }
    if back_edges.is_empty() {
        return None;
    }
    let mut body = HashSet::new();
    body.insert(h);
    let mut work = Vec::new();
    for u in back_edges {
        if body.insert(u) {
            work.push(u);
        }
    }
    while let Some(b) = work.pop() {
        for &pred in &self.p.blocks[b].preds {
            if body.insert(pred) {
                work.push(pred);
            }
        }
    }
    Some(body)
}

/// Finds the innermost natural loop containing `target_block`.
pub(crate) fn innermost_loop_containing(&self, target_block: usize) -> Option<(usize, HashSet<usize>)> {
    let mut best: Option<(usize, HashSet<usize>)> = None;
    for h in 0..self.p.blocks.len() {
        if !self.dominates(h, target_block) {
            continue;
        }
        if let Some(body) = self.natural_loop(h)
            && body.contains(&target_block)
        {
            let better = best
                .as_ref()
                .is_none_or(|(_, prev)| body.len() < prev.len());
            if better {
                best = Some((h, body));
            }
        }
    }
    best
}

/// Follows plain `v_mov_b32` / `s_mov_b32` copies backward (up to 16 hops).
pub(crate) fn strip_mov(&self, mut v: Value) -> Value {
    for _ in 0..16 {
        let Some(&site) = self.def_inst.get(&v) else {
            break;
        };
        let inst = self.inst(site);
        let next = match (inst.name(), &inst.fields) {
            ("v_mov_b32", Fields::Valu(val)) if val.src.len() == 1 => {
                read_op(inst, &val.src[0])
            }
            ("s_mov_b32", Fields::Sop { src, .. }) if src.len() == 1 => {
                read_op(inst, &src[0])
            }
            _ => None,
        };
        match next {
            Some(n) if n != v => v = n,
            _ => break,
        }
    }
    v
}

/// Resolves a value to a constant `u32` if defined by a move or bit-reverse
/// of an inline constant or literal.
pub(crate) fn const_val(&self, v: Value) -> Option<u32> {
    let v = self.strip_mov(v);
    let site = *self.def_inst.get(&v)?;
    let inst = self.inst(site);
    match (inst.name(), &inst.fields) {
        ("v_mov_b32", Fields::Valu(val)) if val.src.len() == 1 => const_u32(&val.src[0]),
        ("s_mov_b32", Fields::Sop { src, .. }) if src.len() == 1 => const_u32(&src[0]),
        ("s_movk_i32", Fields::Sop { imm: Some(imm), .. }) => Some((*imm as i16 as i32) as u32),
        ("s_brev_b32", Fields::Sop { src, .. }) if src.len() == 1 => {
            const_u32(&src[0]).map(u32::reverse_bits)
        }
        _ => None,
    }
}

/// Traces a value inside `loop_blocks` back to a `Phi` in `header` (following
/// `v_mov_b32`, `s_mov_b32`, `v_cndmask_b32` where one arm is the PHI, and
/// forward incoming edges of inner-loop / merge PHIs inside `loop_blocks`).
pub(crate) fn trace_to_header_phi(&self, start: Value, header: usize, loop_blocks: &HashSet<usize>) -> Option<Value> {
    let mut visited = HashSet::new();
    let mut work = vec![start];
    while let Some(v) = work.pop() {
        if !visited.insert(v) || visited.len() > 64 {
            continue;
        }
        if let Some(&(b, pi)) = self.def_phi.get(&v) {
            if b == header {
                return Some(v);
            }
            if loop_blocks.contains(&b) {
                let blk = &self.p.blocks[b];
                let phi = &blk.phis[pi];
                // Follow forward edges (`rpo[pred] < rpo[b]`) so inner-loop PHIs
                // trace cleanly back to outer-loop `header` PHIs!
                for (&pred, &arg) in blk.preds.iter().zip(&phi.args) {
                    if self.rpo[pred] < self.rpo[b] {
                        work.push(arg);
                    }
                }
            }
            continue;
        }
        let Some(&site) = self.def_inst.get(&v) else {
            continue;
        };
        if !loop_blocks.contains(&site.0) {
            continue;
        }
        let inst = self.inst(site);
        match (inst.name(), &inst.fields) {
            ("v_mov_b32", Fields::Valu(val)) if val.src.len() == 1 => {
                if let Some(a) = read_op(inst, &val.src[0]) {
                    work.push(a);
                }
            }
            ("s_mov_b32", Fields::Sop { src, .. }) if src.len() == 1 => {
                if let Some(a) = read_op(inst, &src[0]) {
                    work.push(a);
                }
            }
            ("v_cndmask_b32", Fields::Valu(val)) if val.src.len() >= 2 => {
                // Push src1 first so src0 (usually the carried PHI before TLAS reset) pops first.
                if let Some(b) = read_op(inst, &val.src[1]) {
                    work.push(b);
                }
                if let Some(a) = read_op(inst, &val.src[0]) {
                    work.push(a);
                }
            }
            _ => {}
        }
    }
    None
}

/// Traces a ray input operand (`origin[c]`, `dir[c]`, `tmax`) to either a
/// `header` PHI (`is_phi = true`) or a loop-invariant value defined outside
/// `loop_blocks` (`is_phi = false`).
pub(crate) fn trace_ray_input(&self, v: Value, header: usize, loop_blocks: &HashSet<usize>) -> Option<(Value, bool)> {
    if let Some(hp) = self.trace_to_header_phi(v, header, loop_blocks) {
        return Some((hp, true));
    }
    let s = self.strip_mov(v);
    if !self.def_block.get(&s).is_some_and(|b| loop_blocks.contains(b)) {
        return Some((s, false));
    }
    None
}

/// Returns the incoming value(s) of a PHI at `header` from predecessors
/// outside `loop_blocks`.
pub(crate) fn header_phi_entry_val(&self, phi_val: Value, loop_blocks: &HashSet<usize>) -> Option<Value> {
    let &(b, pi) = self.def_phi.get(&phi_val)?;
    let block = &self.p.blocks[b];
    let phi = &block.phis[pi];
    let mut entry = None;
    for (&pred, &arg) in block.preds.iter().zip(&phi.args) {
        if !loop_blocks.contains(&pred) {
            match entry {
                None => entry = Some(arg),
                Some(prev) if prev == arg => {}
                Some(_) => return Some(phi_val), // multi-pred: read PHI itself
            }
        }
    }
    entry
}
}


impl ObsState {
pub(crate) fn single(cs: ClauseSet) -> Self {
    if cs.0.is_empty() {
        Self::Any
    } else {
        Self::Disj(vec![cs])
    }
}

/// Merges `cs` into `self`; returns `true` if `self` grew.
pub(crate) fn merge_clause(&mut self, cs: ClauseSet) -> bool {
    if cs.0.is_empty() {
        if matches!(self, Self::Any) {
            return false;
        }
        *self = Self::Any;
        return true;
    }
    match self {
        Self::Any => false,
        Self::Disj(sets) => {
            if sets.contains(&cs) {
                return false;
            }
            if sets.len() >= 16 {
                *self = Self::Any;
                return true;
            }
            sets.push(cs);
            true
        }
    }
}
}
