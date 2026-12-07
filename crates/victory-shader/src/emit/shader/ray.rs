use super::*;

impl Shader {
/// Allocates a DXR 1.1 `RayQuery` handle (`dx.op.allocateRayQuery`).
pub fn allocate_ray_query(&mut self, block: usize, const_ray_flags: u32) -> V {
    self.flags |= flags::RAYTRACING_TIER_1_1;
    let f = self.m.i32(const_ray_flags);
    let i32t = self.t.i32;
    self.op(block, "allocateRayQuery", Attr::NoUnwind, i32t, rq_op::ALLOCATE, &[f])
}

/// Starts an inline ray traversal (`dx.op.rayQuery_TraceRayInline`).
#[allow(clippy::too_many_arguments)]
pub fn ray_query_trace_inline(
    &mut self,
    block: usize,
    rq: V,
    tlas: V,
    ray_flags: V,
    instance_mask: V,
    origin: [V; 3],
    tmin: V,
    dir: [V; 3],
    tmax: V,
) {
    self.flags |= flags::RAYTRACING_TIER_1_1;
    let void = self.t.void;
    self.op(
        block,
        "rayQuery_TraceRayInline",
        Attr::NoUnwind,
        void,
        rq_op::TRACE_INLINE,
        &[
            rq,
            tlas,
            ray_flags,
            instance_mask,
            origin[0],
            origin[1],
            origin[2],
            tmin,
            dir[0],
            dir[1],
            dir[2],
            tmax,
        ],
    );
}

/// Advances an inline ray query (`dx.op.rayQuery_Proceed.i1`); returns `i1`.
pub fn ray_query_proceed(&mut self, block: usize, rq: V) -> V {
    self.flags |= flags::RAYTRACING_TIER_1_1;
    let i1t = self.t.i1;
    self.op(block, "rayQuery_Proceed.i1", Attr::NoUnwind, i1t, rq_op::PROCEED, &[rq])
}

/// Aborts traversal (`dx.op.rayQuery_Abort`).
pub fn ray_query_abort(&mut self, block: usize, rq: V) {
    self.flags |= flags::RAYTRACING_TIER_1_1;
    let void = self.t.void;
    self.op(block, "rayQuery_Abort", Attr::NoUnwind, void, rq_op::ABORT, &[rq]);
}

/// Commits the current non-opaque triangle candidate (`dx.op.rayQuery_CommitNonOpaqueTriangleHit`).
pub fn ray_query_commit_non_opaque(&mut self, block: usize, rq: V) {
    self.flags |= flags::RAYTRACING_TIER_1_1;
    let void = self.t.void;
    self.op(
        block,
        "rayQuery_CommitNonOpaqueTriangleHit",
        Attr::NoUnwind,
        void,
        rq_op::COMMIT_NON_OPAQUE_TRIANGLE,
        &[rq],
    );
}

/// Scalar `i32` state getter (`dx.op.rayQuery_StateScalar.i32`).
pub fn ray_query_state_i32(&mut self, block: usize, rq: V, opcode: u32) -> V {
    self.flags |= flags::RAYTRACING_TIER_1_1;
    let i32t = self.t.i32;
    self.op(block, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, opcode, &[rq])
}

/// Scalar `i1` state getter (`dx.op.rayQuery_StateScalar.i1`).
pub fn ray_query_state_i1(&mut self, block: usize, rq: V, opcode: u32) -> V {
    self.flags |= flags::RAYTRACING_TIER_1_1;
    let i1t = self.t.i1;
    self.op(block, "rayQuery_StateScalar.i1", Attr::ReadOnly, i1t, opcode, &[rq])
}

/// Scalar `f32` state getter (`dx.op.rayQuery_StateScalar.f32`).
pub fn ray_query_state_f32(&mut self, block: usize, rq: V, opcode: u32) -> V {
    self.flags |= flags::RAYTRACING_TIER_1_1;
    let f32t = self.t.f32;
    self.op(block, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, opcode, &[rq])
}

/// Vector `f32` component state getter (`dx.op.rayQuery_StateVector.f32`).
pub fn ray_query_state_vec_f32(&mut self, block: usize, rq: V, opcode: u32, comp: u8) -> V {
    self.flags |= flags::RAYTRACING_TIER_1_1;
    let f32t = self.t.f32;
    let c = self.m.i8(comp);
    self.op(block, "rayQuery_StateVector.f32", Attr::ReadOnly, f32t, opcode, &[rq, c])
}

/// Matrix `f32` (3x4) element state getter (`dx.op.rayQuery_StateMatrix.f32`).
pub fn ray_query_state_matrix_f32(
    &mut self,
    block: usize,
    rq: V,
    opcode: u32,
    row: u8,
    col: u8,
) -> V {
    self.flags |= flags::RAYTRACING_TIER_1_1;
    let f32t = self.t.f32;
    let r = self.m.i32(u32::from(row));
    let c = self.m.i8(col);
    self.op(block, "rayQuery_StateMatrix.f32", Attr::ReadOnly, f32t, opcode, &[rq, r, c])
}
}
