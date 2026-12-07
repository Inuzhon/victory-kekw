use super::*;

pub(crate) unsafe extern "system" fn execute(this: Ptr, n: u32, lists: *const Ptr) {
    // SAFETY: `n` closed lists, as D3D12 asks; the state is the queue's.
    unsafe {
        let go = || own!(this, ID3D12CommandQueue_Vtbl.ExecuteCommandLists)(this, n, lists);
        let Some(r) = recorder().filter(|_| !ours()) else {
            return go();
        };
        let kind = hook::state::<QueueState>(this).kind;
        if kind != D3D12_COMMAND_LIST_TYPE_DIRECT.0 {
            snap::other_queue(r, n);
            return go();
        }
        let all = std::slice::from_raw_parts(lists, n as usize);
        snap::submit(r, &borrow::<ID3D12CommandQueue>(this), all, go);
    }
}

/// A list's recorder and state, for a call of the host layer's.
pub(crate) unsafe fn of(this: Ptr) -> Option<(&'static Recorder, &'static ListState)> {
    let r = recorder()?;
    if ours() {
        return None;
    }
    // SAFETY: a list with a shim; its state is a list's.
    Some((r, unsafe { hook::state::<ListState>(this) }))
}

/// Records a command, if lists are recorded now.
pub(crate) unsafe fn note(this: Ptr, cmd: impl FnOnce(&Recorder) -> Cmd) {
    // SAFETY: a list with a shim.
    if let Some((r, state)) = unsafe { of(this) }
        && r.armed.load(Ordering::Relaxed)
    {
        state.push(&cmd(r));
    }
}

pub(crate) unsafe extern "system" fn list_close(this: Ptr) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12GraphicsCommandList_Vtbl.Close)(this);
        if let Some((_, state)) = of(this) {
            let mut inner = lock(&state.inner);
            let bytes = std::mem::take(&mut inner.bytes);
            let changes = Arc::new(std::mem::take(&mut inner.changes));
            inner.closed = Some((inner.whole.then(|| Arc::new(bytes)), changes));
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn list_reset(this: Ptr, allocator: Ptr, pso: Ptr) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let table = hook::table(this);
        let hr = own!(this, ID3D12GraphicsCommandList_Vtbl.Reset)(this, allocator, pso);
        // A reset sets the list's table pointer anew.
        hook::again(this, table, list_table);
        if let Some((r, state)) = of(this)
            && hr.is_ok()
        {
            let mut inner = lock(&state.inner);
            inner.closed = None;
            inner.whole =
                r.armed.load(Ordering::SeqCst) && state.kind == D3D12_COMMAND_LIST_TYPE_DIRECT.0;
            begin(&mut inner, r, pso);
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn draw(
    this: Ptr,
    vertices: u32,
    instances: u32,
    first: u32,
    first_instance: u32,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.DrawInstanced)(
            this,
            vertices,
            instances,
            first,
            first_instance,
        );
        note(this, |_| Cmd::Draw {
            vertices,
            instances,
            first,
            first_instance,
        });
    }
}

pub(crate) unsafe extern "system" fn draw_indexed(
    this: Ptr,
    indices: u32,
    instances: u32,
    first: u32,
    base: i32,
    first_instance: u32,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.DrawIndexedInstanced)(
            this,
            indices,
            instances,
            first,
            base,
            first_instance,
        );
        note(this, |_| Cmd::DrawIndexed {
            indices,
            instances,
            first,
            base,
            first_instance,
        });
    }
}

pub(crate) unsafe extern "system" fn dispatch(this: Ptr, x: u32, y: u32, z: u32) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.Dispatch)(this, x, y, z);
        note(this, |_| Cmd::Dispatch { groups: [x, y, z] });
    }
}

pub(crate) unsafe extern "system" fn dispatch_mesh(this: Ptr, x: u32, y: u32, z: u32) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList6_Vtbl.DispatchMesh)(this, x, y, z);
        note(this, |_| Cmd::DispatchMesh { groups: [x, y, z] });
    }
}

pub(crate) unsafe extern "system" fn copy_buffer(
    this: Ptr,
    dst: Ptr,
    dst_at: u64,
    src: Ptr,
    src_at: u64,
    len: u64,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.CopyBufferRegion)(
            this, dst, dst_at, src, src_at, len,
        );
        note(this, |r| Cmd::CopyBuffer {
            dst: r.resource(dst),
            dst_at,
            src: r.resource(src),
            src_at,
            len,
        });
    }
}

pub(crate) unsafe fn location(r: &Recorder, l: &D3D12_TEXTURE_COPY_LOCATION) -> Loc {
    // SAFETY: a copy's valid location.
    unsafe {
        let res = r.resource(std::mem::transmute_copy::<_, Ptr>(&l.pResource));
        if l.Type == D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX {
            return Loc::Sub {
                res,
                sub: l.Anonymous.SubresourceIndex,
            };
        }
        let p = l.Anonymous.PlacedFootprint;
        let f = p.Footprint;
        Loc::Placed {
            res,
            offset: p.Offset,
            format: f.Format.0,
            size: [f.Width, f.Height, f.Depth],
            pitch: f.RowPitch,
        }
    }
}

/// A command that changes states whether lists are recorded or not.
pub(crate) unsafe fn note_change(this: Ptr, cmd: impl FnOnce(&Recorder) -> Cmd) {
    // SAFETY: a list with a shim.
    if let Some((r, state)) = unsafe { of(this) } {
        let cmd = cmd(r);
        let mut inner = lock(&state.inner);
        states::changes(&cmd, &mut inner.changes);
        if inner.whole {
            cmd.put(&mut inner.bytes);
        }
    }
}

pub(crate) unsafe extern "system" fn copy_texture(
    this: Ptr,
    dst: *const D3D12_TEXTURE_COPY_LOCATION,
    x: u32,
    y: u32,
    z: u32,
    src: *const D3D12_TEXTURE_COPY_LOCATION,
    part: *const D3D12_BOX,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.CopyTextureRegion)(this, dst, x, y, z, src, part);
        note_change(this, |r| Cmd::CopyTexture {
            dst: location(r, &*dst),
            at: [x, y, z],
            src: location(r, &*src),
            part: part
                .as_ref()
                .map(|b| [b.left, b.top, b.front, b.right, b.bottom, b.back]),
        });
    }
}

pub(crate) unsafe extern "system" fn copy_resource(this: Ptr, dst: Ptr, src: Ptr) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.CopyResource)(this, dst, src);
        note_change(this, |r| Cmd::CopyResource {
            dst: r.resource(dst),
            src: r.resource(src),
        });
    }
}

pub(crate) unsafe extern "system" fn resolve(
    this: Ptr,
    dst: Ptr,
    dst_sub: u32,
    src: Ptr,
    src_sub: u32,
    format: DXGI_FORMAT,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.ResolveSubresource)(
            this, dst, dst_sub, src, src_sub, format,
        );
        note(this, |r| Cmd::Resolve {
            dst: r.resource(dst),
            dst_sub,
            src: r.resource(src),
            src_sub,
            format: format.0,
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe extern "system" fn resolve_region(
    this: Ptr,
    dst: Ptr,
    dst_sub: u32,
    x: u32,
    y: u32,
    src: Ptr,
    src_sub: u32,
    part: *const RECT,
    format: DXGI_FORMAT,
    mode: D3D12_RESOLVE_MODE,
) {
    // SAFETY: as above.
    unsafe {
        own!(
            this,
            ID3D12GraphicsCommandList1_Vtbl.ResolveSubresourceRegion
        )(this, dst, dst_sub, x, y, src, src_sub, part, format, mode);
        note(this, |r| Cmd::ResolveRegion {
            dst: r.resource(dst),
            dst_sub,
            at: [x, y],
            src: r.resource(src),
            src_sub,
            part: part.as_ref().map(rect),
            format: format.0,
            mode: mode.0,
        });
    }
}

pub(crate) fn rect(r: &RECT) -> [i32; 4] {
    [r.left, r.top, r.right, r.bottom]
}

pub(crate) unsafe fn rects(n: u32, all: *const RECT) -> Vec<[i32; 4]> {
    if all.is_null() || n == 0 {
        return Vec::new();
    }
    // SAFETY: `n` rectangles.
    unsafe { std::slice::from_raw_parts(all, n as usize) }
        .iter()
        .map(rect)
        .collect()
}

pub(crate) unsafe extern "system" fn topology(this: Ptr, kind: D3D_PRIMITIVE_TOPOLOGY) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.IASetPrimitiveTopology)(this, kind);
        note(this, |_| Cmd::Topology { kind: kind.0 });
    }
}

pub(crate) unsafe extern "system" fn viewports(this: Ptr, n: u32, all: *const D3D12_VIEWPORT) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.RSSetViewports)(this, n, all);
        note(this, |_| Cmd::Viewports {
            all: (0..n as usize)
                .map(|i| all.add(i).cast::<[f32; 6]>().read())
                .collect(),
        });
    }
}


/// A list is open again, with pipeline `pso`.
pub(crate) fn begin(inner: &mut ListInner, r: &Recorder, pso: Ptr) {
    inner.bytes = Vec::new();
    inner.changes.clear();
    if inner.whole && !pso.is_null() {
        Cmd::Pipeline {
            pso: r.object(pso, "a pipeline"),
        }
        .put(&mut inner.bytes);
    }
}

pub(crate) unsafe extern "system" fn scissors(this: Ptr, n: u32, all: *const RECT) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.RSSetScissorRects)(this, n, all);
        note(this, |_| Cmd::Scissors { all: rects(n, all) });
    }
}

pub(crate) unsafe extern "system" fn blend_factor(this: Ptr, factor: *const f32) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.OMSetBlendFactor)(this, factor);
        note(this, |_| Cmd::BlendFactor {
            factor: factor.cast::<[f32; 4]>().as_ref().copied(),
        });
    }
}

pub(crate) unsafe extern "system" fn stencil_ref(this: Ptr, value: u32) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.OMSetStencilRef)(this, value);
        note(this, |_| Cmd::StencilRef { value });
    }
}

pub(crate) unsafe extern "system" fn depth_bounds(this: Ptr, min: f32, max: f32) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList1_Vtbl.OMSetDepthBounds)(this, min, max);
        note(this, |_| Cmd::DepthBounds { min, max });
    }
}

pub(crate) unsafe extern "system" fn set_pipeline(this: Ptr, pso: Ptr) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.SetPipelineState)(this, pso);
        note(this, |r| Cmd::Pipeline {
            pso: r.object(pso, "a pipeline"),
        });
    }
}

pub(crate) unsafe extern "system" fn barrier(this: Ptr, n: u32, all: *const D3D12_RESOURCE_BARRIER) {
    // SAFETY: as above; a barrier's type says which of its parts holds.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.ResourceBarrier)(this, n, all);
        note_change(this, |r| {
            let all = std::slice::from_raw_parts(all, n as usize)
                .iter()
                .map(|b| match b.Type {
                    D3D12_RESOURCE_BARRIER_TYPE_ALIASING => {
                        let a = &b.Anonymous.Aliasing;
                        Barrier::Alias {
                            flags: b.Flags.0,
                            before: r
                                .resource(std::mem::transmute_copy::<_, Ptr>(&a.pResourceBefore)),
                            after: r
                                .resource(std::mem::transmute_copy::<_, Ptr>(&a.pResourceAfter)),
                        }
                    }
                    D3D12_RESOURCE_BARRIER_TYPE_UAV => Barrier::Uav {
                        flags: b.Flags.0,
                        res: r.resource(std::mem::transmute_copy::<_, Ptr>(
                            &b.Anonymous.UAV.pResource,
                        )),
                    },
                    _ => {
                        let t = &b.Anonymous.Transition;
                        Barrier::Transition {
                            flags: b.Flags.0,
                            res: r.resource(std::mem::transmute_copy::<_, Ptr>(&t.pResource)),
                            sub: t.Subresource,
                            before: t.StateBefore.0,
                            after: t.StateAfter.0,
                        }
                    }
                })
                .collect();
            Cmd::Barriers { all }
        });
    }
}

pub(crate) unsafe extern "system" fn enhanced_barrier(this: Ptr, n: u32, groups: *const D3D12_BARRIER_GROUP) {
    // SAFETY: the original call owns these arrays for the duration of the hook.
    unsafe {
        own!(this, ID3D12GraphicsCommandList7_Vtbl.Barrier)(this, n, groups);
        if n == 0 {
            return;
        }
        // This is the full-queue synchronization emitted by host::place.
        let first = &*groups;
        if n == 1 && first.Type == D3D12_BARRIER_TYPE_GLOBAL && first.NumBarriers == 1 {
            let barrier = &*first.Anonymous.pGlobalBarriers;
            if barrier.SyncBefore == D3D12_BARRIER_SYNC_ALL
                && barrier.SyncAfter == D3D12_BARRIER_SYNC_ALL
                && barrier.AccessBefore == D3D12_BARRIER_ACCESS_COMMON
                && barrier.AccessAfter == D3D12_BARRIER_ACCESS_COMMON
            {
                note(this, |_| Cmd::GlobalSync {});
                return;
            }
        }
        if let Some((r, _)) = of(this) {
            r.problem("unsupported enhanced Barrier call is not recorded");
        }
    }
}

pub(crate) unsafe extern "system" fn set_heaps(this: Ptr, n: u32, all: *const Ptr) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.SetDescriptorHeaps)(this, n, all);
        note(this, |r| Cmd::Heaps {
            heaps: (0..n as usize)
                .map(|i| r.object(*all.add(i), "a descriptor heap"))
                .collect(),
        });
    }
}

pub(crate) unsafe extern "system" fn root_compute(this: Ptr, root: Ptr) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.SetComputeRootSignature)(this, root);
        note(this, |r| Cmd::RootSignature {
            graphics: false,
            root: r.object(root, "a root signature"),
        });
    }
}

pub(crate) unsafe extern "system" fn root_graphics(this: Ptr, root: Ptr) {
    // SAFETY: as above.
    unsafe {
        own!(
            this,
            ID3D12GraphicsCommandList_Vtbl.SetGraphicsRootSignature
        )(this, root);
        note(this, |r| Cmd::RootSignature {
            graphics: true,
            root: r.object(root, "a root signature"),
        });
    }
}

pub(crate) fn table(r: &Recorder, graphics: bool, param: u32, at: u64) -> Cmd {
    let (heap, slot) = match read(&r.descriptors).gpu(at) {
        Some((h, i)) => (h.id, i),
        None => (NONE, 0),
    };
    if heap == NONE {
        r.problem("a descriptor table in no heap seen made");
    }
    Cmd::Table {
        graphics,
        param,
        heap,
        slot,
    }
}

pub(crate) unsafe extern "system" fn table_compute(this: Ptr, param: u32, at: D3D12_GPU_DESCRIPTOR_HANDLE) {
    // SAFETY: as above.
    unsafe {
        own!(
            this,
            ID3D12GraphicsCommandList_Vtbl.SetComputeRootDescriptorTable
        )(this, param, at);
        note(this, |r| table(r, false, param, at.ptr));
    }
}

pub(crate) unsafe extern "system" fn table_graphics(this: Ptr, param: u32, at: D3D12_GPU_DESCRIPTOR_HANDLE) {
    // SAFETY: as above.
    unsafe {
        own!(
            this,
            ID3D12GraphicsCommandList_Vtbl.SetGraphicsRootDescriptorTable
        )(this, param, at);
        note(this, |r| table(r, true, param, at.ptr));
    }
}

pub(crate) unsafe extern "system" fn constant_compute(this: Ptr, param: u32, value: u32, offset: u32) {
    // SAFETY: as above.
    unsafe {
        own!(
            this,
            ID3D12GraphicsCommandList_Vtbl.SetComputeRoot32BitConstant
        )(this, param, value, offset);
        note(this, |_| Cmd::Constants {
            graphics: false,
            param,
            offset,
            values: vec![value],
        });
    }
}

pub(crate) unsafe extern "system" fn constant_graphics(this: Ptr, param: u32, value: u32, offset: u32) {
    // SAFETY: as above.
    unsafe {
        own!(
            this,
            ID3D12GraphicsCommandList_Vtbl.SetGraphicsRoot32BitConstant
        )(this, param, value, offset);
        note(this, |_| Cmd::Constants {
            graphics: true,
            param,
            offset,
            values: vec![value],
        });
    }
}

pub(crate) unsafe fn values(n: u32, data: *const c_void) -> Vec<u32> {
    // SAFETY: `n` values, of any alignment.
    (0..n as usize)
        .map(|i| unsafe { data.cast::<u32>().add(i).read_unaligned() })
        .collect()
}

pub(crate) unsafe extern "system" fn constants_compute(
    this: Ptr,
    param: u32,
    n: u32,
    data: *const c_void,
    offset: u32,
) {
    // SAFETY: as above.
    unsafe {
        own!(
            this,
            ID3D12GraphicsCommandList_Vtbl.SetComputeRoot32BitConstants
        )(this, param, n, data, offset);
        note(this, |_| Cmd::Constants {
            graphics: false,
            param,
            offset,
            values: values(n, data),
        });
    }
}

pub(crate) unsafe extern "system" fn constants_graphics(
    this: Ptr,
    param: u32,
    n: u32,
    data: *const c_void,
    offset: u32,
) {
    // SAFETY: as above.
    unsafe {
        own!(
            this,
            ID3D12GraphicsCommandList_Vtbl.SetGraphicsRoot32BitConstants
        )(this, param, n, data, offset);
        note(this, |_| Cmd::Constants {
            graphics: true,
            param,
            offset,
            values: values(n, data),
        });
    }
}

/// A root view's address, reported if it lies in no buffer.
pub(crate) fn address(r: &Recorder, at: u64) -> Va {
    let va = r.va(at);
    if matches!(va, Va::Unknown { .. }) {
        r.problem("a GPU address in no buffer seen made");
    }
    va
}

pub(crate) unsafe extern "system" fn index_buffer(this: Ptr, view: *const D3D12_INDEX_BUFFER_VIEW) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.IASetIndexBuffer)(this, view);
        note(this, |r| Cmd::IndexBuffer {
            view: view
                .as_ref()
                .map(|v| (address(r, v.BufferLocation), v.SizeInBytes, v.Format.0)),
        });
    }
}

pub(crate) unsafe extern "system" fn vertex_buffers(
    this: Ptr,
    start: u32,
    n: u32,
    views: *const D3D12_VERTEX_BUFFER_VIEW,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.IASetVertexBuffers)(this, start, n, views);
        note(this, |r| Cmd::VertexBuffers {
            start,
            count: n,
            views: (!views.is_null()).then(|| {
                let all = std::slice::from_raw_parts(views, n as usize);
                all.iter()
                    .map(|v| (address(r, v.BufferLocation), v.SizeInBytes, v.StrideInBytes))
                    .collect()
            }),
        });
    }
}

pub(crate) unsafe extern "system" fn targets(
    this: Ptr,
    n: u32,
    colors: *const D3D12_CPU_DESCRIPTOR_HANDLE,
    range: BOOL,
    depth: *const D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.OMSetRenderTargets)(
            this, n, colors, range, depth,
        );
        note(this, |r| {
            let colors = (0..n as usize)
                .map(|i| {
                    if !range.as_bool() {
                        return r.view((*colors.add(i)).ptr);
                    }
                    let all = read(&r.descriptors);
                    all.cpu((*colors).ptr)
                        .map_or(Slot::EMPTY, |(h, first)| h.get(first + i as u32))
                })
                .collect();
            Cmd::Targets {
                colors,
                depth: depth.as_ref().map(|d| r.view(d.ptr)),
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe extern "system" fn clear_depth(
    this: Ptr,
    view: D3D12_CPU_DESCRIPTOR_HANDLE,
    flags: D3D12_CLEAR_FLAGS,
    depth: f32,
    stencil: u8,
    n: u32,
    all: *const RECT,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.ClearDepthStencilView)(
            this, view, flags, depth, stencil, n, all,
        );
        note(this, |r| Cmd::ClearDepth {
            view: r.view(view.ptr),
            flags: flags.0,
            depth,
            stencil,
            rects: rects(n, all),
        });
    }
}

pub(crate) unsafe extern "system" fn clear_target(
    this: Ptr,
    view: D3D12_CPU_DESCRIPTOR_HANDLE,
    color: *const f32,
    n: u32,
    all: *const RECT,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.ClearRenderTargetView)(this, view, color, n, all);
        note(this, |r| Cmd::ClearTarget {
            view: r.view(view.ptr),
            color: color.cast::<[f32; 4]>().read(),
            rects: rects(n, all),
        });
    }
}

pub(crate) unsafe extern "system" fn clear_uav_float(
    this: Ptr,
    gpu: D3D12_GPU_DESCRIPTOR_HANDLE,
    cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
    res: Ptr,
    color: *const f32,
    n: u32,
    all: *const RECT,
) {
    // SAFETY: the original call's pointers live through this hook.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.ClearUnorderedAccessViewFloat)(
            this, gpu, cpu, res, color, n, all,
        );
        if let Some((r, state)) = of(this)
            && r.armed.load(Ordering::Relaxed)
        {
            let gpu_slot = read(&r.descriptors).gpu(gpu.ptr).map(|(h, i)| (h.id, i));
            let view = r.view(cpu.ptr);
            if let Some((heap, index)) = gpu_slot
                && view.kind == slot::UAV
                && view.res != NONE
                && view.res == r.resource(res)
            {
                state.push(&Cmd::ClearUavFloat {
                    heap,
                    index,
                    view,
                    color: color.cast::<[f32; 4]>().read(),
                    rects: rects(n, all),
                });
            } else {
                r.problem("a floating-point UAV clear has an untracked resource or descriptor");
            }
        }
    }
}

pub(crate) unsafe extern "system" fn discard(this: Ptr, res: Ptr, region: *const D3D12_DISCARD_REGION) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.DiscardResource)(this, res, region);
        note(this, |r| Cmd::Discard {
            res: r.resource(res),
            rects: region
                .as_ref()
                .map_or(Vec::new(), |d| rects(d.NumRects, d.pRects)),
            subs: region
                .as_ref()
                .map(|d| [d.FirstSubresource, d.NumSubresources]),
        });
    }
}

pub(crate) unsafe extern "system" fn begin_query(this: Ptr, heap: Ptr, kind: D3D12_QUERY_TYPE, index: u32) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.BeginQuery)(this, heap, kind, index);
        note(this, |r| Cmd::BeginQuery {
            heap: r.object(heap, "a query heap"),
            kind: kind.0,
            index,
        });
    }
}

pub(crate) unsafe extern "system" fn end_query(this: Ptr, heap: Ptr, kind: D3D12_QUERY_TYPE, index: u32) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.EndQuery)(this, heap, kind, index);
        note(this, |r| Cmd::EndQuery {
            heap: r.object(heap, "a query heap"),
            kind: kind.0,
            index,
        });
    }
}

pub(crate) unsafe extern "system" fn resolve_query(
    this: Ptr,
    heap: Ptr,
    kind: D3D12_QUERY_TYPE,
    first: u32,
    count: u32,
    dst: Ptr,
    at: u64,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.ResolveQueryData)(
            this, heap, kind, first, count, dst, at,
        );
        note(this, |r| Cmd::ResolveQuery {
            heap: r.object(heap, "a query heap"),
            kind: kind.0,
            first,
            count,
            dst: r.resource(dst),
            at,
        });
    }
}

pub(crate) unsafe extern "system" fn indirect(
    this: Ptr,
    signature: Ptr,
    most: u32,
    args: Ptr,
    at: u64,
    count: Ptr,
    count_at: u64,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList_Vtbl.ExecuteIndirect)(
            this, signature, most, args, at, count, count_at,
        );
        note(this, |r| Cmd::Indirect {
            signature: r.object(signature, "a command signature"),
            most,
            args: r.resource(args),
            at,
            count: r.resource(count),
            count_at,
        });
    }
}

pub(crate) unsafe extern "system" fn write_immediate(
    this: Ptr,
    n: u32,
    all: *const D3D12_WRITEBUFFERIMMEDIATE_PARAMETER,
    modes: *const D3D12_WRITEBUFFERIMMEDIATE_MODE,
) {
    // SAFETY: as above.
    unsafe {
        own!(this, ID3D12GraphicsCommandList2_Vtbl.WriteBufferImmediate)(this, n, all, modes);
        note(this, |r| Cmd::WriteImmediate {
            all: (0..n as usize)
                .map(|i| {
                    let p = all.add(i).read();
                    let mode = if modes.is_null() {
                        0
                    } else {
                        modes.add(i).read().0
                    };
                    (address(r, p.Dest), p.Value, mode)
                })
                .collect(),
        });
    }
}
