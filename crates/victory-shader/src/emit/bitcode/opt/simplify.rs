use super::*;

mod helpers;

impl Module {
/// The value instruction `i` is known to have without it, if any: a
/// constant or an earlier value. May instead give `i` simpler operands
/// (`changed` says so).
pub(super) fn simplify(&mut self, i: u32, changed: &mut bool) -> Option<V> {
    let ty = self.insts[i as usize].ty;
    match self.insts[i as usize].op {
        Op::Bin(op, a, b) => {
            // Floats: `x + 0.0`, `x * 1.0` and the like are not `x` for
            // every `x` (a negative zero, a signalling NaN).
            let bits = self.int_bits(ty)?;
            let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
            let all = mask(bits);
            if let (Some(x), Some(y)) = (ka, kb) {
                // A shift by the width or more and a division by zero
                // (or signed MIN / -1) have no defined result: left as they are.
                let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                let r = match op {
                    Bin::Add => x.wrapping_add(y),
                    Bin::Sub => x.wrapping_sub(y),
                    Bin::Mul => x.wrapping_mul(y),
                    Bin::And => x & y,
                    Bin::Or => x | y,
                    Bin::Xor => x ^ y,
                    Bin::Shl => x << amount?,
                    Bin::LShr => x >> amount?,
                    Bin::AShr => (signed(bits, x) >> amount?) as u64,
                    Bin::UDiv if y != 0 => x / y,
                    Bin::SDiv
                        if y != 0
                            && !(signed(bits, y) == -1 && x == (1u64 << (bits - 1))) =>
                    {
                        (signed(bits, x) / signed(bits, y)) as u64
                    }
                    Bin::URem if y != 0 => x % y,
                    _ => return None,
                };
                return Some(self.k(ty, bits, r));
            }
            // Direct single-instruction identities.
            match (op, ka, kb) {
                (
                    Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                    _,
                    Some(0),
                ) => return Some(a),
                (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => return Some(b),
                (Bin::Mul | Bin::UDiv, _, Some(1)) => return Some(a),
                (Bin::SDiv, _, Some(1)) if bits > 1 => return Some(a),
                (Bin::Mul, Some(1), _) => return Some(b),
                (Bin::Mul | Bin::And, _, Some(0)) => return Some(b),
                (Bin::Mul | Bin::And, Some(0), _) => return Some(a),
                (Bin::URem, _, Some(1)) => return Some(self.k(ty, bits, 0)),
                (Bin::And, _, Some(m)) if m == all => return Some(a),
                (Bin::And, Some(m), _) if m == all => return Some(b),
                (Bin::Or, _, Some(m)) if m == all => return Some(b),
                (Bin::Or, Some(m), _) if m == all => return Some(a),
                (Bin::And | Bin::Or, _, _) if a == b => return Some(a),
                (Bin::Sub | Bin::Xor, _, _) if a == b => return Some(self.k(ty, bits, 0)),
                _ => {}
            }
            // Algebraic, bitwise, shift-mask, and power-of-two strength reduction.
            match op {
                Bin::Xor => {
                    if bits == 1 {
                        match (ka, kb) {
                            (None, Some(1)) => return self.negate_bool_in_place(i, a, changed),
                            (Some(1), None) => return self.negate_bool_in_place(i, b, changed),
                            _ => {}
                        }
                    }
                    let const_pair = match (ka, kb) {
                        (None, Some(c2)) => Some((a, c2)),
                        (Some(c2), None) => Some((b, c2)),
                        _ => None,
                    };
                    if let Some((other, c2)) = const_pair
                        && let Some((x, c1)) = self.bin_with_const(other, Bin::Xor)
                    {
                        let c = (c1 ^ c2) & all;
                        if c == 0 {
                            return Some(x);
                        }
                        let ck = self.k(ty, bits, c);
                        self.insts[i as usize].op = Op::Bin(Bin::Xor, x, ck);
                        *changed = true;
                        return None;
                    }
                    // `(x ^ y) ^ y => x` and symmetric forms.
                    if let V::Inst(j) = a
                        && let Op::Bin(Bin::Xor, x, y) = self.insts[j as usize].op
                    {
                        if y == b {
                            return Some(x);
                        }
                        if x == b {
                            return Some(y);
                        }
                    }
                    if let V::Inst(j) = b
                        && let Op::Bin(Bin::Xor, x, y) = self.insts[j as usize].op
                    {
                        if y == a {
                            return Some(x);
                        }
                        if x == a {
                            return Some(y);
                        }
                    }
                    None
                }
                Bin::Add => {
                    let const_pair = match (ka, kb) {
                        (None, Some(c2)) => Some((a, c2)),
                        (Some(c2), None) => Some((b, c2)),
                        _ => None,
                    };
                    if let Some((other, c2)) = const_pair {
                        if let Some((x, c1)) = self.bin_with_const(other, Bin::Add) {
                            let c = c1.wrapping_add(c2) & all;
                            if c == 0 {
                                return Some(x);
                            }
                            let ck = self.k(ty, bits, c);
                            self.insts[i as usize].op = Op::Bin(Bin::Add, x, ck);
                            *changed = true;
                            return None;
                        }
                        if let Some((x, c1)) = self.bin_with_const(other, Bin::Sub) {
                            let d = c2.wrapping_sub(c1) & all;
                            if d == 0 {
                                return Some(x);
                            }
                            let dk = self.k(ty, bits, d);
                            self.insts[i as usize].op = Op::Bin(Bin::Add, x, dk);
                            *changed = true;
                            return None;
                        }
                    }
                    // `(x - y) + y => x` and `y + (x - y) => x`.
                    if let V::Inst(j) = a
                        && let Op::Bin(Bin::Sub, x, y) = self.insts[j as usize].op
                        && y == b
                    {
                        return Some(x);
                    }
                    if let V::Inst(j) = b
                        && let Op::Bin(Bin::Sub, x, y) = self.insts[j as usize].op
                        && y == a
                    {
                        return Some(x);
                    }
                    None
                }
                Bin::Sub => {
                    if let Some(c2) = kb {
                        if let Some((x, c1)) = self.bin_with_const(a, Bin::Sub) {
                            let c = c1.wrapping_add(c2) & all;
                            if c == 0 {
                                return Some(x);
                            }
                            let ck = self.k(ty, bits, c);
                            self.insts[i as usize].op = Op::Bin(Bin::Sub, x, ck);
                            *changed = true;
                            return None;
                        }
                        if let Some((x, c1)) = self.bin_with_const(a, Bin::Add) {
                            let d = c1.wrapping_sub(c2) & all;
                            if d == 0 {
                                return Some(x);
                            }
                            let dk = self.k(ty, bits, d);
                            self.insts[i as usize].op = Op::Bin(Bin::Add, x, dk);
                            *changed = true;
                            return None;
                        }
                    }
                    // `(x + y) - y => x` and `(y + x) - y => x`.
                    if let V::Inst(j) = a
                        && let Op::Bin(Bin::Add, x, y) = self.insts[j as usize].op
                    {
                        if y == b {
                            return Some(x);
                        }
                        if x == b {
                            return Some(y);
                        }
                    }
                    None
                }
                Bin::And => {
                    if self.is_complement(a, b, bits, all) {
                        return Some(self.k(ty, bits, 0));
                    }
                    if let V::Inst(j) = a
                        && let Op::Bin(Bin::Or, x, y) = self.insts[j as usize].op
                        && (x == b || y == b)
                    {
                        return Some(b);
                    }
                    if let V::Inst(j) = b
                        && let Op::Bin(Bin::Or, x, y) = self.insts[j as usize].op
                        && (x == a || y == a)
                    {
                        return Some(a);
                    }
                    let const_pair = match (ka, kb) {
                        (None, Some(c2)) => Some((a, c2)),
                        (Some(c2), None) => Some((b, c2)),
                        _ => None,
                    };
                    if let Some((other, c2)) = const_pair {
                        if let Some((x, c1)) = self.bin_with_const(other, Bin::And) {
                            let c = c1 & c2;
                            if c == 0 {
                                return Some(self.k(ty, bits, 0));
                            }
                            if c == c1 {
                                return Some(other);
                            }
                            let ck = self.k(ty, bits, c);
                            self.insts[i as usize].op = Op::Bin(Bin::And, x, ck);
                            *changed = true;
                            return None;
                        }
                        if let Some((_, s)) = self.bin_with_const(other, Bin::Shl)
                            && s > 0
                            && s < u64::from(bits)
                        {
                            let valid = (all << s) & all;
                            if c2 & valid == 0 {
                                return Some(self.k(ty, bits, 0));
                            }
                            if c2 & valid == valid {
                                return Some(other);
                            }
                        }
                        if let Some((_, s)) = self.bin_with_const(other, Bin::LShr)
                            && s > 0
                            && s < u64::from(bits)
                        {
                            let valid = all >> s;
                            if c2 & valid == 0 {
                                return Some(self.k(ty, bits, 0));
                            }
                            if c2 & valid == valid {
                                return Some(other);
                            }
                        }
                        if let Some((x, c1)) = self.bin_with_const(other, Bin::Or) {
                            if c1 & c2 == c2 {
                                return Some(self.k(ty, bits, c2));
                            }
                            if c1 & c2 == 0 {
                                let ck = self.k(ty, bits, c2);
                                self.insts[i as usize].op = Op::Bin(Bin::And, x, ck);
                                *changed = true;
                                return None;
                            }
                        }
                        // `and(zext i1 b, c)` is `zext i1 b` when bit 0 is set, else 0.
                        if let V::Inst(z) = other
                            && let Op::Cast(Cast::ZExt, src) = self.insts[z as usize].op
                            && self.int_bits(self.type_of(src)) == Some(1)
                        {
                            return Some(if c2 & 1 != 0 {
                                other
                            } else {
                                self.k(ty, bits, 0)
                            });
                        }
                    }
                    None
                }
                Bin::Or => {
                    if self.is_complement(a, b, bits, all) {
                        return Some(self.k(ty, bits, all));
                    }
                    if let V::Inst(j) = a
                        && let Op::Bin(Bin::And, x, y) = self.insts[j as usize].op
                        && (x == b || y == b)
                    {
                        return Some(b);
                    }
                    if let V::Inst(j) = b
                        && let Op::Bin(Bin::And, x, y) = self.insts[j as usize].op
                        && (x == a || y == a)
                    {
                        return Some(a);
                    }
                    let const_pair = match (ka, kb) {
                        (None, Some(c2)) => Some((a, c2)),
                        (Some(c2), None) => Some((b, c2)),
                        _ => None,
                    };
                    if let Some((other, c2)) = const_pair {
                        if let Some((x, c1)) = self.bin_with_const(other, Bin::Or) {
                            let c = (c1 | c2) & all;
                            if c == all {
                                return Some(self.k(ty, bits, all));
                            }
                            if c == c1 {
                                return Some(other);
                            }
                            let ck = self.k(ty, bits, c);
                            self.insts[i as usize].op = Op::Bin(Bin::Or, x, ck);
                            *changed = true;
                            return None;
                        }
                        if let Some((x, c1)) = self.bin_with_const(other, Bin::And)
                            && (c1 | c2) & all == all
                        {
                            let ck = self.k(ty, bits, c2);
                            self.insts[i as usize].op = Op::Bin(Bin::Or, x, ck);
                            *changed = true;
                            return None;
                        }
                    }
                    None
                }
                Bin::Shl | Bin::LShr | Bin::AShr => {
                    if let Some(c2) = kb
                        && c2 < u64::from(bits)
                    {
                        if let Some((x, c1)) = self.bin_with_const(a, op)
                            && c1 < u64::from(bits)
                            && let Some(sum) = c1.checked_add(c2)
                        {
                            if sum < u64::from(bits) {
                                let sk = self.k(ty, bits, sum);
                                self.insts[i as usize].op = Op::Bin(op, x, sk);
                                *changed = true;
                                return None;
                            }
                            if matches!(op, Bin::Shl | Bin::LShr) {
                                return Some(self.k(ty, bits, 0));
                            }
                            let max_s = u64::from(bits - 1);
                            if c1 == max_s {
                                return Some(a);
                            }
                            let sk = self.k(ty, bits, max_s);
                            self.insts[i as usize].op = Op::Bin(Bin::AShr, x, sk);
                            *changed = true;
                            return None;
                        }
                        if c2 > 0
                            && matches!(op, Bin::Shl | Bin::LShr)
                            && let Some((x, m)) = self.bin_with_const(a, Bin::And)
                        {
                            let (kept, valid) = if op == Bin::Shl {
                                ((m << c2) & all, (all << c2) & all)
                            } else {
                                (m >> c2, all >> c2)
                            };
                            if kept == 0 {
                                return Some(self.k(ty, bits, 0));
                            }
                            if kept == valid {
                                self.insts[i as usize].op = Op::Bin(op, x, b);
                                *changed = true;
                                return None;
                            }
                        }
                    }
                    None
                }
                Bin::Mul => {
                    let const_pair = match (ka, kb) {
                        (None, Some(c)) => Some((a, c)),
                        (Some(c), None) => Some((b, c)),
                        _ => None,
                    };
                    if let Some((other, c2)) = const_pair {
                        let folded = if let Some((x, c1)) = self.bin_with_const(other, Bin::Mul)
                        {
                            Some((x, c1.wrapping_mul(c2) & all))
                        } else if let Some((x, s)) = self.bin_with_const(other, Bin::Shl)
                            && s > 0
                            && s < u64::from(bits)
                        {
                            Some((x, (c2 << s) & all))
                        } else {
                            None
                        };
                        if let Some((x, c)) = folded {
                            if c == 0 {
                                return Some(self.k(ty, bits, 0));
                            }
                            if c == 1 {
                                return Some(x);
                            }
                            if c.is_power_of_two() {
                                let sh = self.k(ty, bits, u64::from(c.trailing_zeros()));
                                self.insts[i as usize].op = Op::Bin(Bin::Shl, x, sh);
                            } else {
                                let ck = self.k(ty, bits, c);
                                self.insts[i as usize].op = Op::Bin(Bin::Mul, x, ck);
                            }
                            *changed = true;
                            return None;
                        }
                        if c2 > 1 && c2.is_power_of_two() {
                            let sh = self.k(ty, bits, u64::from(c2.trailing_zeros()));
                            self.insts[i as usize].op = Op::Bin(Bin::Shl, other, sh);
                            *changed = true;
                        }
                    }
                    None
                }
                Bin::UDiv => {
                    if let Some(c) = kb
                        && c > 1
                        && c.is_power_of_two()
                    {
                        let sh = self.k(ty, bits, u64::from(c.trailing_zeros()));
                        self.insts[i as usize].op = Op::Bin(Bin::LShr, a, sh);
                        *changed = true;
                    }
                    None
                }
                Bin::URem => {
                    if let Some(c) = kb
                        && c > 1
                        && c.is_power_of_two()
                    {
                        let m = self.k(ty, bits, c - 1);
                        self.insts[i as usize].op = Op::Bin(Bin::And, a, m);
                        *changed = true;
                    }
                    None
                }
                _ => None,
            }
        }
        Op::Cmp(p, a, b) if p <= pred::TRUE => {
            if p == pred::FALSE {
                return Some(self.bool(false));
            }
            if p == pred::TRUE {
                return Some(self.bool(true));
            }
            // Two float constants compare one way (`v_mul_legacy` asks
            // whether its constant factor is zero).
            let (V::Const(x), V::Const(y)) = (a, b) else {
                return None;
            };
            let (Const::Float(x), Const::Float(y)) =
                (&self.consts[x as usize].1, &self.consts[y as usize].1)
            else {
                return None;
            };
            let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
            let unordered = x.is_nan() || y.is_nan();
            // Bits 0-2 of a predicate: equal, greater, less; bit 3:
            // or unordered.
            let holds = if unordered {
                p & 8 != 0
            } else {
                (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
            };
            Some(self.bool(holds))
        }
        Op::Cmp(p, a, b) => {
            if !(pred::EQ..=pred::SLE).contains(&p) {
                return None;
            }
            let holds = |x: u64, y: u64, bits: u32| {
                let (sx, sy) = (signed(bits, x), signed(bits, y));
                match p {
                    pred::EQ => x == y,
                    pred::NE => x != y,
                    pred::IUGT => x > y,
                    pred::IUGE => x >= y,
                    pred::IULT => x < y,
                    pred::IULE => x <= y,
                    pred::SGT => sx > sy,
                    pred::SGE => sx >= sy,
                    pred::SLT => sx < sy,
                    _ => sx <= sy,
                }
            };
            if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                return Some(self.bool(holds(x, y, bits)));
            }
            if a == b {
                return Some(self.bool(holds(0, 0, 32)));
            }
            // Comparing `select(c, k1, k2)`, `zext i1 c`, `sext i1 c`, or
            // `i1` against an integer constant reduces directly to a
            // constant, `c`, or `!c`.
            let reduced = if let Some((bits, k)) = self.int_k(b)
                && let Some((c, k1, k2)) = self.two_valued_int(a, bits)
            {
                Some((c, holds(k1, k, bits), holds(k2, k, bits)))
            } else if let Some((bits, k)) = self.int_k(a)
                && let Some((c, k1, k2)) = self.two_valued_int(b, bits)
            {
                Some((c, holds(k, k1, bits), holds(k, k2, bits)))
            } else {
                None
            };
            if let Some((c, wt, wf)) = reduced {
                return match (wt, wf) {
                    (true, true) => Some(self.bool(true)),
                    (false, false) => Some(self.bool(false)),
                    (true, false) => Some(c),
                    (false, true) => self.negate_bool_in_place(i, c, changed),
                };
            }
            None
        }
        Op::Select(mut c, mut t, mut f) => {
            let mut inner = false;
            while let Some(not_c) = self.is_bool_not(c) {
                c = not_c;
                std::mem::swap(&mut t, &mut f);
                inner = true;
            }
            if let Some((_, c)) = self.int_k(c) {
                return Some(if c != 0 { t } else { f });
            }
            // Under the same condition an inner select is one of its
            // operands (two guarded writes of one register in a row).
            while let V::Inst(x) = t
                && let Op::Select(c2, t2, _) = self.insts[x as usize].op
                && c2 == c
            {
                (t, inner) = (t2, true);
            }
            while let V::Inst(x) = f
                && let Op::Select(c2, _, f2) = self.insts[x as usize].op
                && c2 == c
            {
                (f, inner) = (f2, true);
            }
            if t == f {
                return Some(t);
            }
            if self.int_bits(ty) == Some(1) {
                let (kt, kf) = (self.int_k(t).map(|k| k.1), self.int_k(f).map(|k| k.1));
                match (kt, kf) {
                    (Some(1), Some(0)) => return Some(c),
                    (Some(0), Some(1)) => return self.negate_bool_in_place(i, c, changed),
                    (Some(1), _) => {
                        if f == c {
                            return Some(c);
                        }
                        self.insts[i as usize].op = Op::Bin(Bin::Or, c, f);
                        *changed = true;
                        return None;
                    }
                    (_, Some(0)) => {
                        if t == c {
                            return Some(c);
                        }
                        self.insts[i as usize].op = Op::Bin(Bin::And, c, t);
                        *changed = true;
                        return None;
                    }
                    _ => {}
                }
                if t == c {
                    self.insts[i as usize].op = Op::Bin(Bin::Or, c, f);
                    *changed = true;
                    return None;
                }
                if f == c {
                    self.insts[i as usize].op = Op::Bin(Bin::And, c, t);
                    *changed = true;
                    return None;
                }
            }
            if inner {
                self.insts[i as usize].op = Op::Select(c, t, f);
                *changed = true;
            }
            None
        }
        Op::Cast(op, x) => {
            let from = self.type_of(x);
            let through = match x {
                V::Inst(y) => match self.insts[y as usize].op {
                    Op::Cast(op2, z) => Some((op2, z)),
                    _ => None,
                },
                _ => None,
            };
            match op {
                Cast::Bitcast => {
                    if from == ty {
                        return Some(x);
                    }
                    // There and back: the bits are the same.
                    if let Some((Cast::Bitcast, z)) = through
                        && self.type_of(z) == ty
                    {
                        return Some(z);
                    }
                    if let V::Inst(s) = x
                        && let Op::Select(c, a, b) = self.insts[s as usize].op
                        && let Some(a2) = self.free_bitcast(a, from, ty)
                        && let Some(b2) = self.free_bitcast(b, from, ty)
                    {
                        self.insts[i as usize].op = Op::Select(c, a2, b2);
                        *changed = true;
                        return None;
                    }
                    self.const_bitcast(x, from, ty)
                }
                Cast::ZExt | Cast::SExt | Cast::Trunc => {
                    let to = self.int_bits(ty)?;
                    if let Some((bits, k)) = self.int_k(x) {
                        let k = if op == Cast::SExt {
                            signed(bits, k) as u64
                        } else {
                            k
                        };
                        return Some(self.k(ty, to, k));
                    }
                    // Widened and narrowed again.
                    if op == Cast::Trunc
                        && let Some((Cast::ZExt | Cast::SExt, z)) = through
                        && self.type_of(z) == ty
                    {
                        return Some(z);
                    }
                    None
                }
                _ => None,
            }
        }
        _ => None,
    }
}

}
