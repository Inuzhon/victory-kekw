use super::*;

impl Module {
pub(super) fn int_bits(&self, ty: Ty) -> Option<u32> {
    match self.types.get(ty.0 as usize)? {
        TypeDef::Int(bits) => Some(*bits),
        _ => None,
    }
}

/// An integer constant's width and value (the bits of that width).
pub(crate) fn int_k(&self, v: V) -> Option<(u32, u64)> {
    let V::Const(i) = v else { return None };
    let (ty, Const::Int(x)) = self.consts.get(i as usize)? else {
        return None;
    };
    let bits = self.int_bits(*ty)?;
    Some((bits, *x as u64 & mask(bits)))
}

/// The bits of a 32-bit float that is a constant, given as one or as a
/// cast of an integer constant.
pub(crate) fn float_k(&self, v: V) -> Option<f32> {
    let (v, cast) = match v {
        V::Inst(i) => match self.insts.get(i as usize)?.op {
            Op::Cast(Cast::Bitcast, x) => (x, true),
            _ => return None,
        },
        _ => (v, false),
    };
    let V::Const(i) = v else { return None };
    match &self.consts.get(i as usize)?.1 {
        Const::Float(bits) if !cast => Some(f32::from_bits(*bits)),
        Const::Int(_) if cast => {
            let (bits, x) = self.int_k(v)?;
            (bits == 32).then_some(f32::from_bits(x as u32))
        }
        _ => None,
    }
}

/// For a float that is a number and not an infinity whatever the program
/// reads: a power of two its magnitude does not pass.
pub(crate) fn bounded(&self, v: V, depth: u32) -> Option<f32> {
    if let Some(k) = self.float_k(v) {
        return k.is_finite().then(|| k.abs().max(1e-30).log2().ceil());
    }
    let V::Inst(i) = v else { return None };
    let depth = depth.checked_sub(1)?;
    let of = |v: V| self.bounded(v, depth);
    // (A power that overflows, or might with rounding, is no bound.)
    let held = |b: f32| (b < 126.0).then_some(b);
    match &self.insts[i as usize].op {
        Op::Cast(Cast::UiToFp | Cast::SiToFp, _) => Some(32.0),
        Op::Cast(Cast::Bitcast, x) => match *x {
            V::Inst(j) => match self.insts[j as usize].op {
                Op::Cast(Cast::Bitcast, y) if self.type_of(y) == self.type_of(v) => of(y),
                _ => None,
            },
            _ => None,
        },
        Op::Bin(Bin::Mul, a, b) => held(of(*a)? + of(*b)?),
        Op::Bin(Bin::Add | Bin::Sub, a, b) => held(of(*a)?.max(of(*b)?) + 1.0),
        Op::Select(_, a, b) => Some(of(*a)?.max(of(*b)?)),
        Op::Call(_, args) => {
            let (_, code) = self.int_k(*args.first()?)?;
            match (code, &args[1..]) {
                // Saturated, a fraction, a cosine or sine (of a number).
                (7, [_]) => Some(0.0),
                (6, [x]) => of(*x),
                (22 | 12 | 13, [x]) => of(*x).map(|_| 0.0),
                (26..=29, [x]) => held(of(*x)? + 1.0),
                // Of two numbers; or one of them the other way round: the
                // minimum (36) of a constant and a maximum of another.
                (35 | 36, [a, b]) => match (of(*a), of(*b)) {
                    (Some(x), Some(y)) => Some(x.max(y)),
                    _ => {
                        let other = if code == 35 { 36 } else { 35 };
                        let (inner, k) = if self.float_k(*b).is_some() { (*a, *b) } else { (*b, *a) };
                        let k = self.float_k(k).and_then(|_| of(k))?;
                        let V::Inst(j) = inner else { return None };
                        let Op::Call(_, inner) = &self.insts[j as usize].op else { return None };
                        let (_, code) = self.int_k(*inner.first()?)?;
                        let low = inner[1..].iter().find(|x| self.float_k(**x).is_some())?;
                        (code == other).then_some(())?;
                        Some(k.max(of(*low)?))
                    }
                },
                (46, [a, b, c]) => held((of(*a)? + of(*b)?).max(of(*c)?) + 1.0),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The constant `x` of the integer type `ty`, kept sign-extended as
/// [`Module::i32`] and [`Module::bool`] keep theirs.
pub(super) fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
    self.int_const(ty, signed(bits, x & mask(bits)))
}

/// If `v` is `xor(x, true)` or `xor(true, x)` on `i1`, returns `Some(x)`.
pub(super) fn is_bool_not(&self, v: V) -> Option<V> {
    let V::Inst(j) = v else { return None };
    let inst = &self.insts[j as usize];
    if self.int_bits(inst.ty) != Some(1) {
        return None;
    }
    let Op::Bin(Bin::Xor, a, b) = inst.op else {
        return None;
    };
    match (self.int_k(a), self.int_k(b)) {
        (None, Some((1, 1))) => Some(a),
        (Some((1, 1)), None) => Some(b),
        _ => None,
    }
}

/// Simplifies `xor(x, true)` for an `i1` instruction `i`: returns a direct
/// replacement value when possible, or rewrites `self.insts[i].op` in place
/// to an inverted comparison or `xor(x, true)`.
pub(super) fn negate_bool_in_place(&mut self, i: u32, x: V, changed: &mut bool) -> Option<V> {
    if let Some((1, k)) = self.int_k(x) {
        return Some(self.bool(k == 0));
    }
    if let Some(orig) = self.is_bool_not(x) {
        return Some(orig);
    }
    if let V::Inst(j) = x
        && let Op::Cmp(p, a, b) = self.insts[j as usize].op
        && (p <= pred::TRUE || (pred::EQ..=pred::SLE).contains(&p))
    {
        let opp = opposite(p);
        if opp == pred::FALSE {
            return Some(self.bool(false));
        }
        if opp == pred::TRUE {
            return Some(self.bool(true));
        }
        // Never emit `fcmp one` (`pred::ONE`): the AMD D3D12 driver
        // treats it as `une`.
        if opp != pred::ONE {
            self.insts[i as usize].op = Op::Cmp(opp, a, b);
            *changed = true;
            return None;
        }
    }
    let yes = self.bool(true);
    let already = matches!(
        self.insts[i as usize].op,
        Op::Bin(Bin::Xor, a, b) if (a == x && b == yes) || (a == yes && b == x)
    );
    if !already {
        self.insts[i as usize].op = Op::Bin(Bin::Xor, x, yes);
        *changed = true;
    }
    None
}

/// If `v` is an integer instruction of form `(x op c)` (with either operand
/// order for commutative `op`), returns `Some((x, c))`.
pub(super) fn bin_with_const(&self, v: V, want: Bin) -> Option<(V, u64)> {
    let V::Inst(j) = v else { return None };
    let Op::Bin(op, a, b) = self.insts[j as usize].op else {
        return None;
    };
    if op != want {
        return None;
    }
    match (self.int_k(a), self.int_k(b)) {
        (None, Some((_, k))) => Some((a, k)),
        (Some((_, k)), None)
            if matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor) =>
        {
            Some((b, k))
        }
        _ => None,
    }
}

/// If `v` is a two-valued integer driven by an `i1` condition `c`, returns
/// `(c, value_when_true, value_when_false)` masked to `bits`.
pub(super) fn two_valued_int(&self, v: V, bits: u32) -> Option<(V, u64, u64)> {
    if bits == 1 && self.int_k(v).is_none() {
        return Some((v, 1, 0));
    }
    let V::Inst(j) = v else { return None };
    match self.insts[j as usize].op {
        Op::Select(c, t, f) => {
            let (_, k1) = self.int_k(t)?;
            let (_, k2) = self.int_k(f)?;
            Some((c, k1, k2))
        }
        Op::Cast(Cast::ZExt, b) if self.int_bits(self.type_of(b)) == Some(1) => {
            Some((b, 1, 0))
        }
        Op::Cast(Cast::SExt, b) if self.int_bits(self.type_of(b)) == Some(1) => {
            Some((b, mask(bits), 0))
        }
        _ => None,
    }
}

pub(super) fn is_complement(&self, a: V, b: V, bits: u32, all: u64) -> bool {
    if self
        .bin_with_const(a, Bin::Xor)
        .is_some_and(|(x, c)| x == b && c == all)
        || self
            .bin_with_const(b, Bin::Xor)
            .is_some_and(|(x, c)| x == a && c == all)
    {
        return true;
    }
    if bits == 1
        && let (V::Inst(ia), V::Inst(ib)) = (a, b)
        && let (&Op::Cmp(pa, xa, ya), &Op::Cmp(pb, xb, yb)) =
            (&self.insts[ia as usize].op, &self.insts[ib as usize].op)
        && (pa <= pred::TRUE || (pred::EQ..=pred::SLE).contains(&pa))
        && (pb <= pred::TRUE || (pred::EQ..=pred::SLE).contains(&pb))
        && xa == xb
        && ya == yb
        && opposite(pa) == pb
    {
        return true;
    }
    false
}
}


pub(crate) fn write_kind(f: &Func) -> WriteKind {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    if name == "barrier" {
        WriteKind::Barrier
    } else if name.starts_with("storeOutput")
        || name.starts_with("storeVertexOutput")
        || name.starts_with("storePrimitiveOutput")
        || matches!(
            name,
            "emitIndices" | "setMeshOutputCounts" | "emitStream" | "cutStream"
        )
    {
        WriteKind::OutputOnly
    } else if name.starts_with("bufferStore")
        || name.starts_with("rawBufferStore")
        || name.starts_with("textureStore")
        || name.starts_with("atomicBinOp")
        || name.starts_with("atomicCompareExchange")
    {
        WriteKind::ResourceMemory
    } else {
        WriteKind::All
    }
}

pub(crate) fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
pub(crate) fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// What `v` stands for after the replacements so far.
pub(crate) fn resolve(repl: &[Option<V>], mut v: V) -> V {
    while let V::Inst(i) = v {
        match repl[i as usize] {
            Some(r) => v = r,
            None => break,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
pub(crate) fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) | Op::VolatileLoad(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

pub(crate) fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    match f.attr {
        Some(Attr::ReadNone) if name.starts_with("deriv") => Effect::Lanes,
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") || name.starts_with("quad") => {
            Effect::Lanes
        }
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have
        // none: they read the other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") || name.starts_with("deriv") => {
            Effect::Lanes
        }
        _ => Effect::Writes,
    }
}
