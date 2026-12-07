use super::*;

#[test]
fn launched_mesh_orders_new_list_and_writers_once() {
    let mut state = State::default();
    assert!(state.mesh_arguments_need_barrier());
    state.buffers_written();
    state.synced(); // Cache invalidation alone does not order the GPU.
    assert!(state.mesh_arguments_need_barrier());
    assert!(!state.mesh_arguments_need_barrier());
    state.buffers_written();
    state.title_barrier(false); // Texture-only barrier.
    assert!(state.mesh_arguments_need_barrier());
    state.buffers_written();
    state.title_barrier(true);
    assert!(!state.mesh_arguments_need_barrier());
    state.drew(None, None); // Unknown graphics writer.
    assert!(state.mesh_arguments_need_barrier());
}

#[test]
fn threads_are_counted_in_the_programs_groups() {
    assert_eq!(dispatch_groups([8847, 1, 1], [64, 1, 1]), [139, 1, 1]);
    assert_eq!(dispatch_groups([74, 1, 1], [64, 1, 1]), [2, 1, 1]);
    assert_eq!(dispatch_groups([32, 1, 1], [32, 1, 1]), [1, 1, 1]);
    assert_eq!(dispatch_groups([0, 12, 9], [64, 4, 4]), [0, 3, 3]);
}
