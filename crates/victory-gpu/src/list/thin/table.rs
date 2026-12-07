use super::super::newer_slot;
use super::ops::{
    allocate_upload, barrier, barrier_groups, begin_query, blend_factor, clear_state, end_query, heaps, list_close,
    list_reset, list_reset_x, resolve_queries, scissors, set_pipeline, viewports,
};
use super::recording::{
    compute_constant, compute_table, compute_view, copy_buffer_region, copy_memory, copy_resource, copy_resource_x,
    depth_bounds, dispatch, dispatch_mesh, dispatch_mesh_x, dispatch_x, draw, draw_indexed, execute_indirect,
    graphics_constant, graphics_table, graphics_view, resolve, sample_mask, stencil_ref, sync, topology, wait_value,
    wait_value64, write32, write64,
};
use super::walk::{
    clear_dsv, clear_rtv, compute_constants, copy_texture_region, copy_texture_region_x, graphics_constants,
    index_buffer, targets, vertex_buffers,
};


/// The table of a list whose calls are written down: that of the others with
/// the methods that record replaced (slots as in [`super::super::METHODS`]).
pub(crate) const fn table(newer: bool) -> [*const (); 160] {
    let mut f = super::super::list_table(newer);
    let mut i = 0;
    while i < MINE.len() {
        let (slot, method) = MINE[i];
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    if newer {
        f[142] = sample_mask as *const ();
        f[146] = barrier_groups as *const ();
        f[148] = allocate_upload as *const ();
    }
    f
}

pub(crate) const MINE: [(usize, *const ()); 55] = [
    (9, list_close as *const ()),
    (10, list_reset as *const ()),
    (11, clear_state as *const ()),
    (12, draw as *const ()),
    (13, draw_indexed as *const ()),
    (14, dispatch as *const ()),
    (15, copy_buffer_region as *const ()),
    (16, copy_texture_region as *const ()),
    (17, copy_resource as *const ()),
    (19, resolve as *const ()),
    (20, topology as *const ()),
    (21, viewports as *const ()),
    (22, scissors as *const ()),
    (23, blend_factor as *const ()),
    (24, stencil_ref as *const ()),
    (25, set_pipeline as *const ()),
    (26, barrier as *const ()),
    (28, begin_query as *const ()),
    (29, end_query as *const ()),
    (30, resolve_queries as *const ()),
    (32, heaps as *const ()),
    (35, compute_table as *const ()),
    (36, graphics_table as *const ()),
    (37, compute_constant as *const ()),
    (38, graphics_constant as *const ()),
    (39, compute_constants as *const ()),
    (40, graphics_constants as *const ()),
    (41, compute_view as *const ()),
    (42, graphics_view as *const ()),
    (43, compute_view as *const ()),
    (44, graphics_view as *const ()),
    (45, compute_view as *const ()),
    (46, graphics_view as *const ()),
    (47, index_buffer as *const ()),
    (48, vertex_buffers as *const ()),
    (50, targets as *const ()),
    (51, clear_dsv as *const ()),
    (52, clear_rtv as *const ()),
    // These go through `external`, which writes them down in their order.
    (53, super::super::clear_uav_uint as *const ()),
    (54, super::super::clear_uav_float as *const ()),
    (59, execute_indirect as *const ()),
    (60, copy_memory as *const ()),
    (68, depth_bounds as *const ()),
    (69, write32 as *const ()),
    (70, write64 as *const ()),
    (71, wait_value as *const ()),
    (72, wait_value64 as *const ()),
    (78, dispatch_x as *const ()),
    (83, copy_texture_region_x as *const ()),
    (84, copy_resource_x as *const ()),
    (98, dispatch_mesh_x as *const ()),
    (127, dispatch_mesh as *const ()),
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, list_reset_x as *const ()),
];
