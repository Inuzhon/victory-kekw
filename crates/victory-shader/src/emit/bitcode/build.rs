use super::*;

impl Module {
/// A function declaration (or `main` with `body`), found by name.
pub fn function(&mut self, name: &str, ty: Ty, attr: Option<Attr>, body: bool) -> V {
    if let Some(&i) = self.func_ids.get(name) {
        return V::Func(i);
    }
    let i = self.funcs.len() as u32;
    self.funcs.push(Func {
        name: name.into(),
        ty,
        attr,
        body,
    });
    self.func_ids.insert(name.into(), i);
    V::Func(i)
}

/// An external global of type `ty` in address space `space` (DXIL
/// declares thread-group shared memory this way).
pub fn global(&mut self, name: &str, ty: Ty, space: u32) -> V {
    let ptr = self.ptr_in(ty, space);
    self.globals.push(Global {
        name: name.into(),
        ty,
        ptr,
        space,
        init: None,
    });
    V::Global(self.globals.len() as u32 - 1)
}

/// An internal constant global initialised with the constant `init`.
pub fn constant_global(&mut self, name: &str, init: V) -> V {
    let V::Const(i) = init else {
        panic!("a global initialised with a non-constant")
    };
    let ty = self.consts[i as usize].0;
    let g = self.global(name, ty, 0);
    if let V::Global(n) = g {
        self.globals[n as usize].init = Some(i);
    }
    g
}

/// Notes what instruction `v` is for (see [`Tag`]); only when modules
/// are counted.
pub fn tag(&mut self, v: V, tag: Tag) {
    if let V::Inst(i) = v
        && census::enabled()
    {
        self.tags.insert(i, tag);
    }
}

pub fn new_block(&mut self) -> usize {
    self.blocks.push(Block::default());
    self.blocks.len() - 1
}

pub fn type_of(&self, v: V) -> Ty {
    match v {
        V::Global(i) => self.globals[i as usize].ptr,
        V::Const(i) => self.consts[i as usize].0,
        V::Inst(i) => self.insts[i as usize].ty,
        V::Func(i) => {
            let t = self.funcs[i as usize].ty;
            *self
                .type_ids
                .get(&TypeDef::Ptr(t, 0))
                .map(|t| Ty(*t))
                .as_ref()
                .expect("function pointer type")
        }
    }
}

pub(crate) fn follow(&self, mut block: usize) -> usize {
    for _ in 0..64 {
        match self.redirect.get(&block) {
            Some(&next) if next != block => block = next,
            _ => break,
        }
    }
    block
}

/// Instructions aimed at `from` after this belong in `to` (a meet closed `from`).
pub fn continues(&mut self, from: usize, to: usize) {
    self.redirect.insert(from, to);
}

pub(crate) fn push(&mut self, block: usize, ty: Ty, op: Op) -> V {
    let block = self.follow(block);
    let i = self.insts.len() as u32;
    self.insts.push(Inst { ty, op });
    // Terminators are kept apart, so a block can still grow at its end.
    self.blocks[block].body.push(i);
    V::Inst(i)
}

pub fn bin(&mut self, block: usize, op: Bin, a: V, b: V) -> V {
    let ty = self.type_of(a);
    self.push(block, ty, Op::Bin(op, a, b))
}

pub fn cast(&mut self, block: usize, op: Cast, v: V, to: Ty) -> V {
    self.push(block, to, Op::Cast(op, v))
}

pub fn cmp(&mut self, block: usize, pred: u8, a: V, b: V) -> V {
    let t = self.int(1);
    self.push(block, t, Op::Cmp(pred, a, b))
}

pub fn select(&mut self, block: usize, c: V, t: V, f: V) -> V {
    let ty = self.type_of(t);
    self.push(block, ty, Op::Select(c, t, f))
}

pub fn extract(&mut self, block: usize, agg: V, index: u32) -> V {
    let ty = match &self.types[self.type_of(agg).0 as usize] {
        TypeDef::Struct(_, f) => f[index as usize],
        TypeDef::Array(_, t) => *t,
        t => panic!("extractvalue from {t:?}"),
    };
    self.push(block, ty, Op::Extract(agg, index))
}

pub fn call(&mut self, block: usize, f: V, args: Vec<V>) -> V {
    let V::Func(i) = f else {
        panic!("call of a non-function")
    };
    let TypeDef::Func(ret, _) = self.types[self.funcs[i as usize].ty.0 as usize] else {
        unreachable!()
    };
    self.push(block, ret, Op::Call(i, args))
}

/// A phi at the top of `block`; incoming values come with [`Module::set_phi`].
pub fn phi(&mut self, block: usize, ty: Ty) -> V {
    let i = self.insts.len() as u32;
    self.insts.push(Inst {
        ty,
        op: Op::Phi(Vec::new()),
    });
    self.blocks[block].phis.push(i);
    V::Inst(i)
}

/// The address of element `index` of the array `ptr` points to.
pub fn element(&mut self, block: usize, ptr: V, index: V) -> V {
    let TypeDef::Ptr(arr, space) = self.types[self.type_of(ptr).0 as usize] else {
        panic!("element of a non-pointer")
    };
    let TypeDef::Array(_, elem) = self.types[arr.0 as usize] else {
        panic!("element of a non-array")
    };
    let ty = self.ptr_in(elem, space);
    let zero = self.i32(0);
    self.push(block, ty, Op::Gep(arr, ptr, vec![zero, index]))
}

pub fn load(&mut self, block: usize, ptr: V) -> V {
    let TypeDef::Ptr(ty, _) = self.types[self.type_of(ptr).0 as usize] else {
        panic!("load from a non-pointer")
    };
    self.push(block, ty, Op::Load(ptr))
}

/// A load the optimiser and the driver must not lift out of a wait loop.
pub fn load_volatile(&mut self, block: usize, ptr: V) -> V {
    let TypeDef::Ptr(ty, _) = self.types[self.type_of(ptr).0 as usize] else {
        panic!("load from a non-pointer")
    };
    self.push(block, ty, Op::VolatileLoad(ptr))
}

pub fn store(&mut self, block: usize, ptr: V, value: V) {
    let void = self.void();
    self.push(block, void, Op::Store(ptr, value));
}

pub fn atomic(&mut self, block: usize, op: Rmw, ptr: V, value: V) -> V {
    let ty = self.type_of(value);
    self.push(block, ty, Op::AtomicRmw(op, ptr, value))
}

/// The old value of a compare-exchange.
pub fn cmpxchg(&mut self, block: usize, ptr: V, expected: V, new: V) -> V {
    let (i32t, i1) = (self.type_of(new), self.int(1));
    let pair = self.ty(TypeDef::Struct(None, vec![i32t, i1]));
    let r = self.push(block, pair, Op::CmpXchg(ptr, expected, new));
    self.extract(block, r, 0)
}
}
