use super::*;

impl Shader {
/// The thread-group shared memory: `[lds_dwords x i32]` in address
/// space 3.
pub fn lds(&mut self) -> V {
    if let Some(g) = self.lds {
        return g;
    }
    let arr = self.m.array(self.lds_dwords, self.t.i32);
    let g = self.m.global("lds", arr, 3);
    self.lds = Some(g);
    g
}

/// Calls `dx.op.<name>` (class and overload) with `opcode` and `args`.
pub fn op(
    &mut self,
    block: usize,
    name: &str,
    attr: Attr,
    ret: Ty,
    opcode: u32,
    args: &[V],
) -> V {
    let mut params = vec![self.t.i32];
    params.extend(args.iter().map(|&a| self.m.type_of(a)));
    let fty = self.m.func_ty(ret, params);
    self.m.ptr(fty);
    let f = self
        .m
        .function(&format!("dx.op.{name}"), fty, Some(attr), false);
    let mut all = vec![self.m.i32(opcode)];
    all.extend(args);
    self.m.call(block, f, all)
}

/// The handle of the user-data constant buffer, made in the entry block.
pub fn user_data_handle(&mut self) -> V {
    let bind = [
        self.m.i32(0),
        self.m.i32(0),
        self.m.i32(USER_DATA_SPACE),
        self.m.i8(2), // CBV
    ];
    let bind = self.m.aggregate(self.t.bind, &bind);
    let block = self.entry;
    let (i, f) = (self.m.i32(0), self.m.bool(false));
    let h = self.op(
        block,
        "createHandleFromBinding",
        Attr::ReadNone,
        self.t.handle,
        217,
        &[bind, i, f],
    );
    // The size is known in `finish`, which fixes this placeholder.
    self.annotate(block, h, 13, u32::MAX)
}

/// The handle of the root CBV of root parameter `slot`, made in the
/// entry block.
pub fn root_cbv_handle(&mut self, slot: u8) -> V {
    if let Some(&(_, h)) = self.root_cbvs.iter().find(|r| r.0 == slot) {
        return h;
    }
    let r = self.m.i32(u32::from(slot));
    let bind = [r, r, self.m.i32(ROOT_CBV_SPACE), self.m.i8(2)];
    let bind = self.m.aggregate(self.t.bind, &bind);
    let f = self.m.bool(false);
    let block = self.entry;
    let h = self.op(
        block,
        "createHandleFromBinding",
        Attr::ReadNone,
        self.t.handle,
        217,
        &[bind, r, f],
    );
    let h = self.annotate(block, h, 13, 65536);
    self.root_cbvs.push((slot, h));
    h
}

/// The handle of the root SRV (a raw buffer) of root parameter `slot`.
pub fn root_srv_handle(&mut self, slot: u8) -> V {
    if let Some(&(_, h)) = self.root_srvs.iter().find(|r| r.0 == slot) {
        return h;
    }
    let r = self.m.i32(u32::from(slot));
    let bind = [r, r, self.m.i32(ROOT_CBV_SPACE), self.m.i8(0)];
    let bind = self.m.aggregate(self.t.bind, &bind);
    let f = self.m.bool(false);
    let block = self.entry;
    let h = self.op(
        block,
        "createHandleFromBinding",
        Attr::ReadNone,
        self.t.handle,
        217,
        &[bind, r, f],
    );
    let h = self.annotate(block, h, 11, 0);
    self.flags |= flags::RAW_BUFFERS;
    self.root_srvs.push((slot, h));
    h
}

/// The handle of a root `RaytracingAccelerationStructure` SRV at `t<slot>`
/// in [`ROOT_CBV_SPACE`], made in the entry block.
pub fn root_tlas_handle(&mut self, slot: u8) -> V {
    if let Some(&(_, h)) = self.root_tlas.iter().find(|r| r.0 == slot) {
        return h;
    }
    let r = self.m.i32(u32::from(slot));
    let bind = [r, r, self.m.i32(ROOT_CBV_SPACE), self.m.i8(0)];
    let bind = self.m.aggregate(self.t.bind, &bind);
    let f = self.m.bool(false);
    let block = self.entry;
    let h = self.op(
        block,
        "createHandleFromBinding",
        Attr::ReadNone,
        self.t.handle,
        217,
        &[bind, r, f],
    );
    // DXIL ResourceKind::RTAccelerationStructure = 16, props1 = 0.
    let h = self.annotate(block, h, 16, 0);
    self.root_tlas.push((slot, h));
    h
}

/// The handle of the root UAV (a raw buffer) of root parameter `slot`:
/// `u<slot>` in [`ROOT_CBV_SPACE`].
pub fn root_uav_handle(&mut self, slot: u8) -> V {
    if let Some(&(_, h)) = self.root_uavs.iter().find(|r| r.0 == slot) {
        return h;
    }
    let r = self.m.i32(u32::from(slot));
    let bind = [r, r, self.m.i32(ROOT_CBV_SPACE), self.m.i8(1)];
    let bind = self.m.aggregate(self.t.bind, &bind);
    let f = self.m.bool(false);
    let block = self.entry;
    let h = self.op(
        block,
        "createHandleFromBinding",
        Attr::ReadNone,
        self.t.handle,
        217,
        &[bind, r, f],
    );
    let h = self.annotate(block, h, 11 | 0x1000, 0);
    self.flags |= flags::RAW_BUFFERS;
    self.root_uavs.push((slot, h));
    h
}

/// The handle of immediate sampler `n` (a comparison sampler when its
/// bit in `cmp_samplers` is set).
pub fn sampler_handle(&mut self, block: usize, n: u32) -> V {
    let bind = [
        self.m.i32(n),
        self.m.i32(n),
        self.m.i32(SAMPLER_SPACE),
        self.m.i8(3), // sampler
    ];
    let bind = self.m.aggregate(self.t.bind, &bind);
    let (i, f) = (self.m.i32(n), self.m.bool(false));
    let h = self.op(
        block,
        "createHandleFromBinding",
        Attr::ReadNone,
        self.t.handle,
        217,
        &[bind, i, f],
    );
    let cmp = if self.cmp_samplers >> n & 1 != 0 {
        0x8000
    } else {
        0
    };
    self.annotate(block, h, 14 | cmp, 0)
}
}
