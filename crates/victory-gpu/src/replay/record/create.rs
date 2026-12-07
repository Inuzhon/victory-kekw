use super::*;

pub(crate) unsafe extern "system" fn create_library(
    this: Ptr,
    blob: *const c_void,
    size: usize,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12Device1_Vtbl.CreatePipelineLibrary)(this, blob, size, iid, out);
        if let Some((_, p)) = made(hr, out) {
            let mut all = vec![p];
            let newer = query(p, &ID3D12PipelineLibrary1::IID);
            all.extend(newer.as_ref().map(|q| q.as_raw()));
            for q in all {
                hook::install(q, std::ptr::null(), library_table);
            }
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn create_graphics(
    this: Ptr,
    desc: *const D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above; the description is valid, as it was accepted.
    unsafe {
        let hr = own!(this, ID3D12Device_Vtbl.CreateGraphicsPipelineState)(this, desc, iid, out);
        if let Some((r, p)) = made(hr, out) {
            r.pipeline(p, pso::graphics(&*desc, &mut Keeper(r)));
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn create_compute(
    this: Ptr,
    desc: *const D3D12_COMPUTE_PIPELINE_STATE_DESC,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12Device_Vtbl.CreateComputePipelineState)(this, desc, iid, out);
        if let Some((r, p)) = made(hr, out) {
            r.pipeline(p, pso::compute(&*desc, &mut Keeper(r)));
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn create_stream(
    this: Ptr,
    desc: *const D3D12_PIPELINE_STATE_STREAM_DESC,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12Device2_Vtbl.CreatePipelineState)(this, desc, iid, out);
        if let Some((r, p)) = made(hr, out) {
            r.pipeline(p, pso::stream(&*desc, &mut Keeper(r)));
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn load_graphics(
    this: Ptr,
    name: PCWSTR,
    desc: *const D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr =
            own!(this, ID3D12PipelineLibrary_Vtbl.LoadGraphicsPipeline)(this, name, desc, iid, out);
        if let Some((r, p)) = made(hr, out) {
            r.pipeline(p, pso::graphics(&*desc, &mut Keeper(r)));
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn load_compute(
    this: Ptr,
    name: PCWSTR,
    desc: *const D3D12_COMPUTE_PIPELINE_STATE_DESC,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr =
            own!(this, ID3D12PipelineLibrary_Vtbl.LoadComputePipeline)(this, name, desc, iid, out);
        if let Some((r, p)) = made(hr, out) {
            r.pipeline(p, pso::compute(&*desc, &mut Keeper(r)));
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn load_stream(
    this: Ptr,
    name: PCWSTR,
    desc: *const D3D12_PIPELINE_STATE_STREAM_DESC,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12PipelineLibrary1_Vtbl.LoadPipeline)(this, name, desc, iid, out);
        if let Some((r, p)) = made(hr, out) {
            r.pipeline(p, pso::stream(&*desc, &mut Keeper(r)));
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn create_root(
    this: Ptr,
    nodes: u32,
    blob: *const c_void,
    size: usize,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr =
            own!(this, ID3D12Device_Vtbl.CreateRootSignature)(this, nodes, blob, size, iid, out);
        if let Some((r, p)) = made(hr, out) {
            // D3D12 may answer with an object it made before.
            let known = r
                .ids
                .get(p as usize)
                .filter(|id| lock(&r.roots).contains_key(id));
            let bytes = std::slice::from_raw_parts(blob.cast::<u8>(), size).to_vec();
            let id = known.unwrap_or_else(|| r.id());
            lock(&r.roots).insert(id, Arc::new(bytes));
            r.ids.set(p as usize, id);
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn create_signature(
    this: Ptr,
    desc: *const D3D12_COMMAND_SIGNATURE_DESC,
    root: Ptr,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12Device_Vtbl.CreateCommandSignature)(this, desc, root, iid, out);
        if let Some((r, p)) = made(hr, out) {
            let id = r.id();
            let d = &*desc;
            let args: Vec<[u32; 4]> = std::slice::from_raw_parts(
                d.pArgumentDescs.cast::<[u32; 4]>(),
                d.NumArgumentDescs as usize,
            )
            .to_vec();
            // Arguments that are GPU addresses lie in buffers; they are not
            // rewritten for a replay.
            let addresses = [
                D3D12_INDIRECT_ARGUMENT_TYPE_VERTEX_BUFFER_VIEW,
                D3D12_INDIRECT_ARGUMENT_TYPE_INDEX_BUFFER_VIEW,
                D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT_BUFFER_VIEW,
                D3D12_INDIRECT_ARGUMENT_TYPE_SHADER_RESOURCE_VIEW,
                D3D12_INDIRECT_ARGUMENT_TYPE_UNORDERED_ACCESS_VIEW,
            ];
            if args
                .iter()
                .any(|a| addresses.iter().any(|t| t.0 as u32 == a[0]))
            {
                r.problem("a command signature with GPU addresses among its arguments: a replay reads the recorded addresses");
            }
            let root = if root.is_null() {
                NONE
            } else {
                r.object(root, "a root signature")
            };
            lock(&r.signatures).insert(
                id,
                wire::Signature {
                    id,
                    stride: d.ByteStride,
                    args,
                    root,
                },
            );
            r.ids.set(p as usize, id);
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn create_queries(
    this: Ptr,
    desc: *const D3D12_QUERY_HEAP_DESC,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12Device_Vtbl.CreateQueryHeap)(this, desc, iid, out);
        if let Some((r, p)) = made(hr, out) {
            let id = r.id();
            lock(&r.queries).insert(
                id,
                wire::QueryHeap {
                    id,
                    kind: (*desc).Type.0,
                    count: (*desc).Count,
                },
            );
            r.ids.set(p as usize, id);
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn create_descriptors(
    this: Ptr,
    desc: *const D3D12_DESCRIPTOR_HEAP_DESC,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12Device_Vtbl.CreateDescriptorHeap)(this, desc, iid, out);
        if let Some((r, p)) = made(hr, out) {
            let heap = borrow::<ID3D12DescriptorHeap>(p);
            let d = &*desc;
            let visible = d.Flags.0 & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE.0 != 0;
            let cpu = heap.GetCPUDescriptorHandleForHeapStart().ptr;
            let gpu = if visible {
                heap.GetGPUDescriptorHandleForHeapStart().ptr
            } else {
                0
            };
            let step = own!(this, ID3D12Device_Vtbl.GetDescriptorHandleIncrementSize)(this, d.Type)
                as usize;
            let id = r.id();
            write(&r.descriptors).add(Arc::new(Heap::new(id, d, cpu, gpu, step.max(1))));
            r.ids.set(p as usize, id);
            r.tell_gone(
                &*heap,
                Gone::Heap {
                    id,
                    ptr: p as usize,
                },
            );
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn create_heap(
    this: Ptr,
    desc: *const D3D12_HEAP_DESC,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12Device_Vtbl.CreateHeap)(this, desc, iid, out);
        if let Some((r, p)) = made(hr, out) {
            let id = r.id();
            lock(&r.heaps).insert(id, heap_of(id, &*desc));
            r.ids.set(p as usize, id);
        }
        hr
    }
}

pub(crate) fn heap_of(id: u32, d: &D3D12_HEAP_DESC) -> wire::Heap {
    wire::Heap {
        id,
        size: d.SizeInBytes,
        props: gpu::from_props(&d.Properties),
        alignment: d.Alignment,
        flags: d.Flags.0,
    }
}

pub(crate) unsafe fn clear_of(clear: *const D3D12_CLEAR_VALUE) -> Option<[u32; 5]> {
    const _: () = assert!(size_of::<D3D12_CLEAR_VALUE>() == 20);
    // SAFETY: null or a clear value, of 20 bytes.
    (!clear.is_null()).then(|| unsafe { clear.cast::<[u32; 5]>().read() })
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe extern "system" fn create_committed(
    this: Ptr,
    props: *const D3D12_HEAP_PROPERTIES,
    flags: D3D12_HEAP_FLAGS,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    clear: *const D3D12_CLEAR_VALUE,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12Device_Vtbl.CreateCommittedResource)(
            this, props, flags, desc, state, clear, iid, out,
        );
        if let Some((r, p)) = made(hr, out) {
            let place = Place::Committed {
                props: gpu::from_props(&*props),
                flags: flags.0,
            };
            r.add(p, place, state.0, clear_of(clear));
        }
        hr
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe extern "system" fn create_placed(
    this: Ptr,
    heap: Ptr,
    offset: u64,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    clear: *const D3D12_CLEAR_VALUE,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12Device_Vtbl.CreatePlacedResource)(
            this, heap, offset, desc, state, clear, iid, out,
        );
        if let Some((r, p)) = made(hr, out) {
            // One opened from memory was not seen made.
            let heap = r.ids.get(heap as usize).unwrap_or_else(|| {
                let id = r.id();
                let d = borrow::<ID3D12Heap>(heap).GetDesc();
                r.problem("a heap opened from existing memory: a replay makes one like it");
                lock(&r.heaps).insert(id, heap_of(id, &d));
                r.ids.set(heap as usize, id);
                id
            });
            r.add(p, Place::Placed { heap, offset }, state.0, clear_of(clear));
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn create_cbv(
    this: Ptr,
    desc: *const D3D12_CONSTANT_BUFFER_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12Device_Vtbl.CreateConstantBufferView)(this, desc, at);
        if let Some(r) = recorder().filter(|_| !ours()) {
            r.set_view(
                at.ptr,
                &Slot::new(
                    slot::CBV,
                    NONE,
                    NONE,
                    desc.cast(),
                    size_of::<D3D12_CONSTANT_BUFFER_VIEW_DESC>(),
                ),
            );
        }
    }
}

pub(crate) unsafe extern "system" fn create_srv(
    this: Ptr,
    res: Ptr,
    desc: *const D3D12_SHADER_RESOURCE_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12Device_Vtbl.CreateShaderResourceView)(this, res, desc, at);
        if let Some(r) = recorder().filter(|_| !ours()) {
            let id = r.resource(res);
            r.set_view(
                at.ptr,
                &Slot::new(
                    slot::SRV,
                    id,
                    NONE,
                    desc.cast(),
                    size_of::<D3D12_SHADER_RESOURCE_VIEW_DESC>(),
                ),
            );
        }
    }
}

pub(crate) unsafe extern "system" fn create_uav(
    this: Ptr,
    res: Ptr,
    counter: Ptr,
    desc: *const D3D12_UNORDERED_ACCESS_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12Device_Vtbl.CreateUnorderedAccessView)(this, res, counter, desc, at);
        if let Some(r) = recorder().filter(|_| !ours()) {
            let (id, counter) = (r.resource(res), r.resource(counter));
            r.set_view(
                at.ptr,
                &Slot::new(
                    slot::UAV,
                    id,
                    counter,
                    desc.cast(),
                    size_of::<D3D12_UNORDERED_ACCESS_VIEW_DESC>(),
                ),
            );
        }
    }
}

pub(crate) unsafe extern "system" fn create_rtv(
    this: Ptr,
    res: Ptr,
    desc: *const D3D12_RENDER_TARGET_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12Device_Vtbl.CreateRenderTargetView)(this, res, desc, at);
        if let Some(r) = recorder().filter(|_| !ours()) {
            let id = r.resource(res);
            r.set_view(
                at.ptr,
                &Slot::new(
                    slot::RTV,
                    id,
                    NONE,
                    desc.cast(),
                    size_of::<D3D12_RENDER_TARGET_VIEW_DESC>(),
                ),
            );
        }
    }
}

pub(crate) unsafe extern "system" fn create_dsv(
    this: Ptr,
    res: Ptr,
    desc: *const D3D12_DEPTH_STENCIL_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12Device_Vtbl.CreateDepthStencilView)(this, res, desc, at);
        if let Some(r) = recorder().filter(|_| !ours()) {
            let id = r.resource(res);
            r.set_view(
                at.ptr,
                &Slot::new(
                    slot::DSV,
                    id,
                    NONE,
                    desc.cast(),
                    size_of::<D3D12_DEPTH_STENCIL_VIEW_DESC>(),
                ),
            );
        }
    }
}

pub(crate) unsafe extern "system" fn create_sampler(
    this: Ptr,
    desc: *const D3D12_SAMPLER_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    const _: () = assert!(size_of::<D3D12_SAMPLER_DESC>() == 52);
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12Device_Vtbl.CreateSampler)(this, desc, at);
        if let Some(r) = recorder().filter(|_| !ours()) {
            r.set_view(
                at.ptr,
                &Slot::new(slot::SAMPLER, NONE, NONE, desc.cast(), 52),
            );
        }
    }
}

pub(crate) unsafe extern "system" fn copy_descriptors_simple(
    this: Ptr,
    n: u32,
    to: D3D12_CPU_DESCRIPTOR_HANDLE,
    from: D3D12_CPU_DESCRIPTOR_HANDLE,
    kind: D3D12_DESCRIPTOR_HEAP_TYPE,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12Device_Vtbl.CopyDescriptorsSimple)(this, n, to, from, kind);
        if let Some(r) = recorder().filter(|_| !ours()) {
            r.copy_views(to.ptr, from.ptr, n);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe extern "system" fn copy_descriptors(
    this: Ptr,
    n_to: u32,
    to: *const D3D12_CPU_DESCRIPTOR_HANDLE,
    to_sizes: *const u32,
    n_from: u32,
    from: *const D3D12_CPU_DESCRIPTOR_HANDLE,
    from_sizes: *const u32,
    kind: D3D12_DESCRIPTOR_HEAP_TYPE,
) {
    // SAFETY: as above; the arrays have as many entries as the counts say,
    // and null sizes mean one descriptor each.
    unsafe {
        own!(this, ID3D12Device_Vtbl.CopyDescriptors)(
            this, n_to, to, to_sizes, n_from, from, from_sizes, kind,
        );
        let Some(r) = recorder().filter(|_| !ours()) else {
            return;
        };
        let step =
            own!(this, ID3D12Device_Vtbl.GetDescriptorHandleIncrementSize)(this, kind) as usize;
        let size = |sizes: *const u32, i: u32| {
            if sizes.is_null() {
                1
            } else {
                *sizes.add(i as usize)
            }
        };
        let (mut i, mut j, mut done_to, mut done_from) = (0, 0, 0, 0);
        while i < n_to && j < n_from {
            let n = (size(to_sizes, i) - done_to).min(size(from_sizes, j) - done_from);
            if n > 0 {
                let a = (*to.add(i as usize)).ptr + done_to as usize * step;
                let b = (*from.add(j as usize)).ptr + done_from as usize * step;
                r.copy_views(a, b, n);
            }
            done_to += n;
            done_from += n;
            if done_to >= size(to_sizes, i) {
                (i, done_to) = (i + 1, 0);
            }
            if done_from >= size(from_sizes, j) {
                (j, done_from) = (j + 1, 0);
            }
        }
    }
}
