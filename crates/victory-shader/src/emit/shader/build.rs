use super::*;

impl Shader {
pub fn new(pixel: bool) -> Self {
    let mut m = Module::default();
    let void = m.void();
    let i1 = m.int(1);
    let i8 = m.int(8);
    let i32 = m.int(32);
    let f32 = m.float();
    let i8p = m.ptr(i8);
    let handle = m.named_struct("dx.types.Handle", vec![i8p]);
    let props = m.named_struct("dx.types.ResourceProperties", vec![i32, i32]);
    let bind = m.named_struct("dx.types.ResBind", vec![i32, i32, i32, i8]);
    let cbuf_ret = m.named_struct("dx.types.CBufRet.i32", vec![i32, i32, i32, i32]);
    let res_ret = m.named_struct("dx.types.ResRet.f32", vec![f32, f32, f32, f32, i32]);
    let main_ty = m.func_ty(void, vec![]);
    m.ptr(main_ty);
    let main = m.function("main", main_ty, None, true);
    let entry = m.new_block();
    Shader {
        m,
        t: Types {
            void,
            i1,
            i32,
            f32,
            handle,
            props,
            bind,
            cbuf_ret,
            res_ret,
        },
        pixel,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh: None,
        geometry: None,
        user_data: 0,
        samplers: 0,
        cmp_samplers: 0,
        root_cbvs: Vec::new(),
        root_srvs: Vec::new(),
        root_uavs: Vec::new(),
        root_tlas: Vec::new(),
        flags: 0,
        nonuniform_handles: 0,
        threads: None,
        wave_size: None,
        lds_dwords: 0,
        title_lds_dwords: 0,
        lds: None,
        main,
        entry,
    }
}

pub fn annotate(&mut self, block: usize, h: V, props0: u32, props1: u32) -> V {
    let p = [self.m.i32(props0), self.m.i32(props1)];
    let p = self.m.aggregate(self.t.props, &p);
    self.op(
        block,
        "annotateHandle",
        Attr::ReadNone,
        self.t.handle,
        216,
        &[h, p],
    )
}

/// A descriptor heap handle, annotated with `props`; `nonuniform` when
/// the index may differ between lanes (`NonUniformResourceIndex`).
pub fn heap_handle(
    &mut self,
    block: usize,
    index: V,
    sampler: bool,
    nonuniform: bool,
    props: (u32, u32),
) -> V {
    self.heap_handle_at(block, index, sampler, nonuniform, props, false)
}

/// [`Shader::heap_handle`]; `bounded`: the index is inside the host's heap already
/// ([`raw_views`]).
pub fn heap_handle_at(
    &mut self,
    block: usize,
    index: V,
    sampler: bool,
    nonuniform: bool,
    props: (u32, u32),
    bounded: bool,
) -> V {
    // a view index past the host heap (`set_view_heap_limit`) reads its null slot instead
    // (the raw twins of buffer views lie past it: such an index comes bounded)
    let limit = if bounded { 0 } else { VIEW_LIMIT.load(std::sync::atomic::Ordering::Relaxed) };
    // (as `dx.op.binary` UMin: a compare and select emitted here made the bitcode invalid)
    let index = if !sampler && limit != 0 {
        let null = self.m.i32(limit);
        let i32t = self.t.i32;
        let v = self.op(block, "binary.i32", Attr::ReadNone, i32t, 40, &[index, null]);
        self.m.tag(v, super::super::bitcode::Tag::Clamp);
        if view_remap() {
            self.view_place(block, v)
        } else {
            v
        }
    } else if sampler {
        // A sampler heap has at most 2,048 samplers on any host: an
        // index past that (a number read from memory the host has not
        // got yet) stays inside the largest heap there is.
        // shortcut: not the bound heap's own count, which a title
        // heap smaller than 2,048 would need.
        let last = self.m.i32(2047);
        let i32t = self.t.i32;
        let v = self.op(block, "binary.i32", Attr::ReadNone, i32t, 40, &[index, last]);
        self.m.tag(v, super::super::bitcode::Tag::Clamp);
        v
    } else {
        index
    };
    self.flags |= if sampler {
        flags::SAMPLER_HEAP
    } else {
        flags::RESOURCE_HEAP
    };
    self.nonuniform_handles += u32::from(nonuniform);
    let (s, n) = (self.m.bool(sampler), self.m.bool(nonuniform));
    let h = self.op(
        block,
        "createHandleFromHeap",
        Attr::ReadNone,
        self.t.handle,
        218,
        &[index, s, n],
    );
    self.annotate(block, h, props.0, props.1)
}

/// The place in the host's heap of view index `index` (clamped already): dword
/// [`SLOT_STRIDES_COUNT`] + `index` of the host's table ([`set_view_remap`]).
pub(crate) fn view_place(&mut self, block: usize, index: V) -> V {
    let slot = if self.root_srvs.iter().any(|r| r.0 == SLOT_STRIDES) {
        SLOT_STRIDES
    } else {
        SLOT_TABLE_STRIDES
    };
    let h = self.root_srv_handle(slot);
    let two = self.m.i32(2);
    let byte = self.m.bin(block, Bin::Shl, index, two);
    let base = self.m.i32(SLOT_STRIDES_COUNT * 4);
    let byte = self.m.bin(block, Bin::Add, byte, base);
    let iu = self.m.undef(self.t.i32);
    let mask = self.m.i8(1);
    let align = self.m.i32(4);
    let r = self.op(block, "rawBufferLoad.f32", Attr::ReadOnly, self.t.res_ret, 139, &[h, byte, iu, mask, align]);
    let f = self.m.extract(block, r, 0);
    let i32t = self.t.i32;
    self.m.cast(block, Cast::Bitcast, f, i32t)
}

/// The user-data buffer's annotation carries its size, known only now.
pub(crate) fn fix_user_data_size(&mut self, size: u32) {
    let old = [self.m.i32(13), self.m.i32(u32::MAX)];
    let old = self.m.aggregate(self.t.props, &old);
    let new = [self.m.i32(13), self.m.i32(size)];
    let new = self.m.aggregate(self.t.props, &new);
    self.m.replace_const(old, new);
}

pub(crate) fn signature_md(&mut self, elements: Vec<SigElement>) -> Option<Md> {
    if elements.is_empty() {
        return None;
    }
    let mut list = Vec::new();
    for (id, e) in elements.iter().enumerate() {
        let c32 = |s: &mut Self, v: u32| {
            let c = s.m.i32(v);
            Some(s.m.md_value(c))
        };
        let c8 = |s: &mut Self, v: u8| {
            let c = s.m.i8(v);
            Some(s.m.md_value(c))
        };
        let idx = c32(self, e.index);
        let indices = Some(self.m.md_node(vec![idx]));
        let usage = if e.usage != 0 {
            let (tag, mask) = (c32(self, 3), c32(self, u32::from(e.usage)));
            Some(self.m.md_node(vec![tag, mask]))
        } else {
            None
        };
        let ops = vec![
            c32(self, id as u32),
            Some(self.m.md_str(&e.name)),
            c8(self, e.comp),
            c8(self, e.kind),
            indices,
            c8(self, e.interp),
            c32(self, 1),
            c8(self, e.cols),
            c32(self, e.row.unwrap_or(u32::MAX)),
            c8(self, if e.row.is_some() { e.col } else { u8::MAX }),
            usage,
        ];
        list.push(Some(self.m.md_node(ops)));
    }
    Some(self.m.md_node(list))
}
}
