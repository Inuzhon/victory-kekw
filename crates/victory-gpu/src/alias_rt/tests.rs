use super::*;

const RTV: u32 = 0x4;
const UAV: u32 = 0x8;
const SRV: u32 = 0x80;
const COPY_SRC: u32 = 0x800;

#[test]
fn overflow_slots_recycle_released_tiles_without_growing_chunks() {
    let mut slots = OverflowSlots::new();
    let mut batch = Vec::new();
    for _ in 0..8 {
        if let Some(reused) = slots.pop_free() {
            batch.push(reused);
        } else {
            if slots.needs_chunk() {
                slots.push_chunk();
            }
            batch.push(slots.take_fresh());
        }
    }
    assert_eq!(slots.chunks, 1);
    assert_eq!(slots.next_tile, 8);
    slots.release(&mut batch);
    assert!(batch.is_empty());

    // Allocating 8 tiles again across many cycles reuses the freed tiles and never allocates a 2nd chunk.
    for _ in 0..100 {
        let mut next = Vec::new();
        for _ in 0..8 {
            next.push(slots.pop_free().expect("reused tile"));
        }
        assert_eq!(slots.chunks, 1);
        assert_eq!(slots.next_tile, 8);
        slots.release(&mut next);
    }
}

#[test]
fn coalesce_runs_merges_contiguous_tile_ranges() {
    assert_eq!(coalesce_runs(&[]), vec![]);
    assert_eq!(coalesce_runs(&[5]), vec![(5, 1)]);
    assert_eq!(coalesce_runs(&[0, 1, 2, 10, 11, 3, 4]), vec![(0, 3), (10, 2), (3, 2)]);
    assert_eq!(coalesce_runs(&[7, 7, 8]), vec![(7, 1), (7, 2)]);
}

#[test]
fn read_only_list_emits_no_aliasing_barrier() {
    let mut owners = OwnerTable::default();
    let fp = AliasFootprint::new(1, &[0, 1, 2, 3]);

    // List 1 writes resource A.
    let mut list1 = ListAliasTracker::<u64>::default();
    assert!(!list1.record_touch(10, &10, &fp, RTV));
    assert!(list1.resolve_prelude(&mut owners).is_empty());

    // List 2 only reads resource A (SRV / COPY_SOURCE): must emit zero
    // intra-list or prelude aliasing barriers so A's data/metadata stay intact.
    let mut list2 = ListAliasTracker::<u64>::default();
    assert!(!list2.record_touch(10, &10, &fp, SRV));
    assert!(!list2.record_touch(10, &10, &fp, COPY_SRC));
    assert!(!list2.has_writes());
    assert!(list2.resolve_prelude(&mut owners).is_empty());
}

#[test]
fn same_resource_rmw_emits_no_spurious_aliasing_barrier() {
    let mut owners = OwnerTable::default();
    let fp = AliasFootprint::new(1, &[4, 5, 6, 7]);

    // Intra-list RTV -> SRV -> RTV on the same resource A.
    let mut list1 = ListAliasTracker::<u64>::default();
    assert!(!list1.record_touch(10, &10, &fp, RTV));
    assert!(!list1.record_touch(10, &10, &fp, SRV));
    assert!(!list1.record_touch(10, &10, &fp, RTV));
    assert!(list1.resolve_prelude(&mut owners).is_empty());

    // Cross-list second write to the same resource A with no other alias in between.
    let mut list2 = ListAliasTracker::<u64>::default();
    assert!(!list2.record_touch(10, &10, &fp, RTV));
    assert!(list2.resolve_prelude(&mut owners).is_empty());
}

#[test]
fn cross_list_and_partial_overlap_handoffs_emit_prelude_barrier() {
    let mut owners = OwnerTable::default();
    let fp_a = AliasFootprint::new(1, &[0, 1, 2, 3]);
    let fp_b = AliasFootprint::new(1, &[2, 3, 4, 5]); // partial overlap with A
    let fp_c = AliasFootprint::new(1, &[6, 7]); // disjoint from A and B

    let mut list1 = ListAliasTracker::<u64>::default();
    assert!(!list1.record_touch(1, &1, &fp_a, RTV));
    assert!(list1.resolve_prelude(&mut owners).is_empty());

    // B overlaps pages 2..4 of A -> prelude barrier required for B; C is disjoint -> none.
    let mut list2 = ListAliasTracker::<u64>::default();
    assert!(!list2.record_touch(2, &2, &fp_b, UAV));
    assert!(!list2.record_touch(3, &3, &fp_c, RTV));
    assert_eq!(list2.resolve_prelude(&mut owners), vec![2]);

    // Now B owns 2..6 while A still owns 0..2; re-writing A overlaps 2..4 -> barrier for A.
    let mut list3 = ListAliasTracker::<u64>::default();
    assert!(!list3.record_touch(1, &1, &fp_a, RTV));
    assert_eq!(list3.resolve_prelude(&mut owners), vec![1]);

    // Freeing the section clears ownership.
    owners.section_gone(1);
    let mut list4 = ListAliasTracker::<u64>::default();
    assert!(!list4.record_touch(2, &2, &fp_b, RTV));
    assert!(list4.resolve_prelude(&mut owners).is_empty());
}

#[test]
fn intra_list_read_then_alias_write_defers_barrier_past_read() {
    let mut owners = OwnerTable::default();
    let fp = AliasFootprint::new(7, &[10, 11]);

    // List 1 writes A.
    let mut list1 = ListAliasTracker::<u64>::default();
    assert!(!list1.record_touch(100, &100, &fp, RTV));
    assert!(list1.resolve_prelude(&mut owners).is_empty());

    // List 2 first reads A, then writes B on the same pages, then writes B again.
    // B must get an intra-list aliasing barrier AFTER A's read (not in prelude,
    // which would invalidate A before List 2 reads it), and B's second write needs none.
    let mut list2 = ListAliasTracker::<u64>::default();
    assert!(!list2.record_touch(100, &100, &fp, SRV));
    assert!(list2.record_touch(200, &200, &fp, RTV));
    assert!(!list2.record_touch(200, &200, &fp, SRV));
    assert!(!list2.record_touch(200, &200, &fp, RTV));
    assert!(list2.resolve_prelude(&mut owners).is_empty());

    // Subsequent List 3 writing A sees B as global owner -> prelude barrier for A.
    let mut list3 = ListAliasTracker::<u64>::default();
    assert!(!list3.record_touch(100, &100, &fp, RTV));
    assert_eq!(list3.resolve_prelude(&mut owners), vec![100]);

    // Reset clears per-list state cleanly.
    list2.clear();
    assert!(!list2.has_writes());
    assert!(!list2.record_touch(200, &200, &fp, SRV));
}

#[test]
fn aliased_rt_read_after_write_and_handoff_on_d3d12() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

    let mut dev: Option<ID3D12Device> = None;
    // SAFETY: probe default D3D12 adapter; skip gracefully if unavailable.
    if unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev) }.is_err() {
        return;
    }
    let Some(device) = dev else { return };
    let mut opts = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: plain feature query.
    if unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS,
            (&raw mut opts).cast(),
            std::mem::size_of_val(&opts) as u32,
        )
    }
    .is_err()
        || opts.ResourceHeapTier.0 < D3D12_RESOURCE_HEAP_TIER_2.0
        || opts.TiledResourcesTier.0 < D3D12_TILED_RESOURCES_TIER_2.0
    {
        return;
    }

    // SAFETY: self-contained synthetic D3D12 test exercising two reserved
    // 64x64 RGBA8 render targets aliased to the same 64 KiB Tier-2 heap tile.
    unsafe {
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .expect("direct queue");
        let alloc: ID3D12CommandAllocator = device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            .expect("allocator");
        let list: ID3D12GraphicsCommandList = device
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
            .expect("command list");
        list.Close().expect("initial close");
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("fence");
        let event = CreateEventW(None, false, false, None).expect("event");
        let mut fence_val = 0u64;

        let mut heap: Option<ID3D12Heap> = None;
        device
            .CreateHeap(
                &D3D12_HEAP_DESC {
                    SizeInBytes: TILE_BYTES,
                    Properties: D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    Flags: D3D12_HEAP_FLAG_NONE,
                    ..Default::default()
                },
                &mut heap,
            )
            .expect("tier-2 heap");
        let heap = heap.expect("heap");

        let rt_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 64,
            Height: 64,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let make_rt = |init_state| -> ID3D12Resource {
            let mut r: Option<ID3D12Resource> = None;
            device
                .CreateReservedResource(&rt_desc, init_state, None, &mut r)
                .expect("reserved RT");
            let r = r.expect("reserved RT");
            let coord = D3D12_TILED_RESOURCE_COORDINATE::default();
            let region = D3D12_TILE_REGION_SIZE { NumTiles: 1, ..Default::default() };
            let flag = D3D12_TILE_RANGE_FLAG_NONE;
            let start = 0u32;
            let count = 1u32;
            queue.UpdateTileMappings(
                &r,
                1,
                Some(&raw const coord),
                Some(&raw const region),
                &heap,
                1,
                Some(&raw const flag),
                Some(&raw const start),
                Some(&raw const count),
                D3D12_TILE_MAPPING_FLAG_NONE,
            );
            r
        };
        let rt_a = make_rt(D3D12_RESOURCE_STATE_RENDER_TARGET);
        let rt_b = make_rt(D3D12_RESOURCE_STATE_RENDER_TARGET);

        let rtv_heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 2,
                ..Default::default()
            })
            .expect("rtv heap");
        let inc = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
        let rtv_a = rtv_heap.GetCPUDescriptorHandleForHeapStart();
        let rtv_b = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtv_a.ptr + inc as usize };
        device.CreateRenderTargetView(&rt_a, None, rtv_a);
        device.CreateRenderTargetView(&rt_b, None, rtv_b);

        let mut rb: Option<ID3D12Resource> = None;
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: 256 * 64 * 2,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut rb,
            )
            .expect("readback buffer");
        let rb = rb.expect("readback");

        let mut run = |f: &dyn Fn(&ID3D12GraphicsCommandList)| {
            alloc.Reset().expect("alloc reset");
            list.Reset(&alloc, None).expect("list reset");
            f(&list);
            list.Close().expect("list close");
            let cmd: ID3D12CommandList = windows::core::Interface::cast(&list).expect("cast");
            queue.ExecuteCommandLists(&[Some(cmd)]);
            fence_val += 1;
            queue.Signal(&fence, fence_val).expect("signal");
            if fence.GetCompletedValue() < fence_val {
                fence.SetEventOnCompletion(fence_val, event).expect("event");
                WaitForSingleObject(event, INFINITE);
            }
        };
        let copy_rt = |cmd: &ID3D12GraphicsCommandList, src: &ID3D12Resource, dst_off: u64| {
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(rb.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: dst_off,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            Width: 64,
                            Height: 64,
                            Depth: 1,
                            RowPitch: 256,
                        },
                    },
                },
            };
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(src.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            cmd.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
            let _ = std::mem::ManuallyDrop::into_inner(dst_loc.pResource);
            let _ = std::mem::ManuallyDrop::into_inner(src_loc.pResource);
        };
        let trans = |r: &ID3D12Resource, before, after| D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    // SAFETY: borrowed pointer live for the duration of `ResourceBarrier`.
                    pResource: std::mem::transmute_copy(r),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        };
        let read_pixel = |off: usize| -> [u8; 4] {
            let mut ptr = std::ptr::null_mut();
            rb.Map(0, None, Some(&mut ptr)).expect("map");
            let px = *(ptr.cast::<u8>().add(off) as *const [u8; 4]);
            rb.Unmap(0, None);
            px
        };
        let assert_px = |got: [u8; 4], exp: [u8; 4], label: &str| {
            for i in 0..4 {
                assert!(
                    got[i].abs_diff(exp[i]) <= 1,
                    "{label}: got {got:?}, expected {exp:?}"
                );
            }
        };

        let fp = AliasFootprint::new(1, &[0]);
        let mut owners = OwnerTable::default();

        // List 1: clear RT A and transition to COPY_SOURCE.
        let mut t1 = ListAliasTracker::<usize>::default();
        assert!(!t1.record_touch(1, &0, &fp, RTV));
        assert!(!t1.record_touch(1, &0, &fp, COPY_SRC));
        assert!(t1.resolve_prelude(&mut owners).is_empty());
        run(&|cmd| {
            cmd.ClearRenderTargetView(rtv_a, &[0.25, 0.5, 0.75, 1.0], None);
            let b = trans(&rt_a, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
            cmd.ResourceBarrier(&[b]);
        });

        // List 2: read-only copy from RT A -> zero aliasing barriers, exact pixels preserved.
        let mut t2 = ListAliasTracker::<usize>::default();
        assert!(!t2.record_touch(1, &0, &fp, COPY_SRC));
        assert!(t2.resolve_prelude(&mut owners).is_empty());
        run(&|cmd| copy_rt(cmd, &rt_a, 0));
        assert_px(read_pixel(0), [64, 128, 191, 255], "list 2 readback of RT A");

        // List 3: cross-list handoff to RT B -> prelude aliasing barrier emitted for RT B.
        let mut t3 = ListAliasTracker::<usize>::default();
        assert!(!t3.record_touch(2, &1, &fp, RTV));
        assert!(!t3.record_touch(2, &1, &fp, COPY_SRC));
        assert_eq!(t3.resolve_prelude(&mut owners), vec![1]);
        run(&|cmd| {
            cmd.ResourceBarrier(&[aliasing_barrier(&rt_b)]);
            cmd.ClearRenderTargetView(rtv_b, &[0.75, 0.25, 0.5, 1.0], None);
            let b = trans(&rt_b, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
            cmd.ResourceBarrier(&[b]);
        });

        // List 4: read-only copy from RT B -> zero aliasing barriers, exact pixels preserved.
        let mut t4 = ListAliasTracker::<usize>::default();
        assert!(!t4.record_touch(2, &1, &fp, COPY_SRC));
        assert!(t4.resolve_prelude(&mut owners).is_empty());
        run(&|cmd| copy_rt(cmd, &rt_b, 0));
        assert_px(read_pixel(0), [191, 64, 128, 255], "list 4 readback of RT B");

        // List 5: intra-list read(RT B) followed by write(RT A) on the same tile.
        // Prelude must be empty (preserving RT B for the read), while the write to RT A
        // emits an intra-list aliasing barrier right after RT B's read.
        let mut t5 = ListAliasTracker::<usize>::default();
        assert!(!t5.record_touch(2, &1, &fp, COPY_SRC));
        assert!(t5.record_touch(1, &0, &fp, RTV));
        assert!(!t5.record_touch(1, &0, &fp, COPY_SRC));
        assert!(t5.resolve_prelude(&mut owners).is_empty());
        run(&|cmd| {
            copy_rt(cmd, &rt_b, 0);
            cmd.ResourceBarrier(&[aliasing_barrier(&rt_a)]);
            let b1 = trans(&rt_a, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
            cmd.ResourceBarrier(&[b1]);
            cmd.ClearRenderTargetView(rtv_a, &[0.1, 0.9, 0.2, 1.0], None);
            let b2 = trans(&rt_a, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
            cmd.ResourceBarrier(&[b2]);
            copy_rt(cmd, &rt_a, 256 * 64);
        });
        assert_px(read_pixel(0), [191, 64, 128, 255], "list 5 RT B read before handoff");
        assert_px(read_pixel(256 * 64), [26, 230, 51, 255], "list 5 RT A write after handoff");

        let _ = CloseHandle(event);
    }
}
