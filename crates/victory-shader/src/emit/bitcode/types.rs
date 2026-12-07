use super::*;

impl Module {
/// Remap mesh signature IDs after linking and erase stores to unconsumed outputs.
pub(crate) fn link_signature_ops(
    &mut self,
    vertices: &[Option<(u32, u8)>],
    prims: &[Option<(u32, u8)>],
    inputs: &[Option<(u32, u8)>],
) {
    let mut removed = vec![false; self.insts.len()];
    for (id, drop_op) in removed.iter_mut().enumerate() {
        let Op::Call(f, args) = &self.insts[id].op else { continue };
        let name = &self.funcs[*f as usize].name;
        let map = if name.starts_with("dx.op.storeVertexOutput.") {
            vertices
        } else if name.starts_with("dx.op.storePrimitiveOutput.") {
            prims
        } else if name.starts_with("dx.op.loadInput.") || name.starts_with("dx.op.attributeAtVertex.") {
            inputs
        } else {
            continue;
        };
        let old = self.int_value(args[1]).expect("constant signature id") as usize;
        let column = self.int_value(args[3]).expect("constant signature column") as u8;
        if let Some((new, width)) = map[old] && column < width {
            let new = self.i32(new);
            if let Op::Call(_, args) = &mut self.insts[id].op {
                args[1] = new;
            }
        } else {
            *drop_op = true;
        }
    }
    for block in &mut self.blocks {
        block.body.retain(|&id| !removed[id as usize]);
    }
}

pub(crate) fn ty(&mut self, def: TypeDef) -> Ty {
    if let Some(&t) = self.type_ids.get(&def) {
        return Ty(t);
    }
    let t = self.types.len() as u32;
    self.types.push(def.clone());
    self.type_ids.insert(def, t);
    Ty(t)
}

pub fn void(&mut self) -> Ty {
    self.ty(TypeDef::Void)
}

pub fn int(&mut self, bits: u32) -> Ty {
    self.ty(TypeDef::Int(bits))
}

pub fn float(&mut self) -> Ty {
    self.ty(TypeDef::Float)
}

pub fn double(&mut self) -> Ty {
    self.ty(TypeDef::Double)
}

pub fn ptr(&mut self, to: Ty) -> Ty {
    self.ty(TypeDef::Ptr(to, 0))
}

pub fn ptr_in(&mut self, to: Ty, space: u32) -> Ty {
    self.ty(TypeDef::Ptr(to, space))
}

pub fn array(&mut self, n: u32, of: Ty) -> Ty {
    self.ty(TypeDef::Array(n, of))
}

pub fn named_struct(&mut self, name: &str, fields: Vec<Ty>) -> Ty {
    self.ty(TypeDef::Struct(Some(name.into()), fields))
}

pub fn func_ty(&mut self, ret: Ty, params: Vec<Ty>) -> Ty {
    self.ty(TypeDef::Func(ret, params))
}

pub(crate) fn is_void(&self, t: Ty) -> bool {
    self.types[t.0 as usize] == TypeDef::Void
}

pub(crate) fn constant(&mut self, ty: Ty, c: Const) -> V {
    if let Some(&i) = self.const_ids.get(&(ty, c.clone())) {
        return V::Const(i);
    }
    let i = self.consts.len() as u32;
    self.consts.push((ty, c.clone()));
    self.const_ids.insert((ty, c), i);
    V::Const(i)
}

pub fn int_const(&mut self, ty: Ty, v: i64) -> V {
    self.constant(ty, Const::Int(v))
}

pub fn i32(&mut self, v: u32) -> V {
    let t = self.int(32);
    self.int_const(t, i64::from(v as i32))
}

pub fn i8(&mut self, v: u8) -> V {
    let t = self.int(8);
    self.int_const(t, i64::from(v as i8))
}

pub fn bool(&mut self, v: bool) -> V {
    let t = self.int(1);
    self.int_const(t, -i64::from(v))
}

pub fn f32(&mut self, bits: u32) -> V {
    let t = self.float();
    self.constant(t, Const::Float(bits))
}

pub fn undef(&mut self, ty: Ty) -> V {
    self.constant(ty, Const::Undef)
}

/// A constant struct or array of constants.
pub fn aggregate(&mut self, ty: Ty, fields: &[V]) -> V {
    let ids = fields
        .iter()
        .map(|f| match f {
            V::Const(i) => *i,
            _ => panic!("aggregate of a non-constant"),
        })
        .collect();
    self.constant(ty, Const::Aggregate(ids))
}

/// The value of an integer constant; `None` for anything else.
pub fn int_value(&self, v: V) -> Option<i64> {
    match v {
        V::Const(i) => match self.consts[i as usize].1 {
            Const::Int(x) => Some(x),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn call_args<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [V]> {
    self.insts.iter().filter_map(move |inst| match &inst.op {
        Op::Call(f, args) if self.funcs[*f as usize].name == name => Some(args.as_slice()),
        _ => None,
    })
}

/// Whether `v` is computed from a value masked with `!3` (a test's look at an address).
#[cfg(test)]
pub(crate) fn clears_low_bits(&self, v: V) -> bool {
    let V::Inst(i) = v else { return false };
    match &self.insts[i as usize].op {
        Op::Bin(Bin::And, _, b) if self.int_value(*b) == Some(-4) => true,
        Op::Bin(_, a, b) => self.clears_low_bits(*a) || self.clears_low_bits(*b),
        _ => false,
    }
}

/// Evaluate the integer address arithmetic of a synthetic test shader with known user data.
#[cfg(test)]
pub(crate) fn address_value(&self, v: V, user: &[u32]) -> Option<u32> {
    if let Some(n) = self.int_value(v) {
        return Some(n as u32);
    }
    let V::Inst(i) = v else { return None };
    let eval = |v| self.address_value(v, user);
    match &self.insts[i as usize].op {
        Op::Bin(op, a, b) => {
            let (a, b) = (eval(*a)?, eval(*b)?);
            Some(match op {
                Bin::Add => a.wrapping_add(b),
                Bin::Shl => a.wrapping_shl(b),
                Bin::LShr => a.wrapping_shr(b),
                Bin::AShr => (a as i32).wrapping_shr(b) as u32,
                Bin::And => a & b,
                _ => return None,
            })
        }
        Op::Extract(V::Inst(i), dword) => {
            let Op::Call(f, args) = &self.insts[*i as usize].op else {
                return None;
            };
            if self.funcs[*f as usize].name != "dx.op.cbufferLoadLegacy.i32" {
                return None;
            }
            let row = self.int_value(args[2])? as usize;
            user.get(4 * row + *dword as usize).copied()
        }
        Op::Call(f, args)
            if self.funcs[*f as usize].name == "dx.op.binary.i32"
                && self.int_value(args[0]) == Some(40) =>
        {
            Some(eval(args[1])?.min(eval(args[2])?))
        }
        _ => None,
    }
}

/// Gives constant `old` the content of `new` (both stay valid).
pub fn replace_const(&mut self, old: V, new: V) {
    if let (V::Const(o), V::Const(n)) = (old, new) {
        self.consts[o as usize] = self.consts[n as usize].clone();
    }
}
}
