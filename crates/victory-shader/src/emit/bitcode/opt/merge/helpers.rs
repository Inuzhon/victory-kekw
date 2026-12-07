use super::*;

impl Module {
/// What kind of instruction `i` is for merging.
pub(crate) fn class(&self, effects: &[Effect], i: u32) -> Effect {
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

pub(crate) fn key(&self, i: u32) -> Option<Key> {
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

/// Whether a `dx.op.*` name is a pure value-only math intrinsic safe to
/// execute speculatively (never accesses descriptors, resources, inputs,
/// or memory, and never traps on any bit pattern).
pub(crate) fn is_speculatable_pure_call(name: &str) -> bool {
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
pub(crate) fn can_hoist(&self, effects: &[Effect], i: u32, guaranteed: bool) -> bool {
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
pub(crate) fn operands_invariant(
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
