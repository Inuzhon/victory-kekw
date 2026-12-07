use super::*;

pub(crate) unsafe extern "system" fn notice_query(this: Ptr, iid: *const GUID, out: Out) -> HRESULT {
    // SAFETY: COM's rules: a valid id and place for the answer.
    unsafe {
        if *iid == IUnknown::IID {
            notice_add(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    HRESULT(0x8000_4002_u32 as i32)
}

pub(crate) unsafe extern "system" fn notice_add(this: Ptr) -> u32 {
    // SAFETY: one of ours, alive while a reference is.
    unsafe {
        (*this.cast::<Notice>())
            .references
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }
}

pub(crate) unsafe extern "system" fn notice_release(this: Ptr) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Notice>())
            .references
            .fetch_sub(1, Ordering::AcqRel)
            - 1;
        if left == 0 {
            let notice = Box::from_raw(this.cast::<Notice>());
            if let Some(r) = recorder() {
                r.gone(&notice.what);
            }
        }
        left
    }
}

/// Starts the recorder if the environment asks for it, and hooks `device`.
/// Called right after the device was made.
pub(crate) fn from_env(device: &ID3D12Device) {
    let Some(settings) = Settings::from_env() else {
        return;
    };
    match start(settings, device) {
        Ok(folder) => tracing::info!(folder = %folder.display(), "frame recorder on"),
        Err(e) => tracing::warn!(error = %e, "frame recorder not started"),
    }
}

/// Starts the recorder (once a process) and hooks `device`, which must have
/// made nothing the frame will use. Where the capture will be.
pub fn start(settings: Settings, device: &ID3D12Device) -> std::io::Result<PathBuf> {
    let r = Recorder::new(settings)?;
    let folder = r.folder.clone();
    if RECORDER.set(r).is_err() {
        return Err(std::io::Error::other("the recorder is already on"));
    }
    let r = recorder().ok_or_else(|| std::io::Error::other("no recorder"))?;
    *lock(&r.device) = Some(device.clone());
    r.arm(r.settings.always);
    // The newer interfaces may be other pointers (they are the same one
    // without the debug layer).
    let mut all = vec![device.as_raw()];
    let mut more: Vec<IUnknown> = Vec::new();
    for iid in [
        ID3D12Device1::IID,
        ID3D12Device2::IID,
        ID3D12Device3::IID,
        ID3D12Device4::IID,
        ID3D12Device5::IID,
        ID3D12Device8::IID,
        ID3D12Device10::IID,
        ID3D12Device11::IID,
        ID3D12Device13::IID,
    ] {
        if let Some(p) = query(device.as_raw(), &iid) {
            all.push(p.as_raw());
            more.push(p);
        }
    }
    for p in all {
        // SAFETY: a live device; the entries below are of their methods'
        // types (the compiler checks them).
        unsafe { hook::install(p, std::ptr::null(), device_table) };
    }
    Ok(folder)
}

/// Unhooks `device` (tests).
pub fn unhook(device: &ID3D12Device) {
    // SAFETY: a live device, used by no other thread (the caller's word).
    unsafe { hook::remove(device.as_raw()) };
}

/// The object's interface `iid`.
pub(crate) fn query(p: Ptr, iid: &GUID) -> Option<IUnknown> {
    let object = borrow::<IUnknown>(p);
    let mut out = std::ptr::null_mut();
    // SAFETY: a live COM object.
    unsafe {
        object.query(iid, &mut out).ok().ok()?;
        (!out.is_null()).then(|| IUnknown::from_raw(out))
    }
}

/// Names an object for reports.
pub fn name(object: &impl Interface, text: &str) {
    if let Some(r) = recorder() {
        r.name(object.as_raw(), text);
    }
}

/// At the end of a frame, before the swap chain's present: `texture`, in
/// `state`, is shown.
pub fn present(texture: &ID3D12Resource, state: D3D12_RESOURCE_STATES) {
    if let Some(r) = recorder() {
        snap::present(r, texture, state.0 as u32);
    }
}

/// Where the capture is, once it is done.
pub fn finished() -> Option<PathBuf> {
    let r = recorder()?;
    lock(&r.submits).done().then(|| r.folder.clone())
}

pub(crate) fn device_table(t: &mut [usize; hook::SLOTS]) {
    set!(t, ID3D12Device_Vtbl.CreateCommandQueue = create_queue);
    set!(
        t,
        ID3D12Device_Vtbl.CreateGraphicsPipelineState = create_graphics
    );
    set!(
        t,
        ID3D12Device_Vtbl.CreateComputePipelineState = create_compute
    );
    set!(t, ID3D12Device_Vtbl.CreateCommandList = create_list);
    set!(
        t,
        ID3D12Device_Vtbl.CreateDescriptorHeap = create_descriptors
    );
    set!(t, ID3D12Device_Vtbl.CreateRootSignature = create_root);
    set!(t, ID3D12Device_Vtbl.CreateConstantBufferView = create_cbv);
    set!(t, ID3D12Device_Vtbl.CreateShaderResourceView = create_srv);
    set!(t, ID3D12Device_Vtbl.CreateUnorderedAccessView = create_uav);
    set!(t, ID3D12Device_Vtbl.CreateRenderTargetView = create_rtv);
    set!(t, ID3D12Device_Vtbl.CreateDepthStencilView = create_dsv);
    set!(t, ID3D12Device_Vtbl.CreateSampler = create_sampler);
    set!(t, ID3D12Device_Vtbl.CopyDescriptors = copy_descriptors);
    set!(
        t,
        ID3D12Device_Vtbl.CopyDescriptorsSimple = copy_descriptors_simple
    );
    set!(
        t,
        ID3D12Device_Vtbl.CreateCommittedResource = create_committed
    );
    set!(t, ID3D12Device_Vtbl.CreateHeap = create_heap);
    set!(t, ID3D12Device_Vtbl.CreatePlacedResource = create_placed);
    set!(t, ID3D12Device_Vtbl.CreateQueryHeap = create_queries);
    set!(
        t,
        ID3D12Device_Vtbl.CreateCommandSignature = create_signature
    );
    set!(t, ID3D12Device1_Vtbl.CreatePipelineLibrary = create_library);
    set!(t, ID3D12Device2_Vtbl.CreatePipelineState = create_stream);
    let _ = device_rest(t);
}

pub(crate) fn device_rest(t: &mut [usize; hook::SLOTS]) -> &'static [(usize, &'static str)] {
    not_recorded!(t, DEVICE, NAMES:
        ID3D12Device_Vtbl.CreateReservedResource,
        ID3D12Device_Vtbl.OpenSharedHandle,
        ID3D12Device4_Vtbl.CreateCommandList1,
        ID3D12Device4_Vtbl.CreateCommittedResource1,
        ID3D12Device4_Vtbl.CreateHeap1,
        ID3D12Device4_Vtbl.CreateReservedResource1,
        ID3D12Device5_Vtbl.CreateStateObject,
        ID3D12Device8_Vtbl.CreateCommittedResource2,
        ID3D12Device8_Vtbl.CreatePlacedResource1,
        ID3D12Device8_Vtbl.CreateSamplerFeedbackUnorderedAccessView,
        ID3D12Device10_Vtbl.CreateCommittedResource3,
        ID3D12Device10_Vtbl.CreatePlacedResource2,
        ID3D12Device10_Vtbl.CreateReservedResource2,
        ID3D12Device11_Vtbl.CreateSampler2,
    );
    NAMES
}

pub(crate) fn queue_table(t: &mut [usize; hook::SLOTS]) {
    set!(t, ID3D12CommandQueue_Vtbl.ExecuteCommandLists = execute);
    let _ = queue_rest(t);
}

pub(crate) fn queue_rest(t: &mut [usize; hook::SLOTS]) -> &'static [(usize, &'static str)] {
    not_recorded!(t, QUEUE, NAMES:
        ID3D12CommandQueue_Vtbl.UpdateTileMappings,
        ID3D12CommandQueue_Vtbl.CopyTileMappings,
        ID3D12CommandQueue_Vtbl.Wait,
    );
    NAMES
}

pub(crate) fn library_table(t: &mut [usize; hook::SLOTS]) {
    set!(
        t,
        ID3D12PipelineLibrary_Vtbl.LoadGraphicsPipeline = load_graphics
    );
    set!(
        t,
        ID3D12PipelineLibrary_Vtbl.LoadComputePipeline = load_compute
    );
    set!(t, ID3D12PipelineLibrary1_Vtbl.LoadPipeline = load_stream);
}

pub(crate) fn list_table(t: &mut [usize; hook::SLOTS]) {
    set!(t, ID3D12GraphicsCommandList_Vtbl.Close = list_close);
    set!(t, ID3D12GraphicsCommandList_Vtbl.Reset = list_reset);
    set!(t, ID3D12GraphicsCommandList_Vtbl.DrawInstanced = draw);
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.DrawIndexedInstanced = draw_indexed
    );
    set!(t, ID3D12GraphicsCommandList_Vtbl.Dispatch = dispatch);
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.CopyBufferRegion = copy_buffer
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.CopyTextureRegion = copy_texture
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.CopyResource = copy_resource
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.ResolveSubresource = resolve
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.IASetPrimitiveTopology = topology
    );
    set!(t, ID3D12GraphicsCommandList_Vtbl.RSSetViewports = viewports);
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.RSSetScissorRects = scissors
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.OMSetBlendFactor = blend_factor
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.OMSetStencilRef = stencil_ref
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetPipelineState = set_pipeline
    );
    set!(t, ID3D12GraphicsCommandList_Vtbl.ResourceBarrier = barrier);
    set!(t, ID3D12GraphicsCommandList7_Vtbl.Barrier = enhanced_barrier);
    set!(t, ID3D12GraphicsCommandList_Vtbl.ClearUnorderedAccessViewFloat = clear_uav_float);
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetDescriptorHeaps = set_heaps
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetComputeRootSignature = root_compute
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetGraphicsRootSignature = root_graphics
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetComputeRootDescriptorTable = table_compute
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetGraphicsRootDescriptorTable = table_graphics
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetComputeRoot32BitConstant = constant_compute
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetGraphicsRoot32BitConstant = constant_graphics
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetComputeRoot32BitConstants = constants_compute
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetGraphicsRoot32BitConstants = constants_graphics
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetComputeRootConstantBufferView = cbv_compute
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetGraphicsRootConstantBufferView = cbv_graphics
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetComputeRootShaderResourceView = srv_compute
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetGraphicsRootShaderResourceView = srv_graphics
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetComputeRootUnorderedAccessView = uav_compute
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.SetGraphicsRootUnorderedAccessView = uav_graphics
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.IASetIndexBuffer = index_buffer
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.IASetVertexBuffers = vertex_buffers
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.OMSetRenderTargets = targets
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.ClearDepthStencilView = clear_depth
    );
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.ClearRenderTargetView = clear_target
    );
    set!(t, ID3D12GraphicsCommandList_Vtbl.DiscardResource = discard);
    set!(t, ID3D12GraphicsCommandList_Vtbl.BeginQuery = begin_query);
    set!(t, ID3D12GraphicsCommandList_Vtbl.EndQuery = end_query);
    set!(
        t,
        ID3D12GraphicsCommandList_Vtbl.ResolveQueryData = resolve_query
    );
    set!(t, ID3D12GraphicsCommandList_Vtbl.ExecuteIndirect = indirect);
    set!(
        t,
        ID3D12GraphicsCommandList1_Vtbl.ResolveSubresourceRegion = resolve_region
    );
    set!(
        t,
        ID3D12GraphicsCommandList1_Vtbl.OMSetDepthBounds = depth_bounds
    );
    set!(
        t,
        ID3D12GraphicsCommandList2_Vtbl.WriteBufferImmediate = write_immediate
    );
    set!(
        t,
        ID3D12GraphicsCommandList6_Vtbl.DispatchMesh = dispatch_mesh
    );
    let _ = list_rest(t);
}

pub(crate) fn list_rest(t: &mut [usize; hook::SLOTS]) -> &'static [(usize, &'static str)] {
    not_recorded!(t, LIST, NAMES:
        ID3D12GraphicsCommandList_Vtbl.ClearState,
        ID3D12GraphicsCommandList_Vtbl.CopyTiles,
        ID3D12GraphicsCommandList_Vtbl.ExecuteBundle,
        ID3D12GraphicsCommandList_Vtbl.SOSetTargets,
        ID3D12GraphicsCommandList_Vtbl.ClearUnorderedAccessViewUint,
        ID3D12GraphicsCommandList_Vtbl.SetPredication,
        ID3D12GraphicsCommandList1_Vtbl.AtomicCopyBufferUINT,
        ID3D12GraphicsCommandList1_Vtbl.AtomicCopyBufferUINT64,
        ID3D12GraphicsCommandList1_Vtbl.SetSamplePositions,
        ID3D12GraphicsCommandList1_Vtbl.SetViewInstanceMask,
        ID3D12GraphicsCommandList3_Vtbl.SetProtectedResourceSession,
        ID3D12GraphicsCommandList4_Vtbl.BeginRenderPass,
        ID3D12GraphicsCommandList4_Vtbl.EndRenderPass,
        ID3D12GraphicsCommandList4_Vtbl.InitializeMetaCommand,
        ID3D12GraphicsCommandList4_Vtbl.ExecuteMetaCommand,
        ID3D12GraphicsCommandList4_Vtbl.BuildRaytracingAccelerationStructure,
        ID3D12GraphicsCommandList4_Vtbl.EmitRaytracingAccelerationStructurePostbuildInfo,
        ID3D12GraphicsCommandList4_Vtbl.CopyRaytracingAccelerationStructure,
        ID3D12GraphicsCommandList4_Vtbl.SetPipelineState1,
        ID3D12GraphicsCommandList4_Vtbl.DispatchRays,
        ID3D12GraphicsCommandList5_Vtbl.RSSetShadingRate,
        ID3D12GraphicsCommandList5_Vtbl.RSSetShadingRateImage,
        ID3D12GraphicsCommandList8_Vtbl.OMSetFrontAndBackStencilRef,
        ID3D12GraphicsCommandList9_Vtbl.RSSetDepthBias,
        ID3D12GraphicsCommandList9_Vtbl.IASetIndexBufferStripCutValue,
        ID3D12GraphicsCommandList10_Vtbl.SetProgram,
        ID3D12GraphicsCommandList10_Vtbl.DispatchGraph,
    );
    NAMES
}

/// How often each method that is not recorded was called so far.
pub(super) fn not_recorded_calls() -> Vec<(String, u64)> {
    let mut t = [0; hook::SLOTS];
    let mut all = Vec::new();
    for (class, of, names) in [
        (hook::LIST, "command list", list_rest(&mut t)),
        (hook::DEVICE, "device", device_rest(&mut t)),
        (hook::QUEUE, "queue", queue_rest(&mut t)),
    ] {
        for &(slot, name) in names {
            let what = match (class, name) {
                // Submissions are in order anyway: the replay has one queue.
                (hook::QUEUE, "Wait") => {
                    "waits of the drawing queue (the swap chain makes some) are not replayed"
                        .to_owned()
                }
                _ => format!("{of} method {name} is not recorded, and was called"),
            };
            all.push((what, hook::count(class, slot)));
        }
    }
    all
}

/// The recorder, for a call that is the host layer's and not our own, which
/// succeeded.
pub(crate) fn made(hr: HRESULT, out: Out) -> Option<(&'static Recorder, Ptr)> {
    if hr.is_err() || out.is_null() || ours() {
        return None;
    }
    // SAFETY: the call's answer.
    let p = unsafe { *out };
    (!p.is_null()).then_some(())?;
    Some((recorder()?, p))
}

pub(crate) unsafe extern "system" fn create_queue(
    this: Ptr,
    desc: *const D3D12_COMMAND_QUEUE_DESC,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: the caller's arguments, passed on; then a new queue no other
    // thread knows.
    unsafe {
        let hr = own!(this, ID3D12Device_Vtbl.CreateCommandQueue)(this, desc, iid, out);
        if let Some((r, p)) = made(hr, out) {
            let kind = (*desc).Type.0;
            let state = Box::leak(Box::new(QueueState { kind }));
            hook::install(p, (&raw const *state).cast(), queue_table);
            lock(&r.queues).push((ID3D12CommandQueue::clone(&borrow(p)), kind));
        }
        hr
    }
}

pub(crate) unsafe extern "system" fn create_list(
    this: Ptr,
    nodes: u32,
    kind: D3D12_COMMAND_LIST_TYPE,
    allocator: Ptr,
    pso: Ptr,
    iid: *const GUID,
    out: Out,
) -> HRESULT {
    // SAFETY: as above.
    unsafe {
        let hr = own!(this, ID3D12Device_Vtbl.CreateCommandList)(
            this, nodes, kind, allocator, pso, iid, out,
        );
        if let Some((r, p)) = made(hr, out) {
            let state = Arc::new(ListState {
                kind: kind.0,
                inner: Mutex::default(),
            });
            // Every interface of it we hook, and the one it is submitted as.
            static ONE: OnceLock<bool> = OnceLock::new();
            let iids = [
                ID3D12CommandList::IID,
                ID3D12GraphicsCommandList1::IID,
                ID3D12GraphicsCommandList2::IID,
                ID3D12GraphicsCommandList4::IID,
                ID3D12GraphicsCommandList6::IID,
            ];
            let same = *ONE.get_or_init(|| {
                iids.iter()
                    .all(|iid| query(p, iid).is_none_or(|q| q.as_raw() == p))
            });
            let mut all = vec![p];
            if !same {
                all.extend(
                    iids.iter()
                        .filter_map(|iid| query(p, iid))
                        .map(|q| q.as_raw()),
                );
            }
            {
                let mut inner = lock(&state.inner);
                inner.whole =
                    r.armed.load(Ordering::SeqCst) && kind == D3D12_COMMAND_LIST_TYPE_DIRECT;
                begin(&mut inner, r, pso);
            }
            for q in all {
                // The state's address is kept for good, as the table is.
                hook::install(q, Arc::into_raw(state.clone()).cast(), list_table);
                write(&r.lists).insert(q as usize, state.clone());
                r.tell_gone(
                    &*borrow::<ID3D12CommandList>(q),
                    Gone::List { ptr: q as usize },
                );
            }
        }
        hr
    }
}
