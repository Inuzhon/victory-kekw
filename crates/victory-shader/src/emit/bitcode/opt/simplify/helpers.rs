use super::*;

impl Module {
/// Constant bitcast `from -> to` without emitting an instruction.
pub(crate) fn const_bitcast(&mut self, v: V, from: Ty, to: Ty) -> Option<V> {
    let V::Const(c) = v else { return None };
    let to_float = matches!(self.types[to.0 as usize], TypeDef::Float);
    match self.consts[c as usize].1 {
        Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
            Some(self.f32(bits as u32))
        }
        Const::Float(bits) if self.int_bits(to) == Some(32) => {
            Some(self.int_const(to, i64::from(bits as i32)))
        }
        Const::Undef => Some(self.undef(to)),
        _ => None,
    }
}

/// Reinterprets `v` (`from -> to`) for free when `v` is an inverse bitcast
/// from `to` or a bitcastable constant.
pub(crate) fn free_bitcast(&mut self, v: V, from: Ty, to: Ty) -> Option<V> {
    if let V::Inst(j) = v
        && let Op::Cast(Cast::Bitcast, z) = self.insts[j as usize].op
        && self.type_of(z) == to
    {
        return Some(z);
    }
    self.const_bitcast(v, from, to)
}

/// Whether `ty` is an indivisible scalar leaf (never a struct/array aggregate).
pub(crate) fn is_scalar_ty(&self, ty: Ty) -> bool {
    matches!(
        self.types[ty.0 as usize],
        TypeDef::Int(_) | TypeDef::Float | TypeDef::Double | TypeDef::Ptr(..)
    )
}

/// Traces pointer `v` through arbitrarily deep GEP chains to its root
/// global and canonical, provably in-bounds, non-overlapping scalar-leaf
/// path (or [`PtrPath::Dynamic`] for any dynamic, out-of-bounds, negative,
/// aggregate, or non-canonical pointer).
pub(crate) fn trace_ptr(&self, mut v: V, escaped: &[bool]) -> (PtrRoot, PtrPath) {
    let mut hops: Vec<(Ty, Ty, Vec<V>)> = Vec::new();
    for _ in 0..=self.insts.len() {
        match v {
            V::Global(g) => {
                let global = &self.globals[g as usize];
                let root = if global.init.is_some() {
                    PtrRoot::ConstGlobal(g)
                } else if escaped.get(g as usize).copied().unwrap_or(true) {
                    PtrRoot::Unknown
                } else if global.space == 0 {
                    PtrRoot::PrivateGlobal(g)
                } else if global.space == 3 {
                    PtrRoot::SharedGlobal(g)
                } else {
                    PtrRoot::Unknown
                };
                let mut cur_ty = global.ty;
                let g_space = global.space;
                let mut path: Vec<u64> = Vec::new();
                let mut parent_array_len: Option<u32> = None;
                for (gep_ty, res_ty, idx) in hops.into_iter().rev() {
                    if gep_ty != cur_ty || idx.is_empty() {
                        return (root, PtrPath::Dynamic);
                    }
                    let mut consts = Vec::with_capacity(idx.len());
                    for ix in idx {
                        let Some((bits, k)) = self.int_k(ix) else {
                            return (root, PtrPath::Dynamic);
                        };
                        if bits == 0 {
                            return (root, PtrPath::Dynamic);
                        }
                        consts.push(signed(bits, k));
                    }
                    let s0 = consts[0];
                    if s0 != 0 {
                        let (Some(len), Some(last)) = (parent_array_len, path.last_mut())
                        else {
                            return (root, PtrPath::Dynamic);
                        };
                        let next = i128::from(*last) + i128::from(s0);
                        if next < 0 || next >= i128::from(len) {
                            return (root, PtrPath::Dynamic);
                        }
                        *last = next as u64;
                    }
                    for &s in &consts[1..] {
                        if s < 0 {
                            return (root, PtrPath::Dynamic);
                        }
                        match &self.types[cur_ty.0 as usize] {
                            TypeDef::Array(len, elem) if (s as u64) < u64::from(*len) => {
                                path.push(s as u64);
                                parent_array_len = Some(*len);
                                cur_ty = *elem;
                            }
                            TypeDef::Struct(_, fields) if (s as u64) < fields.len() as u64 => {
                                path.push(s as u64);
                                parent_array_len = None;
                                cur_ty = fields[s as usize];
                            }
                            _ => return (root, PtrPath::Dynamic),
                        }
                    }
                    if !matches!(
                        self.types[res_ty.0 as usize],
                        TypeDef::Ptr(pt, sp) if pt == cur_ty && sp == g_space
                    ) {
                        return (root, PtrPath::Dynamic);
                    }
                }
                if !self.is_scalar_ty(cur_ty) {
                    return (root, PtrPath::Dynamic);
                }
                return (root, PtrPath::Const(cur_ty, path));
            }
            V::Inst(id) => {
                let inst = &self.insts[id as usize];
                let Op::Gep(gep_ty, base, idx) = &inst.op else {
                    return (PtrRoot::Unknown, PtrPath::Dynamic);
                };
                hops.push((*gep_ty, inst.ty, idx.clone()));
                v = *base;
            }
            _ => return (PtrRoot::Unknown, PtrPath::Dynamic),
        }
    }
    (PtrRoot::Unknown, PtrPath::Dynamic)
}

/// Per global: whether its address (or any GEP derived from it) escapes
/// beyond direct `Gep`/`Load`/`Store`/`AtomicRmw`/`CmpXchg` pointer slots.
pub(crate) fn escaped_globals(&self, order: &[usize]) -> Vec<bool> {
    let mut escaped = vec![false; self.globals.len()];
    if escaped.is_empty() {
        return escaped;
    }
    let mut gep_root: Vec<Option<u32>> = vec![None; self.insts.len()];
    let root_of = |gep_root: &[Option<u32>], v: V| match v {
        V::Global(g) => Some(g),
        V::Inst(i) => gep_root[i as usize],
        _ => None,
    };
    // Collect GEP roots in RPO order (bases dominate derived GEPs).
    for &b in order {
        for &i in &self.blocks[b].body {
            if let Op::Gep(_, base, _) = self.insts[i as usize].op {
                gep_root[i as usize] = root_of(&gep_root, base);
            }
        }
    }
    let mark = |escaped: &mut [bool], gep_root: &[Option<u32>], v: V| {
        if let Some(g) = root_of(gep_root, v) {
            escaped[g as usize] = true;
        }
    };
    for &b in order {
        for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
            match &self.insts[i as usize].op {
                Op::Gep(_, _, idx) => {
                    for &ix in idx {
                        mark(&mut escaped, &gep_root, ix);
                    }
                }
                Op::Load(_) => {}
                Op::Store(_, val) | Op::AtomicRmw(_, _, val) => {
                    mark(&mut escaped, &gep_root, *val);
                }
                Op::CmpXchg(_, exp, new) => {
                    mark(&mut escaped, &gep_root, *exp);
                    mark(&mut escaped, &gep_root, *new);
                }
                other => {
                    for_each_operand(other, |v| mark(&mut escaped, &gep_root, v));
                }
            }
        }
    }
    escaped
}

/// Whether `p` is a provably in-bounds constant pointer to a scalar of
/// type `val_ty` inside an immutable constant global (safe to load
/// speculatively during LICM).
pub(crate) fn is_in_bounds_const_global_ptr(&self, p: V, val_ty: Ty) -> bool {
    matches!(
        self.trace_ptr(p, &[]),
        (PtrRoot::ConstGlobal(_), PtrPath::Const(leaf_ty, _)) if leaf_ty == val_ty
    )
}
}
