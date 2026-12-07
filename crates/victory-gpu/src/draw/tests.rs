use super::{SharedTables, staging_budget_per_frame};

#[test]
fn shared_tables_go_back_with_the_last_list() {
    let mut shared = SharedTables::default();
    let (a, b) = ((1, (0x1000, 4, 9)), (1, (0x2000, 4, 9)));
    assert_eq!(shared.found(5, a, 7), None);
    shared.added(5, a, 7, 100, 4);
    // Same records at another table, another title heap or another host
    // heap: not the same table.
    assert_eq!(shared.found(5, b, 7), None);
    assert_eq!(shared.found(5, (2, a.1), 7), None);
    assert_eq!(shared.found(5, a, 8), None);
    assert_eq!(shared.found(5, a, 7), Some(100));
    assert_eq!(shared.found(5, a, 7), Some(100));
    assert_eq!(shared.dropped(1, 7, 100, false), None);
    assert_eq!(shared.dropped(1, 7, 100, false), None);
    // The next frame makes its own; the last list still using the old
    // run gives it back.
    assert_eq!(shared.found(6, a, 7), None);
    assert_eq!(shared.dropped(1, 7, 100, false), Some(4));
    assert_eq!(shared.dropped(1, 7, 100, false), None);
    // Two lists that made the same table at once: each run goes back
    // with its own list, and the one found later is the last made.
    shared.added(6, a, 7, 200, 4);
    shared.added(6, a, 7, 300, 4);
    assert_eq!(shared.found(6, a, 7), Some(300));
    assert_eq!(shared.dropped(1, 7, 200, false), Some(4));
    assert_eq!(shared.found(6, a, 7), Some(300));
    assert_eq!(shared.dropped(1, 7, 300, false), None);
    assert_eq!(shared.dropped(1, 7, 300, false), None);
    assert_eq!(shared.dropped(1, 7, 300, false), Some(4));
    assert_eq!(shared.found(6, a, 7), None);
    assert!(shared.gone.is_empty());
}

#[test]
fn same_records_at_another_table_are_found_until_their_run_goes() {
    let mut shared = SharedTables::default();
    let (a, b) = ((1, (0x1000, 4, 9)), (1, (0x2000, 4, 9)));
    assert_eq!(shared.found_same(5, 1, 7, 4, 9), None);
    shared.added(5, a, 7, 100, 4);
    // Another table of the same records, not another heap, host heap,
    // count or contents.
    assert_eq!(shared.found(5, b, 7), None);
    assert_eq!(shared.found_same(5, 1, 7, 4, 9), Some(100));
    assert_eq!(shared.found_same(5, 2, 7, 4, 9), None);
    assert_eq!(shared.found_same(5, 1, 8, 4, 9), None);
    assert_eq!(shared.found_same(5, 1, 7, 8, 9), None);
    assert_eq!(shared.found_same(5, 1, 7, 4, 7), None);
    // Parked, it is used again; once it goes back, it is not found.
    assert_eq!(shared.dropped(1, 7, 100, true), None);
    assert_eq!(shared.dropped(1, 7, 100, true), None);
    assert_eq!(shared.parked, 1);
    assert_eq!(shared.found_same(5, 1, 7, 4, 9), Some(100));
    assert_eq!(shared.parked, 0);
    assert_eq!(shared.dropped(1, 7, 100, false), Some(4));
    assert_eq!(shared.found_same(5, 1, 7, 4, 9), None);
    // The last made of the same records is the one found; a parked
    // run unparked for room is not.
    shared.added(5, a, 7, 200, 4);
    shared.added(5, b, 7, 300, 4);
    assert_eq!(shared.found_same(5, 1, 7, 4, 9), Some(300));
    assert_eq!(shared.dropped(1, 7, 300, true), None);
    assert_eq!(shared.dropped(1, 7, 300, true), None);
    assert!(shared.unparked(Some((1, 7))));
    assert_eq!(shared.found_same(5, 1, 7, 4, 9), None);
    // Nor one of a frame gone by.
    assert_eq!(shared.found_same(6, 1, 7, 4, 9), None);
    assert_eq!(shared.dropped(1, 7, 200, true), Some(4));
}

#[test]
fn parked_tables_wait_for_the_next_list_or_frame() {
    let mut shared = SharedTables::default();
    let (a, b) = ((1, (0x1000, 4, 9)), (1, (0x2000, 8, 9)));
    shared.added(5, a, 7, 100, 4);
    shared.added(5, b, 7, 200, 8);
    // The list that made them has run: they stay for a later list.
    assert_eq!(shared.dropped(1, 7, 100, true), None);
    assert_eq!(shared.dropped(1, 7, 200, true), None);
    assert_eq!(shared.parked, 2);
    assert_eq!(shared.found(5, a, 7), Some(100));
    assert_eq!(shared.parked, 1);
    assert_eq!(shared.found(5, a, 7), Some(100));
    assert_eq!(shared.dropped(1, 7, 100, true), None);
    assert_eq!(shared.dropped(1, 7, 100, true), None);
    // No room in another title heap or host heap leaves them; in theirs
    // they go.
    assert!(!shared.unparked(Some((2, 7))));
    assert!(!shared.unparked(Some((1, 8))));
    assert!(shared.unparked(Some((1, 7))));
    assert_eq!(shared.parked, 0);
    shared.gone.sort_unstable();
    assert_eq!(std::mem::take(&mut shared.gone), [(1, 7, 100, 4), (1, 7, 200, 8)]);
    assert_eq!(shared.found(5, a, 7), None);
    // A run parked at the end of a frame goes back with the next.
    shared.added(5, a, 7, 300, 4);
    assert_eq!(shared.dropped(1, 7, 300, true), None);
    assert_eq!(shared.found(6, a, 7), None);
    assert_eq!(shared.gone, [(1, 7, 300, 4)]);
    assert_eq!(shared.parked, 0);
    // Of a frame gone by, nothing is parked.
    shared.gone.clear();
    shared.added(6, a, 7, 400, 4);
    assert_eq!(shared.found(7, b, 7), None);
    assert_eq!(shared.dropped(1, 7, 400, true), Some(4));
    assert_eq!(shared.parked, 0);
}

#[test]
fn direct_mesh_grid_limits() {
    use super::direct_mesh_grid;
    assert_eq!(direct_mesh_grid([2047, 2049, 1]), Some(([2047, 2049, 1], 4_194_303)));
    assert_eq!(direct_mesh_grid([2048, 2048, 1]), None);
    assert_eq!(direct_mesh_grid([u32::MAX; 3]), None);
    assert_eq!(direct_mesh_grid([65_536, 1, 1]), Some(([65_535, 1, 1], 65_535)));
    assert_eq!(direct_mesh_grid([4, 0, 2]), Some(([4, 0, 2], 0)));
    assert_eq!(direct_mesh_grid([4, 3, 0]), Some(([4, 3, 0], 0)));
}

#[test]
fn view_address_snapshot_resolves_each_descriptor_once() {
    use super::{RootType, USER_VIEW_ADDRESS, UserData, snapshot_view_addresses};
    let word = |index, slot, dword, kind| UserData { index, slot, dword, root: RootType::Other(kind) };
    let data = [
        word(0, 1, 4, USER_VIEW_ADDRESS + 1),
        word(1, 1, 8, USER_VIEW_ADDRESS),
        word(2, 1, 4, USER_VIEW_ADDRESS),
        word(3, 2, 4, USER_VIEW_ADDRESS + 1),
        word(4, 3, 4, USER_VIEW_ADDRESS + 4),
    ];
    let mut seen = Vec::new();
    let addresses = snapshot_view_addresses(&data, |slot, dword| {
        seen.push((slot, dword));
        (seen.len() as u64) << 32 | u64::from(dword)
    });
    assert_eq!(seen, [(1, 4), (1, 8), (2, 4)]);
    assert_eq!(&*addresses, &[(seen[0], 0x1_0000_0004), (seen[1], 0x2_0000_0008), (seen[2], 0x3_0000_0004)]);
}

#[test]
fn a_frames_pass_runs_share_the_texspk_cap() {
    use super::pass_span_left;
    use std::time::Duration;
    let ms = Duration::from_millis;
    // The first run of a frame: the run's own time, or the cap if less.
    assert_eq!(pass_span_left(ms(16), 8, 0), ms(8));
    assert_eq!(pass_span_left(ms(4), 8, 0), ms(4));
    // Later runs: what the frame has left.
    assert_eq!(pass_span_left(ms(16), 8, 5_000_000), ms(3));
    // Spent: nothing (the run stops at its first slot).
    assert_eq!(pass_span_left(ms(16), 8, 9_000_000), Duration::ZERO);
}

#[test]
fn texspk_cap_scales_with_vram_and_catchup() {
    use super::texspk_cap_ms;
    const GIB: u64 = 1 << 30;
    // 12 GiB baseline keeps 8 ms when calm and scales to 24 ms on catchup.
    assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, false), 8);
    assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, true), 24);
    // >12 GiB (e.g. 16 GiB RTX 5080) with room doubles calm cap to 16 ms, 24 ms on catchup.
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, false), 16);
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, true), 24);
    // Full card or host-RAM pressure never expands the cap.
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), false, false, true), 8);
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, true, true), 8);
    // Clamped at 1000 ms.
    assert_eq!(texspk_cap_ms(600, Some(16 * GIB), true, false, true), 1000);
}

#[test]
fn staging_budget_scales_with_vram_budget() {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    assert_eq!(staging_budget_per_frame(None), 192 * MIB);
    assert_eq!(staging_budget_per_frame(Some(4 * GIB)), 96 * MIB);
    assert_eq!(staging_budget_per_frame(Some(6 * GIB)), 96 * MIB);
    assert_eq!(staging_budget_per_frame(Some(8 * GIB)), 192 * MIB);
    assert_eq!(staging_budget_per_frame(Some(12 * GIB)), 192 * MIB);
    assert_eq!(staging_budget_per_frame(Some(13 * GIB)), 256 * MIB);
    assert_eq!(staging_budget_per_frame(Some(14 * GIB)), 256 * MIB);
    assert_eq!(staging_budget_per_frame(Some(16 * GIB)), 256 * MIB);
    assert_eq!(staging_budget_per_frame(Some(20 * GIB)), 384 * MIB);
    assert_eq!(staging_budget_per_frame(Some(24 * GIB)), 384 * MIB);
    assert_eq!(staging_budget_per_frame(Some(32 * GIB)), 384 * MIB);
}

/// The bake's decoration records: the range at byte 0x78 of its
/// constants, only a plausible one.
#[test]
fn a_bakes_record_range_is_read_at_0x78() {
    use super::bake_record_range;
    let mut constants = vec![0u32; 0x80 / 4];
    assert_eq!(bake_record_range(&constants), None);
    constants[0x78 / 4] = 3;
    constants[0x7c / 4] = 7;
    assert_eq!(bake_record_range(&constants), Some((3, 7)));
    // Empty, reversed, implausibly long, or not there.
    constants[0x7c / 4] = 3;
    assert_eq!(bake_record_range(&constants), None);
    constants[0x7c / 4] = 2;
    assert_eq!(bake_record_range(&constants), None);
    constants[0x7c / 4] = 3 + 257;
    assert_eq!(bake_record_range(&constants), None);
    constants[0x7c / 4] = 3 + 256;
    assert_eq!(bake_record_range(&constants), Some((3, 259)));
    assert_eq!(bake_record_range(&constants[..0x78 / 4 + 1]), None);
}

/// Slot numbers among a bake's words: each once in the order they come,
/// not 0, only those that hold a texture view, at most 1,024.
#[test]
fn bake_candidates_are_texture_slots_once() {
    use super::bake_candidates;
    let words = vec![12, 0, 9, 12, 0x3f80_0000, 5, 9, 7];
    assert_eq!(bake_candidates(words, |w| w < 1000 && w != 7), vec![12, 9, 5]);
    let many: Vec<u32> = (1..3000).rev().collect();
    let got = bake_candidates(many, |_| true);
    assert_eq!(got.len(), 1024);
    assert_eq!(got.first(), Some(&2999));
    assert!(bake_candidates(vec![0, 0], |_| true).is_empty());
}

/// `OMSetRenderTargets` records references to the bound render-target and
/// depth-stencil host textures straight onto the command list. Even when no
/// draw runs with them (dropped draws or later target switches) and the
/// title releases the resources before submission, the list must keep both
/// host textures alive until `reset` releases them cleanly.
#[test]
fn render_and_depth_targets_stay_alive_until_list_reset() {
    use super::State;
    use crate::object::{S_OK, This};
    use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
    use windows::core::Interface;

    type Release = extern "system" fn(This) -> u32;
    let Some(host) = crate::host::host() else {
        return; // no host GPU here
    };
    let _ = host.log_messages();

    let null = std::ptr::null();
    let res_iid = crate::object::guid(
        0x696442be,
        0xa72e,
        0x4059,
        [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
    );
    let make_target = |format: u32, flags: u32| -> This {
        let heap_props: [u32; 5] = [1, 0, 0, 0, 0];
        let desc: [u32; 14] = [
            3,
            0,
            0,
            0,
            16,
            0,
            16,
            1 | (1 << 16),
            format,
            1,
            0,
            0,
            flags,
            0,
        ];
        let mut out = null;
        assert_eq!(
            crate::resource::create_committed(
                null,
                heap_props.as_ptr().cast(),
                0,
                desc.as_ptr().cast(),
                0,
                null.cast(),
                &res_iid,
                &mut out,
            ),
            S_OK
        );
        out
    };
    let release = |o: This| crate::object::slot::<Release>(o, 0x10)(o);
    let com_refs = |r: &ID3D12Resource| -> u32 {
        // SAFETY: `r` is a live COM object; one reference is added and released.
        unsafe {
            let raw = r.as_raw();
            let unknown = &*(raw as *const *const windows::core::IUnknown_Vtbl);
            ((**unknown).AddRef)(raw);
            ((**unknown).Release)(raw)
        }
    };

    let mut rtv_slot = [0u64; 16];
    let mut dsv_slot = [0u64; 16];
    let rtv = rtv_slot.as_mut_ptr() as u64;
    let dsv = dsv_slot.as_mut_ptr() as u64;

    // Part 1: bind RTV + DSV, switch away, release both title resources
    // with no probe held, close, and submit — D3D12 debug layer flags a
    // deleted resource on `Close` if the command list did not retain them.
    let rt1 = make_target(28, 1); // DXGI_FORMAT_R8G8B8A8_UNORM, ALLOW_RENDER_TARGET
    let ds1 = make_target(40, 2); // DXGI_FORMAT_D32_FLOAT, ALLOW_DEPTH_STENCIL
    crate::descriptor::create_rtv(null, rt1, std::ptr::null(), rtv);
    crate::descriptor::create_dsv(null, ds1, std::ptr::null(), dsv);
    let list = host.new_list().unwrap();
    let mut state = State::default();
    state.set_targets(&list, &[rtv], dsv);
    state.set_targets(&list, &[], 0);
    assert_eq!(release(rt1), 0);
    assert_eq!(release(ds1), 0);
    list.close();
    assert_eq!(
        host.log_messages(),
        None,
        "releasing bound render/depth targets before submission must not trigger D3D12 errors"
    );
    host.execute(&[&list]);
    assert_eq!(
        host.log_messages(),
        None,
        "submitting a list whose bound render/depth targets were released must stay valid"
    );
    list.reset();

    // Part 2: verify exact COM reference retention on the list across
    // target switch + submission and clean release on `HostList::reset`.
    let rt2 = make_target(28, 1);
    let ds2 = make_target(40, 2);
    crate::descriptor::create_rtv(null, rt2, std::ptr::null(), rtv);
    crate::descriptor::create_dsv(null, ds2, std::ptr::null(), dsv);
    let probe_rt = crate::resource::host_resource(rt2).cloned().expect("host RT");
    let probe_ds = crate::resource::host_resource(ds2).cloned().expect("host DS");
    let rt_base = com_refs(&probe_rt);
    let ds_base = com_refs(&probe_ds);
    state.reset(null);
    state.set_targets(&list, &[rtv], dsv);
    state.set_targets(&list, &[], 0);
    assert_eq!(
        com_refs(&probe_rt),
        rt_base + 1,
        "command list must keep bound render target alive after switching targets"
    );
    assert_eq!(
        com_refs(&probe_ds),
        ds_base + 1,
        "command list must keep bound depth target alive after switching targets"
    );
    assert_eq!(release(rt2), 0);
    assert_eq!(release(ds2), 0);
    list.close();
    host.execute(&[&list]);
    assert_eq!(host.log_messages(), None);
    let rt_before_reset = com_refs(&probe_rt);
    let ds_before_reset = com_refs(&probe_ds);
    assert!(rt_before_reset > 1);
    assert!(ds_before_reset > 1);
    list.reset();
    assert_eq!(
        com_refs(&probe_rt),
        rt_before_reset - 1,
        "list reset must release its reference to the bound render target"
    );
    assert_eq!(
        com_refs(&probe_ds),
        ds_before_reset - 1,
        "list reset must release its reference to the bound depth target"
    );
    drop((probe_rt, probe_ds));
}

#[test]
fn rectangle_vertex_bounds_widens_first_plus_count() {
    use super::{VertexView, rectangle_vertex_bounds};
    let view = VertexView {
        address: 0x1000_0000,
        size: 96,
        stride: 16,
    };
    assert_eq!(rectangle_vertex_bounds(view, 3, 1), Some((0x1000_0010, 48, 96)));
    assert_eq!(rectangle_vertex_bounds(view, 3, u32::MAX - 2), None);
    assert_eq!(rectangle_vertex_bounds(view, u32::MAX, 1), None);
    let wrap_addr = VertexView {
        address: u64::MAX - 16,
        ..view
    };
    assert_eq!(rectangle_vertex_bounds(wrap_addr, 3, 2), None);
    assert_eq!(rectangle_vertex_bounds(wrap_addr, 3, 0), None);
    let wide = VertexView {
        size: u32::MAX,
        stride: 0x4000_0000,
        ..view
    };
    assert_eq!(rectangle_vertex_bounds(wide, 3, 0), None);
}

#[cfg(windows)]
fn test_title_list(kind: u32, pipeline: crate::object::This) -> (crate::object::This, crate::object::This) {
    use crate::object::{IUNKNOWN, S_OK};
    let null = std::ptr::null();
    let mut allocator = null;
    assert_eq!(
        crate::list::create_allocator(null, kind, &IUNKNOWN, &mut allocator),
        S_OK
    );
    let mut list = null;
    assert_eq!(
        crate::list::create_list(null, 0, kind, allocator, pipeline, &IUNKNOWN, &mut list),
        S_OK
    );
    (list, allocator)
}

#[cfg(windows)]
fn test_release(object: crate::object::This) {
    use crate::object::{This, slot};
    assert_eq!(slot::<extern "system" fn(This) -> u32>(object, 0x10)(object), 0);
}

/// A Wave32 compute shader that stores a literal to the buffer UAV at table slot 0.
#[cfg(windows)]
fn test_store_pipeline(value: u32) -> crate::object::This {
    use crate::object::{IUNKNOWN, S_OK, This};
    let code = [
        0xBE85_0380, // s_mov_b32 s5, 0
        0xF408_0202, 0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0x7E00_02FF, value, // v_mov_b32 v0, literal
        0xE070_0000, 0x8002_0000, // buffer_store_dword v0, off, s[8:11], 0
        0xBF81_0000, // s_endpgm
    ];
    let packet = [0u32, 0, 0, 0x0001_0001, 0x0010_0001, 0, 5 << 1];
    let meta = [
        0x403, 36, code.len() as u32, 0, 0, 0x0001_0440,
        // Resource record: a 4-dword UAV in the table passed in s4.
        0x41, 0x0303, 0, 0, 1, 0x0404, u32::MAX, 0,
    ];
    let code_offset = 64 + size_of_val(&packet) as u32;
    let meta_offset = code_offset + size_of_val(&code) as u32;
    let directory = [
        u32::from_le_bytes(*b"FSPX"), 1, 3, meta_offset + size_of_val(&meta) as u32,
        0, 64, size_of_val(&packet) as u32, 0,
        6, code_offset, size_of_val(&code) as u32, 0,
        7, meta_offset, size_of_val(&meta) as u32, 0,
    ];
    let part_size = directory[3];
    let header = [
        u32::from_le_bytes(*b"DXBC"), 0, 0, 0, 0, 1, 44 + part_size, 1, 36,
        u32::from_le_bytes(*b"ACCC"), part_size,
    ];
    let bytes: Vec<_> = header
        .into_iter()
        .chain(directory)
        .chain(packet)
        .chain(code)
        .chain(meta)
        .flat_map(u32::to_le_bytes)
        .collect();
    #[repr(C)]
    struct ComputeDesc {
        root: This,
        code: *const u8,
        size: usize,
    }
    let null = std::ptr::null();
    let desc = ComputeDesc {
        root: null,
        code: bytes.as_ptr(),
        size: bytes.len(),
    };
    let mut pipeline = null;
    assert_eq!(
        crate::pipeline::create_compute(
            null,
            std::ptr::from_ref(&desc).cast(),
            &IUNKNOWN,
            &mut pipeline
        ),
        S_OK
    );
    let started = std::time::Instant::now();
    while crate::pipeline::host_pipeline(pipeline).is_none() {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the host did not make the compute pipeline"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    pipeline
}

#[cfg(windows)]
#[test]
fn clear_state_switches_compute_pipeline_without_losing_recorded_work() {
    use crate::object::{HRESULT, IUNKNOWN, S_OK, This, slot};
    let Some(host) = crate::host::host() else {
        return; // no host GPU here
    };
    let _ = host.log_messages();
    let expected = [0x1357_9bdfu32, 0x2468_ace0];
    let [a, b] = expected.map(test_store_pipeline);
    let (list, allocator) = test_title_list(2, a);

    let heap_desc: [u32; 8] = [0, 64, 1, 1, 0, 0, 0, 0];
    let mut heap = std::ptr::null();
    assert_eq!(
        crate::descriptor::create_heap(std::ptr::null(), heap_desc.as_ptr().cast(), &IUNKNOWN, &mut heap),
        S_OK
    );
    let start = crate::descriptor::heap(heap).start;
    let handles = [start, start + 32];
    let buffers = [crate::resource::test_buffer(64), crate::resource::test_buffer(64)];
    let ptrs = buffers.map(|buf| {
        let (ptr, _) = crate::resource::buffer_bytes(buf).expect("test buffer bytes");
        // SAFETY: 64 bytes of committed test buffer memory.
        unsafe { ptr.write_bytes(0, 64) };
        ptr
    });
    let uav = [39u32, 1, 0, 0, 1, 0, 0, 0, 1, 0];
    let heaps = slot::<extern "system" fn(This, u32, *const This)>(list, 0x100);
    let table = slot::<extern "system" fn(This, u32, u64)>(list, 0x118);
    let dispatch = slot::<extern "system" fn(This, u32, u32, u32)>(list, 0x70);
    let record = |buffer, handle| {
        let null = std::ptr::null();
        crate::descriptor::create_uav(null, buffer, null, &uav, handle);
        heaps(list, 1, &heap);
        table(list, 0, handle);
        dispatch(list, 1, 1, 1);
    };
    record(buffers[0], handles[0]);
    slot::<extern "system" fn(This, This)>(list, 0x58)(list, b);
    record(buffers[1], handles[1]);
    assert_eq!(slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list), S_OK);
    test_release(a);
    test_release(b);
    host.execute(&[crate::list::host_list(list).expect("host list")]);
    assert_eq!(host.log_messages(), None);

    // SAFETY: both test buffers are mapped and the GPU has finished.
    let results = ptrs.map(|ptr| unsafe { ptr.cast::<u32>().read_volatile() });
    assert_eq!(results, expected);
    for object in [list, allocator, heap, buffers[0], buffers[1]] {
        test_release(object);
    }
}

#[cfg(windows)]
#[test]
fn clear_state_clears_graphics_bindings_retains_allocations_and_ignores_closed() {
    use super::FreshTable;
    use crate::object::{HRESULT, S_OK, This, slot};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

    let Some(host) = crate::host::host() else {
        return; // no host GPU here
    };
    let _ = host.log_messages();
    let null = std::ptr::null();
    let (list, allocator) = test_title_list(0, null);
    crate::list::with_state(list, |host_list, state| {
        state.pipeline = 1;
        state.set_sample_mask(0x3);
        state.heaps = [0x100, 0x200];
        state.set_constants(false, 0, &[5], 0);
        state.set_view(true, 0, 7);
        state.vertex[0].address = 8;
        state.index.address = 16;
        state.targets.push(1);
        state.depth = 1;
        state.depth_state = 0x10;
        state.targets_synced = true;
        state.last_depth_state = 0x10;
        state.set_topology(host_list, 4);
        state.set_viewports(
            host_list,
            &[D3D12_VIEWPORT {
                Width: 1.0,
                Height: 1.0,
                MaxDepth: 1.0,
                ..Default::default()
            }],
        );
        state.set_scissors(
            host_list,
            &[RECT { right: 1, bottom: 1, ..Default::default() }],
        );
        state.set_blend_factor(host_list, Some(&[0.5; 4]));
        state.set_stencil_ref(host_list, 1);
        state.set_depth_bounds(host_list, 0.25, 0.75);
        state.host_pipeline = 1;
        state.host_roots = [1; 2];
        state.host_heaps = [1; 2];
        state.host_heaps_set = true;
        state.fresh_tables.insert(
            (1, 2, 3),
            FreshTable {
                first: 4,
                epoch: 5,
                ready: Vec::new(),
            },
        );
        state.root_views.insert((0x1000, 1), (2, 3, 4, 5));
    });

    let clear = slot::<extern "system" fn(This, This)>(list, 0x58);
    clear(list, null);
    crate::list::with_state(list, |_, state| {
        assert_eq!(state.pipeline, 0);
        assert_eq!(state.sample_mask, None);
        assert_eq!(state.heaps, [0; 2]);
        assert!(state.graphics.is_empty() && state.compute.is_empty());
        assert!(state.vertex.iter().all(|v| v.address == 0));
        assert_eq!(state.index.address, 0);
        assert!(state.targets.is_empty());
        assert_eq!(state.depth, 0);
        assert_eq!(state.depth_state, 0);
        assert!(!state.targets_synced);
        assert_eq!(state.last_depth_state, 0);
        assert_eq!(state.topology, 0);
        assert!(!state.topology_set);
        assert!(state.host_targets.is_none());
        assert!(state.target_bounds.is_none());
        assert!(state.viewports.is_empty());
        assert!(state.scissors.is_empty() && state.host_scissors.is_empty());
        assert_eq!(state.blend, None);
        assert_eq!(state.stencil, None);
        assert_eq!(state.depth_bounds, None);
        assert_eq!(state.host_pipeline, 0);
        assert_eq!(state.host_roots, [0; 2]);
        assert_eq!(state.host_heaps, [0; 2]);
        assert!(!state.host_heaps_set);
        assert_eq!(state.fresh_tables.get(&(1, 2, 3)).map(|t| t.first), Some(4));
        assert_eq!(state.root_views.get(&(0x1000, 1)), Some(&(2, 3, 4, 5)));
    });

    // Calling ClearState after Close must be ignored cleanly.
    let pso = test_store_pipeline(0x1111_2222);
    assert_eq!(slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list), S_OK);
    clear(list, pso);
    crate::list::with_state(list, |_, state| {
        assert_eq!(state.pipeline, 0);
    });
    assert_eq!(host.log_messages(), None);

    // Reset re-opens the list so ClearState applies again.
    assert_eq!(
        slot::<extern "system" fn(This, This, This) -> HRESULT>(list, 0x50)(list, allocator, null),
        S_OK
    );
    clear(list, pso);
    crate::list::with_state(list, |_, state| {
        assert_eq!(state.pipeline, pso as usize);
    });
    assert_eq!(slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list), S_OK);
    assert_eq!(host.log_messages(), None);

    test_release(pso);
    test_release(list);
    test_release(allocator);
}
