use super::*;

impl HwRtManager {
pub fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
    let device5: ID3D12Device5 = device.cast()?;
    let code = crate::host::compile(REMAP_HLSL, s!("remap"), s!("cs_5_1"))?;
    // SAFETY: compiled shader carries its own root signature.
    let (remap_root, remap_pso) = unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &code)?;
        let pso: ID3D12PipelineState =
            device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })?;
        (root, pso)
    };
    let clamp_code = crate::host::compile(SANITIZE_HLSL, s!("clamp_ib"), s!("cs_5_1"))?;
    let copy_code = crate::host::compile(SANITIZE_HLSL, s!("copy_vb"), s!("cs_5_1"))?;
    // SAFETY: compiled shaders carrying the same root signature.
    let (sanitize_root, clamp_ib_pso, copy_vb_pso) = unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &clamp_code)?;
        let pso = |code: &[u8]| -> windows::core::Result<ID3D12PipelineState> {
            device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })
        };
        let clamp = pso(&clamp_code)?;
        let copy = pso(&copy_code)?;
        (root, clamp, copy)
    };
    let inactive = {
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: plain upload buffer creation, filled once through a map.
        unsafe {
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_UPLOAD,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: 256,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut res,
            )?;
            let buffer = res.ok_or_else(windows::core::Error::empty)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut ptr))?;
            // NaN everywhere: nine vertex components, then the box.
            std::slice::from_raw_parts_mut(ptr.cast::<u32>(), 64).fill(NAN_BITS);
            buffer.Unmap(0, None);
            buffer
        }
    };

    // Build one valid 0-instance empty TLAS so unbound/missing TLAS slots
    // cleanly miss every ray without page faulting.
    let empty_tlas = Self::build_empty_tlas(device, &device5)?;
    let postbuild = create_default_buffer(
        device,
        4096,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    )?;
    let stats = create_default_buffer(
        device,
        256,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    )?;
    let stats_rb = {
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: plain readback buffer creation + persistent map.
        let ok = unsafe {
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_READBACK,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: 256,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut res,
            )
        }
        .is_ok();
        if ok && let Some(rb) = res {
            let mut ptr = std::ptr::null_mut();
            // SAFETY: valid readback buffer mapping.
            if unsafe { rb.Map(0, None, Some(&mut ptr)) }.is_ok() && !ptr.is_null() {
                Some((rb, ptr.cast::<u32>() as *const u32))
            } else {
                None
            }
        } else {
            None
        }
    };

    tracing::info!(
        tier = raytracing_tier(device).0,
        empty_tlas = format_args!("{:#x}", empty_tlas.gpu_va),
        "hardware DXR 1.1 RT manager initialized (VICTORY_HW_RT=1)"
    );

    Ok(HwRtManager {
        device: device.clone(),
        device5,
        remap_root,
        remap_pso,
        sanitize_root,
        clamp_ib_pso,
        copy_vb_pso,
        inactive,
        leases: Mutex::new(LeasePool::new()),
        empty_tlas,
        as_map: RwLock::new(HashMap::new()),
        as_map_version: AtomicU64::new(1),
        blas_table: Mutex::new(CachedBlasTable::default()),
        decoded_ibs: RwLock::new(HashMap::new()),
        validated_ibs: RwLock::new(HashMap::new()),
        pool: Mutex::new(ScratchPool {
            postbuild,
            stats,
            stats_rb,
        }),
        queue: Mutex::new(BlasQueue { budget: Budget::new(CAPS), waiting: Backlog::new() }),
        lru: Mutex::new(BlasLru::new(BLAS_KEEP_FRAMES)),
        readbacks: Mutex::new(LeasePool::new()),
        blas_budget: Mutex::new((BLAS_BUDGET_LEAST, u64::MAX)),
    })
}

pub fn build_empty_tlas(
    device: &ID3D12Device,
    device5: &ID3D12Device5,
) -> windows::core::Result<Arc<HostAs>> {
    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
        NumDescs: 0,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            InstanceDescs: 0,
        },
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid inputs and out pointer.
    unsafe { device5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
    let size = info.ResultDataMaxSizeInBytes.max(256);
    let buffer = create_default_buffer(
        device,
        size,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
    )?;
    let scratch = create_default_buffer(
        device,
        info.ScratchDataSizeInBytes.max(256),
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    )?;
    // SAFETY: one-shot build of empty TLAS on a temporary direct queue.
    let gpu_va = unsafe {
        let gpu_va = buffer.GetGPUVirtualAddress();
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        })?;
        let alloc: ID3D12CommandAllocator =
            device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
        let list: ID3D12GraphicsCommandList4 =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
        list.BuildRaytracingAccelerationStructure(
            &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                DestAccelerationStructureData: gpu_va,
                Inputs: inputs,
                SourceAccelerationStructureData: 0,
                ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
            },
            None,
        );
        list.Close()?;
        let cl: ID3D12CommandList = list.cast()?;
        queue.ExecuteCommandLists(&[Some(cl)]);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        queue.Signal(&fence, 1)?;
        while fence.GetCompletedValue() < 1 {
            std::thread::yield_now();
        }
        gpu_va
    };
    STATS[14].fetch_add(size, Ordering::Relaxed);
    Ok(Arc::new(HostAs {
        kind: AsKind::Tlas,
        buffer,
        gpu_va,
        size,
        allow_update: false,
        base_flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0,
        update_scratch: 0,
        geom_keys: Vec::new(),
        num_descs: 0,
        refs: Mutex::new(None),
        memory: None,
    }))
}

/// A piece of card memory of at least `bytes` (unordered access, as a
/// build's scratch and the instance remap's output need) that only
/// `list` uses until it is reset after its last execution
/// ([`LeasePool`]): its buffer and its GPU address.
pub fn lease(&self, list: &HostList, bytes: u64) -> Option<(ID3D12Resource, u64)> {
    let bucket = LeasePool::<ID3D12Resource>::bucket(bytes);
    let spare = self.leases.lock().unwrap_or_else(|e| e.into_inner()).take(bucket);
    let buffer = match spare {
        Some(buffer) => buffer,
        None => {
            let made = create_default_buffer(
                &self.device,
                bucket,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )
            .ok()?;
            SANITY[4].fetch_add(1, Ordering::Relaxed);
            SANITY[5].fetch_add(bucket, Ordering::Relaxed);
            made
        }
    };
    // SAFETY: live resource.
    let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
    list.hold(Box::new(Lease { buffer: Some(buffer.clone()), bucket }));
    Some((buffer, gpu_va))
}

/// A readback buffer of at least `bytes` (copy destination) for one
/// [`Feedback`], which gives it back: its buffer and size.
pub fn readback(&self, bytes: u64) -> Option<(ID3D12Resource, u64)> {
    let bucket = LeasePool::<ID3D12Resource>::bucket(bytes);
    if let Some(buffer) = self.readbacks.lock().unwrap_or_else(|e| e.into_inner()).take(bucket) {
        return Some((buffer, bucket));
    }
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: plain readback buffer creation.
    unsafe {
        self.device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: bucket,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut res,
        )
    }
    .ok()?;
    res.map(|r| (r, bucket))
}

/// The BLAS budget (#3706): [`blas_budget`] of the card's local budget,
/// looked at every [`BUDGET_LOOK_FRAMES`] frames.
pub fn blas_budget_now(&self, frame: u64) -> u64 {
    let mut b = self.blas_budget.lock().unwrap_or_else(|e| e.into_inner());
    if b.1 == u64::MAX || frame.saturating_sub(b.1) >= BUDGET_LOOK_FRAMES {
        if let Some([local, ..]) = host().and_then(|h| h.video_memory()) {
            b.0 = blas_budget(local);
        }
        b.1 = frame;
        LRU[4].store(b.0, Ordering::Relaxed);
    }
    b.0
}

/// Past the BLAS budget, the least recently named BLASes go from the
/// lookup table, down to [`BLAS_EVICT_DOWN_TO`] percent of it (#3706).
/// Their memory stays while a TLAS or a list in flight holds it
/// ([`BlasMemory`]); named again, they are built again (`blas_work`).
/// Never one waiting, nor one without a request to build it from.
pub fn evict_over_budget(&self, frame: u64, waiting: &std::collections::HashSet<u64>) {
    let budget = self.blas_budget_now(frame);
    let live: Vec<LiveBlas> = {
        let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
        let mut by_buffer: HashMap<usize, LiveBlas> = HashMap::new();
        for (&key, entry) in map.iter() {
            if entry.kind != AsKind::Blas || key == 0 {
                continue;
            }
            by_buffer
                .entry(Arc::as_ptr(entry) as usize)
                .or_insert_with(|| LiveBlas { keys: Vec::new(), bytes: entry.size })
                .keys
                .push(key);
        }
        by_buffer.into_values().collect()
    };
    let total: u64 = live.iter().map(|b| b.bytes).sum();
    if total <= budget {
        return;
    }
    let excess = total - budget / 100 * BLAS_EVICT_DOWN_TO;
    let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
    let victims = lru.victims(frame, &live, excess, BLAS_EVICT_PER_FRAME, |k| waiting.contains(&k));
    if victims.is_empty() {
        return;
    }
    let mut map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
    let mut gone = Vec::new();
    for i in victims {
        let b = &live[i];
        let mut bytes = 0;
        for &key in &b.keys {
            if let Some(entry) = map.get(&key)
                && entry.kind == AsKind::Blas
            {
                if let Some(m) = &entry.memory {
                    m.evicted.store(true, Ordering::Relaxed);
                }
                bytes = entry.size;
                gone.push(map.remove(&key));
                lru.evict(key);
                LRU[0].fetch_add(1, Ordering::Relaxed);
            }
        }
        LRU[1].fetch_add(bytes, Ordering::Relaxed);
    }
    drop(map);
    drop(lru);
    self.as_map_version.fetch_add(1, Ordering::Release);
    // (Dropped out of the locks: each structure retires past the fences.)
    drop(gone);
}

/// `bytes` of [`Work`] (16-byte aligned): a new piece when the one being
/// filled is full. Its GPU address.
pub fn work(&self, list: &HostList, work: &mut Work, bytes: u64) -> Option<u64> {
    let bytes = bytes.next_multiple_of(16);
    if let Some((buffer, va, cap)) = &work.piece
        && work.used + bytes <= *cap
    {
        let (buffer, at) = (buffer.clone(), va + work.used);
        work.used += bytes;
        if !work.touched.iter().any(|b| b.as_raw() == buffer.as_raw()) {
            work.touched.push(buffer);
        }
        return Some(at);
    }
    let size = bytes.max(4 << 20);
    let (buffer, va) = self.lease(list, size)?;
    work.piece = Some((buffer.clone(), va, LeasePool::<ID3D12Resource>::bucket(size)));
    work.used = bytes;
    work.touched.push(buffer);
    Some(va)
}

/// One of `SANITIZE_HLSL`'s copies: `count` threads from `src` (any
/// 4-byte aligned card address) to `dst` (16-byte aligned).
#[allow(clippy::too_many_arguments)]
pub fn sanitize(
    &self,
    list4: &ID3D12GraphicsCommandList4,
    pso: &ID3D12PipelineState,
    src: u64,
    dst: u64,
    count: u32,
    limit: u32,
    mode: u32,
) {
    let params: [u32; 4] = [count, limit, (src & 15) as u32, mode];
    // SAFETY: open list; the source is a shadow kept on the list, the
    // destination a lease it holds; the title's binding is set again
    // after it (`bound`).
    unsafe {
        list4.SetComputeRootSignature(&self.sanitize_root);
        list4.SetPipelineState(pso);
        list4.SetComputeRoot32BitConstants(0, 4, params.as_ptr().cast(), 0);
        list4.SetComputeRootShaderResourceView(1, src & !15);
        list4.SetComputeRootUnorderedAccessView(2, dst);
        list4.Dispatch(count.div_ceil(64), 1, 1);
    }
}

/// A geometry that cannot be given, inactive in its place (NaN vertices
/// or box), so the geometries after it keep their `GeometryIndex`.
pub fn inactive_geometry(&self, triangles: bool, flags: u32) -> D3D12_RAYTRACING_GEOMETRY_DESC {
    SANITY[2].fetch_add(1, Ordering::Relaxed);
    // SAFETY: live resource.
    let at = unsafe { self.inactive.GetGPUVirtualAddress() };
    if triangles {
        D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(flags as i32),
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    Transform3x4: 0,
                    IndexFormat: DXGI_FORMAT_UNKNOWN,
                    VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                    IndexCount: 0,
                    VertexCount: 3,
                    IndexBuffer: 0,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: at, StrideInBytes: 12 },
                },
            },
        }
    } else {
        D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(flags as i32),
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                AABBs: D3D12_RAYTRACING_GEOMETRY_AABBS_DESC {
                    AABBCount: 1,
                    AABBs: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: at + 64, StrideInBytes: 24 },
                },
            },
        }
    }
}

/// Allocates or reuses a `HostAs` buffer for `console_va`.
/// Never overwrites a buffer shared with a compacted/cloned copy
/// (`Arc::strong_count > 1`).
#[allow(clippy::too_many_arguments)]
pub fn alloc_or_reuse_as(
    &self,
    console_va: u64,
    kind: AsKind,
    size: u64,
    allow_update: bool,
    base_flags: i32,
    update_scratch: u64,
    geom_keys: Vec<GeomKey>,
    num_descs: u32,
    force_new: bool,
) -> Option<Arc<HostAs>> {
    let need = size.max(256).next_multiple_of(256);
    if !force_new {
        let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&console_va)
            && existing.kind == kind
            && existing.size >= need
            && (kind == AsKind::Tlas
                || (existing.allow_update == allow_update
                    && existing.base_flags == base_flags
                    && existing.update_scratch == update_scratch
                    && existing.num_descs == num_descs
                    && existing.geom_keys == geom_keys))
            && Arc::strong_count(existing) == 1
        {
            return Some(existing.clone());
        }
    }
    // Round TLAS capacity up to a power of two so per-frame instance count
    // fluctuations reuse the same VRAM buffer and host GPU VA in place.
    let alloc_size = if kind == AsKind::Tlas {
        need.next_power_of_two().max(4096)
    } else {
        need
    };
    let buffer = create_default_buffer(
        &self.device,
        alloc_size,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
    )
    .ok()?;
    // SAFETY: live resource.
    let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
    STATS[14].fetch_add(alloc_size, Ordering::Relaxed);
    let entry = Arc::new(HostAs {
        kind,
        buffer,
        gpu_va,
        size: alloc_size,
        allow_update,
        base_flags,
        update_scratch,
        geom_keys,
        num_descs,
        refs: Mutex::new(None),
        memory: (kind == AsKind::Blas).then(|| Arc::new(BlasMemory::new(alloc_size, &LEDGER))),
    });
    {
        let mut map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
        map.insert(console_va, entry.clone());
    }
    if kind == AsKind::Blas {
        self.as_map_version.fetch_add(1, Ordering::Release);
    } else {
        crate::descriptor::refresh_tlas_views(console_va, entry.gpu_va, &entry.buffer);
    }
    Some(entry)
}

/// Populates `dst_ptr` (write-combined `UPLOAD` buffer of `cap` `[u64; 2]`
/// slots) with a linear-probing `console_blas_va -> host_blas_va` hash
/// table. Rebuilds the table in cached CPU RAM only when `as_map_version`
/// changes, then issues one sequential write-only `memcpy` into WC memory.
/// The BLASes the table names ([`BlasRefs`]).
pub fn fill_blas_table(&self, cap: u32, dst_ptr: *mut [u64; 2]) -> Arc<BlasRefs> {
    let ver = self.as_map_version.load(Ordering::Acquire);
    let mut cached = self.blas_table.lock().unwrap_or_else(|e| e.into_inner());
    if cached.version != ver
        || cached.cap != cap
        || cached.entries.len() != cap as usize
        || cached.refs.is_none()
    {
        // Those waiting for their build, and those evicted (#3706):
        // host address 0, masked; an evicted one named is marked, and
        // built again.
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let mut waiting: std::collections::HashSet<u64> = queue.waiting.keys().collect();
        waiting.extend(self.lru.lock().unwrap_or_else(|e| e.into_inner()).evicted.keys().copied());
        drop(queue);
        let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
        let mut live = Vec::new();
        let mut entries_of = Vec::new();
        for (&c_va, entry) in map.iter() {
            if entry.kind == AsKind::Blas && c_va != 0 {
                live.push((c_va, entry.gpu_va));
                entries_of.push(entry);
            }
        }
        let (entries, named) = table_entries(cap, &live, &waiting);
        let mut held = Vec::with_capacity(named.len());
        let mut memory = Vec::with_capacity(named.len());
        for i in named {
            held.push(entries_of[i].buffer.clone());
            if let Some(m) = &entries_of[i].memory {
                memory.push(m.clone());
            }
        }
        drop(entries_of);
        drop(map);
        let slots = entries.iter().map(|e| e[0]).collect();
        cached.entries = entries;
        cached.version = ver;
        cached.cap = cap;
        // The snapshot it replaces may still be held by TLASes: retired
        // with them.
        if let Some(old) = cached.refs.replace(Arc::new(BlasRefs { held, memory, slots })) {
            retire(old);
        }
    }
    // SAFETY: `dst_ptr` points to `cap` writable `[u64; 2]` slots from `plane_upload`.
    unsafe {
        std::ptr::copy_nonoverlapping(cached.entries.as_ptr(), dst_ptr, cap as usize);
    }
    cached.refs.clone().unwrap_or_default()
}

/// Looks up or decodes a title meshlet index buffer (`IndexFormat == 53`)
/// into a cached host `UPLOAD` buffer (in system RAM under `no_upload_hvv`),
/// avoiding repeated CPU decodes on per-frame skinned BLAS updates.
pub fn cached_meshlet_ib(
    &self,
    list: &HostList,
    ib_va: u64,
    icount: u32,
    vertex_count: u32,
    flip_winding: bool,
) -> Option<(u64, u32)> {
    let key = (ib_va & !3, icount, vertex_count, flip_winding);
    {
        let cache = self.decoded_ibs.read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(&key) {
            list.keep(&entry.buffer);
            return Some((entry.gpu_va, entry.icount));
        }
    }
    let mut bytes = Vec::new();
    let (_, decoded_icount) =
        decode_title_meshlet_ib(ib_va, icount, vertex_count, flip_winding, &mut bytes)?;
    STATS[15].fetch_add(bytes.len() as u64, Ordering::Relaxed);
    let width = (bytes.len() as u64).max(256).next_multiple_of(256);
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: plain committed UPLOAD buffer creation + one-shot fill + Unmap.
    let entry = unsafe {
        self.device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_UPLOAD,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: width,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut res,
            )
            .ok()?;
        let buffer = res?;
        let mut ptr = std::ptr::null_mut();
        buffer.Map(0, None, Some(&mut ptr)).ok()?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
        buffer.Unmap(0, None);
        let gpu_va = buffer.GetGPUVirtualAddress();
        Arc::new(DecodedIb {
            buffer,
            gpu_va,
            icount: decoded_icount,
        })
    };
    list.keep(&entry.buffer);
    let ret = (entry.gpu_va, entry.icount);
    let mut cache = self.decoded_ibs.write().unwrap_or_else(|e| e.into_inner());
    cache.insert(key, entry);
    STATS[9].fetch_add(1, Ordering::Relaxed);
    Some(ret)
}

pub fn emit_blas_wave(
    &self,
    list: &HostList,
    list4: &ID3D12GraphicsCommandList4,
    wave: &mut Vec<ReadyBlas<'_>>,
    wave_scratch: u64,
) {
    if wave.is_empty() {
        return;
    }
    // The wave's own scratch: no other list, nor another execution of
    // this one in flight, builds in it.
    let Some((_, scratch_base)) = self.lease(list, wave_scratch) else {
        wave.clear();
        return;
    };
    let uav_barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        ..Default::default()
    };

    for r in wave.iter() {
        list.keep(&r.dest_as.buffer);
        if let Some(ref src) = r.src_as {
            list.keep(&src.buffer);
        }
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            Flags: r.flags,
            NumDescs: r.geoms.len() as u32,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                pGeometryDescs: r.geoms.as_ptr(),
            },
        };


        // SAFETY: open list, live resources kept on `list`, disjoint scratch slices.
        unsafe {
            list4.BuildRaytracingAccelerationStructure(
                &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: r.dest_as.gpu_va,
                    Inputs: inputs,
                    SourceAccelerationStructureData: r.source_gpu_va,
                    ScratchAccelerationStructureData: scratch_base + r.scratch_off,
                },
                None,
            );
        }
    }
    // One UAV barrier completes all concurrent BLAS builds/refits in this wave.
    // SAFETY: open list.
    unsafe { list4.ResourceBarrier(&[uav_barrier]) };
    STATS[11].fetch_add(1, Ordering::Relaxed);

    let mut builds = 0u64;
    let mut refits = 0u64;
    let mut fallbacks = 0u64;
    for r in wave.drain(..) {
        if !r.postbuild.is_empty() {
            self.emit_postbuild(list, list4, r.dest_as.gpu_va, r.dest_as.size, r.postbuild);
        }
        if r.is_refit {
            refits += 1;
        } else if r.was_update_req {
            fallbacks += 1;
        } else {
            builds += 1;
        }
    }
    if builds > 0 {
        STATS[0].fetch_add(builds, Ordering::Relaxed);
    }
    if refits > 0 {
        STATS[1].fetch_add(refits, Ordering::Relaxed);
    }
    if fallbacks > 0 {
        STATS[10].fetch_add(fallbacks, Ordering::Relaxed);
    }
}

pub fn flush_blas_batch(
    &self,
    list: &HostList,
    list4: &ID3D12GraphicsCommandList4,
    stage: &mut Vec<u8>,
    prepared: &mut Vec<PreparedBlas<'_>>,
    work: &mut Work,
) {
    if prepared.is_empty() {
        stage.clear();
        return;
    }
    // The sanitised copies, written by `SANITIZE_HLSL` in unordered
    // access, are read by the builds as their inputs: readable for them
    // (the transition waits for the writes), unordered access again after.
    let touched = std::mem::take(&mut work.touched);
    let to_read: Vec<D3D12_RESOURCE_BARRIER> = touched
        .iter()
        .map(|b| {
            crate::host::transition(
                b,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )
        })
        .collect();
    if !to_read.is_empty() {
        // SAFETY: open list, pieces the list holds.
        unsafe { list4.ResourceBarrier(&to_read) };
    }
    self.flush_blas_waves(list, list4, stage, prepared);
    let to_uav: Vec<D3D12_RESOURCE_BARRIER> = touched
        .iter()
        .map(|b| {
            crate::host::transition(
                b,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )
        })
        .collect();
    if !to_uav.is_empty() {
        // SAFETY: as above.
        unsafe { list4.ResourceBarrier(&to_uav) };
    }
}

pub fn flush_blas_waves(
    &self,
    list: &HostList,
    list4: &ID3D12GraphicsCommandList4,
    stage: &mut Vec<u8>,
    prepared: &mut Vec<PreparedBlas<'_>>,
) {
    let stage_base = if !stage.is_empty() {
        let bytes = std::mem::take(stage);
        let len = bytes.len() as u64;
        let Some(buf) = list.plane_upload(len, (0, 0), move |dst| {
            // SAFETY: `plane_upload` allocated `len` writable bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst as *mut u8, bytes.len());
            }
        }) else {
            prepared.clear();
            return;
        };
        list.keep(&buf);
        // SAFETY: live upload buffer kept on `list`.
        unsafe { buf.GetGPUVirtualAddress() }
    } else {
        0
    };

    let uav_barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        ..Default::default()
    };
    // Ensure prior skinning/compute writes to VBs/IBs and prior BLAS builds
    // are visible to this batch.
    // SAFETY: open list.
    unsafe { list4.ResourceBarrier(&[uav_barrier]) };

    const ALLOW_UPDATE: i32 =
        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0;
    const ALLOW_COMPACT: i32 =
        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0;
    const PERFORM_UPDATE: i32 =
        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;
    // Cap per-wave scratch at 32 MiB so huge static rehydrate bursts stay
    // VRAM-friendly while per-frame dynamic refit batches run in 1 wave.
    const MAX_WAVE_SCRATCH: u64 = 32 << 20;

    let refit_on = blas_refit_enabled();
    let mut wave: Vec<ReadyBlas<'_>> = Vec::with_capacity(prepared.len());
    let mut wave_scratch = 0u64;

    for pb in prepared.drain(..) {
        let mut host_geoms = pb.geoms;
        if stage_base != 0 {
            for (gi, kind) in pb.patches {
                // SAFETY: patched entries are always `TRIANGLES` descriptors.
                let tri = unsafe { &mut host_geoms[gi].Anonymous.Triangles };
                match kind {
                    1 => tri.VertexBuffer.StartAddress += stage_base,
                    2 => tri.IndexBuffer += stage_base,
                    3 => tri.Transform3x4 += stage_base,
                    _ => {}
                }
            }
        }
        let geom_keys = geom_keys_from_descs(&host_geoms, &pb.topology);
        // If the title requested PERFORM_UPDATE, ensure ALLOW_UPDATE is set
        // so even a first-time fallback rebuild is refittable on subsequent frames.
        let mut cur_base_flags = pb.flags.0 & !PERFORM_UPDATE;
        if pb.was_update_req {
            cur_base_flags |= ALLOW_UPDATE;
        }

        // Attempt a spec-compliant DXR 1.1 BLAS PERFORM_UPDATE refit when
        // source exists with ALLOW_UPDATE, identical base flags, and exact
        // geometry topology parity (no PrebuildInfo COM call needed!).
        let refit_match: Option<(Arc<HostAs>, Arc<HostAs>, i32, u64)> = if pb.was_update_req
            && refit_on
            && pb.source_va != 0
        {
            enum RefitPlan {
                Ready(Arc<HostAs>, Arc<HostAs>, i32, u64),
                AllocDest(Arc<HostAs>),
                None,
            }
            let plan = {
                let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
                if let Some(src_entry) = map.get(&pb.source_va)
                    && src_entry.kind == AsKind::Blas
                    && src_entry.allow_update
                    && src_entry.update_scratch > 0
                    && (cur_base_flags & !ALLOW_COMPACT)
                        == (src_entry.base_flags & !ALLOW_COMPACT)
                    && src_entry.geom_keys == geom_keys
                {
                    let uf = src_entry.base_flags | PERFORM_UPDATE;
                    let us = src_entry.update_scratch;
                    if pb.dest_va == pb.source_va && Arc::strong_count(src_entry) == 1 {
                        let a = src_entry.clone();
                        RefitPlan::Ready(a.clone(), a, uf, us)
                    } else if let Some(dst_entry) = map.get(&pb.dest_va)
                        && dst_entry.kind == AsKind::Blas
                        && dst_entry.gpu_va != src_entry.gpu_va
                        && dst_entry.size >= src_entry.size
                        && dst_entry.allow_update == src_entry.allow_update
                        && dst_entry.base_flags == src_entry.base_flags
                        && dst_entry.update_scratch == src_entry.update_scratch
                        && dst_entry.geom_keys == src_entry.geom_keys
                        && Arc::strong_count(dst_entry) == 1
                    {
                        RefitPlan::Ready(src_entry.clone(), dst_entry.clone(), uf, us)
                    } else {
                        RefitPlan::AllocDest(src_entry.clone())
                    }
                } else {
                    RefitPlan::None
                }
            };
            match plan {
                RefitPlan::Ready(src_as, dest_as, uf, us) => Some((src_as, dest_as, uf, us)),
                RefitPlan::AllocDest(src_as) => self
                    .alloc_or_reuse_as(
                        pb.dest_va,
                        AsKind::Blas,
                        src_as.size,
                        src_as.allow_update,
                        src_as.base_flags,
                        src_as.update_scratch,
                        src_as.geom_keys.clone(),
                        src_as.num_descs,
                        true,
                    )
                    .map(|dest_as| {
                        let uf = src_as.base_flags | PERFORM_UPDATE;
                        let us = src_as.update_scratch;
                        (src_as, dest_as, uf, us)
                    }),
                RefitPlan::None => None,
            }
        } else {
            None
        };

        let (ready_flags, dest_as, src_as, source_gpu_va, scratch_need, is_refit) =
            if let Some((src_as, dest_as, update_flags, update_scratch)) = refit_match {
                let src_va = src_as.gpu_va;
                (
                    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(update_flags),
                    dest_as,
                    Some(src_as),
                    src_va,
                    update_scratch,
                    true,
                )
            } else {
                let build_flags =
                    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(cur_base_flags);
                let allow_update = (cur_base_flags & ALLOW_UPDATE) != 0;
                let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                    Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
                    Flags: build_flags,
                    NumDescs: host_geoms.len() as u32,
                    DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                    Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                        pGeometryDescs: host_geoms.as_ptr(),
                    },
                };
                let mut info =
                    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
                // SAFETY: valid inputs and out pointer.
                unsafe {
                    self.device5
                        .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info)
                };
                let update_scratch = if allow_update {
                    info.UpdateScratchDataSizeInBytes
                } else {
                    0
                };
                let Some(dest_as) = self.alloc_or_reuse_as(
                    pb.dest_va,
                    AsKind::Blas,
                    info.ResultDataMaxSizeInBytes,
                    allow_update,
                    cur_base_flags,
                    update_scratch,
                    geom_keys,
                    host_geoms.len() as u32,
                    false,
                ) else {
                    continue;
                };
                (
                    build_flags,
                    dest_as,
                    None,
                    0,
                    info.ScratchDataSizeInBytes,
                    false,
                )
            };

        let need_aligned = scratch_need.max(256).next_multiple_of(256);
        let dest_gpu = dest_as.gpu_va;
        let hazard = wave.iter().any(|w| {
            w.dest_as.gpu_va == dest_gpu
                || (source_gpu_va != 0 && w.dest_as.gpu_va == source_gpu_va)
                || (w.source_gpu_va != 0 && w.source_gpu_va == dest_gpu)
        });
        if !wave.is_empty() && (hazard || wave_scratch + need_aligned > MAX_WAVE_SCRATCH) {
            self.emit_blas_wave(list, list4, &mut wave, wave_scratch);
            wave_scratch = 0;
        }
        let scratch_off = wave_scratch;
        wave_scratch += need_aligned;
        wave.push(ReadyBlas {
            was_update_req: pb.was_update_req,
            is_refit,
            flags: ready_flags,
            geoms: host_geoms,
            dest_as,
            src_as,
            source_gpu_va,
            scratch_off,
            postbuild: pb.postbuild,
        });
    }
    self.emit_blas_wave(list, list4, &mut wave, wave_scratch);
}

/// What a BLAS request costs ([`Budget`]): a refit only when its source
/// can be refitted.
pub fn job_of(&self, b: &OwnedBuild) -> BlasJob {
    if b.is_rehydrate {
        return BlasJob::Rehydrate;
    }
    let update = b.flags & D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32 != 0;
    if update && b.source_va != 0 && blas_refit_enabled() {
        let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
        if map.get(&b.source_va).is_some_and(|e| e.kind == AsKind::Blas && e.allow_update) {
            return BlasJob::Refit;
        }
    }
    BlasJob::Build
}

/// The BLAS requests `new` (in the title's order) within the frame's
/// budget, after those waiting from earlier frames (oldest first); the
/// rest waits ([`Backlog`]), its instances masked in the TLAS meanwhile.
/// A request with postbuild info is never deferred (the title reads it).
/// Given in chunks, each behind a DRED marker naming its counts.
pub fn blas_work(&self, list: &HostList, bound: &mut bool, new: Vec<OwnedBuild>) {
    let mut go: Vec<(OwnedBuild, BlasJob, u64)> = Vec::new();
    let frame = crate::frame::current();
    let moved = {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let BlasQueue { budget, waiting } = &mut *q;
        let mut moved = false;
        if let Some((given, deferred)) = budget.roll(frame) {
            BUDGET[6].fetch_max(u64::from(given), Ordering::Relaxed);
            BUDGET[7].fetch_max(u64::from(deferred), Ordering::Relaxed);
            if !waiting.is_empty() {
                BUDGET[3].fetch_add(1, Ordering::Relaxed);
            }
            // Once a frame (#3706): the evicted BLASes an instance named
            // wait for their build again, behind those waiting; then,
            // past the BLAS budget, the least recently named go.
            let wanted = self.lru.lock().unwrap_or_else(|e| e.into_inner()).take_wanted();
            for (key, recipe) in wanted {
                LRU[3].fetch_add(1, Ordering::Relaxed);
                let (job, bytes) = (self.job_of(&recipe), input_bytes(&recipe));
                moved |= waiting.push(key, recipe, job, bytes);
            }
            let held: std::collections::HashSet<u64> = waiting.keys().collect();
            self.evict_over_budget(frame, &held);
        }
        let mut taken: HashMap<u64, usize> = HashMap::new();
        for (key, b, job) in waiting.take(budget) {
            moved = true;
            taken.insert(key, go.len());
            let bytes = input_bytes(&b);
            go.push((b, job, bytes));
        }
        {
            let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
            for b in new.iter().filter(|b| b.dest_va != 0 && !b.is_tlas) {
                lru.asked(b, frame);
            }
        }
        for b in new {
            if b.dest_va == 0 || b.is_tlas {
                continue;
            }
            let (job, bytes) = (self.job_of(&b), input_bytes(&b));
            let key = b.dest_va;
            if let Some(&at) = taken.get(&key) {
                // Taken from the backlog just now: the newer request
                // in its place.
                go[at] = (b, job, bytes);
                continue;
            }
            if waiting.contains(key) {
                if b.postbuild.is_empty() {
                    waiting.push(key, b, job, bytes);
                    continue;
                }
                waiting.remove(key);
                moved = true;
            }
            if !b.postbuild.is_empty() {
                budget.force(job, bytes);
                BUDGET[5].fetch_add(1, Ordering::Relaxed);
                go.push((b, job, bytes));
            } else if budget.admit(job, bytes) {
                go.push((b, job, bytes));
            } else {
                let i = match job {
                    BlasJob::Build => 0,
                    BlasJob::Rehydrate => 1,
                    BlasJob::Refit => 2,
                };
                BUDGET[i].fetch_add(1, Ordering::Relaxed);
                budget.deferred += 1;
                moved |= waiting.push(key, b, job, bytes);
            }
        }
        BUDGET[8].fetch_max(waiting.len() as u64, Ordering::Relaxed);
        {
            let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
            if !lru.rebuilding.is_empty() {
                for (b, ..) in &go {
                    if lru.rebuilding.remove(&b.dest_va) {
                        LRU[2].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        moved
    };
    if moved {
        // The remap table masks those waiting, names those built.
        self.as_map_version.fetch_add(1, Ordering::Release);
    }
    if go.is_empty() {
        return;
    }
    let bytes: Vec<u64> = go.iter().map(|g| g.2).collect();
    let parts = chunks(&bytes, CHUNK_BUILDS, CHUNK_BYTES);
    let count = parts.len();
    let mut go = go.into_iter();
    for (k, r) in parts.into_iter().enumerate() {
        let chunk: Vec<(OwnedBuild, BlasJob, u64)> = go.by_ref().take(r.len()).collect();
        BUDGET[4].fetch_add(1, Ordering::Relaxed);
        // A marker before each chunk (diagnostics, `VICTORY_D3D12_DRED=1`):
        // a device removal among the structure builds names it (#3706).
        #[cfg(feature = "diagnostics")]
        {
            let n = |j: BlasJob| chunk.iter().filter(|c| c.1 == j).count();
            let (builds, rehydrates, refits) = (n(BlasJob::Build), n(BlasJob::Rehydrate), n(BlasJob::Refit));
            let mb = chunk.iter().map(|c| c.2).sum::<u64>() as f64 / (1 << 20) as f64;
            let first = chunk.first().map_or(0, |c| c.0.dest_va);
            list.note_op(|| {
                format!(
                    "hardware RT: BLAS chunk {} of {count}: {builds} builds, {rehydrates} rehydrates, {refits} \
                     refits, {mb:.1} MB inputs, first {first:#x}",
                    k + 1
                )
            });
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = (k, count);
        let builds: Vec<OwnedBuild> = chunk.into_iter().map(|c| c.0).collect();
        self.execute_blas_batch(list, bound, &builds);
    }
}

/// A copy (or compaction) from `src` to `dest`: a build of `src` that
/// waits is given now, before it; one of `dest` is dropped (the copy
/// replaces it).
pub fn copy_waiting(&self, list: &HostList, bound: &mut bool, dest: u64, src: u64) {
    let (from, dropped) = {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let from = q.waiting.remove(src);
        if let Some((_, job, bytes)) = &from {
            q.budget.force(*job, *bytes);
            BUDGET[5].fetch_add(1, Ordering::Relaxed);
        }
        (from, q.waiting.remove(dest).is_some())
    };
    if from.is_some() || dropped {
        self.as_map_version.fetch_add(1, Ordering::Release);
    }
    if let Some((b, _, _)) = from {
        BUDGET[4].fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("hardware RT: BLAS chunk for a copy: 1 waiting build {src:#x} (to {dest:#x})"));
        self.execute_blas_batch(list, bound, std::slice::from_ref(&b));
    }
}

/// `bound`: set when it bound a pipeline of its own (the sanitising
/// copies; the title's is set again before its next dispatch).
pub fn execute_blas_batch(&self, list: &HostList, bound: &mut bool, builds: &[OwnedBuild]) {
    let _span = crate::timeline::span("hwrt: BLAS batch");
    let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>() else {
        return;
    };
    let started = std::time::Instant::now();
    let mut stage: Vec<u8> = Vec::new();
    let mut work = Work::default();
    let mut prepared: Vec<PreparedBlas<'_>> = Vec::with_capacity(builds.len().min(64));

    for b in builds {
        if b.dest_va == 0 || b.is_tlas {
            continue;
        }
        let want_compaction = b.postbuild.iter().any(|&(_, kind)| kind == 0);
        let mut flags = pc_build_flags(b.flags, want_compaction);
        let was_update_req = (flags.0 as u32
            & D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32)
            != 0;
        // Clear PERFORM_UPDATE during geometry preparation; `flush_blas_batch`
        // re-enables it only when DXR 1.1 flag/topology parity is verified.
        flags.0 &= !D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;

        let mut host_geoms: Vec<D3D12_RAYTRACING_GEOMETRY_DESC> =
            Vec::with_capacity(b.geometries.len());
        let mut topology: Vec<u64> = Vec::with_capacity(b.geometries.len());
        let mut patches: Vec<(usize, u8)> = Vec::new();

        // Every geometry of the title's keeps its place (`GeometryIndex`):
        // one that cannot be given is given inactive.
        for g in &b.geometries {
            let gi = host_geoms.len();
            match *g {
                OwnedGeometry::Triangles { flags: gflags, index_buffer, .. } => {
                    match self.prepare_triangles(list, &list4, bound, b, g, &mut stage, &mut work, was_update_req) {
                        Some((desc, staged)) => {
                            for (bit, kind) in [(1u8, 1u8), (2, 2), (4, 3)] {
                                if staged & bit != 0 {
                                    patches.push((gi, kind));
                                }
                            }
                            // SAFETY: a `TRIANGLES` descriptor of ours.
                            let indexed = unsafe { desc.Anonymous.Triangles.IndexCount } != 0;
                            host_geoms.push(desc);
                            topology.push(if indexed { index_buffer } else { 0 });
                        }
                        None => {
                            host_geoms.push(self.inactive_geometry(true, gflags));
                            topology.push(0);
                        }
                    }
                }
                OwnedGeometry::Aabbs { flags: gflags, count, start_address, stride } => {
                    let desc = self
                        .prepare_aabbs(list, gflags, count, start_address, stride)
                        .unwrap_or_else(|| self.inactive_geometry(false, gflags));
                    host_geoms.push(desc);
                    topology.push(0);
                }
            }
        }

        if !host_geoms.is_empty() {
            prepared.push(PreparedBlas {
                dest_va: b.dest_va,
                source_va: b.source_va,
                was_update_req,
                flags,
                geoms: host_geoms,
                topology,
                patches,
                postbuild: &b.postbuild,
            });
            // Cap per-chunk staging buffer at 16 MiB so large initial rehydrate
            // batches stay friendly to upload-chunk pooling.
            if stage.len() >= (16 << 20) {
                self.flush_blas_batch(list, &list4, &mut stage, &mut prepared, &mut work);
            }
        }
    }
    self.flush_blas_batch(list, &list4, &mut stage, &mut prepared, &mut work);
    STATS[12].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// A procedural geometry as the build is given it, `None` if it cannot be.
pub fn prepare_aabbs(
    &self,
    list: &HostList,
    gflags: u32,
    count: u64,
    start_address: u64,
    stride: u64,
) -> Option<D3D12_RAYTRACING_GEOMETRY_DESC> {
    if start_address == 0 || count == 0 || stride < 24 {
        return None;
    }
    let bytes = count.saturating_mul(stride);
    let sh = crate::shadow::find(start_address, bytes)?;
    sh.refresh(list, start_address, bytes);
    list.keep(&sh.buffer);
    let host_aabb = sh.gpu(start_address);
    if host_aabb == 0 || !host_aabb.is_multiple_of(8) {
        return None;
    }
    Some(D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(gflags as i32),
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            AABBs: D3D12_RAYTRACING_GEOMETRY_AABBS_DESC {
                AABBCount: count,
                AABBs: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    StartAddress: host_aabb,
                    StrideInBytes: stride,
                },
            },
        },
    })
}

/// A triangle geometry as the build is given it, and which of its
/// addresses are offsets into `stage` (bits: 1 vertices, 2 indices, 4
/// transform); `None` if it cannot be given. Indices are in range of the
/// vertex count given and positions sane whatever the title's buffers
/// hold: decoded on the CPU with [`sane_triangle`] / [`sane_position`],
/// else copied on the card (`clamp_ib`, `copy_vb`) at every build and
/// refit.
#[allow(clippy::too_many_arguments)]
pub fn prepare_triangles(
    &self,
    list: &HostList,
    list4: &ID3D12GraphicsCommandList4,
    bound: &mut bool,
    b: &OwnedBuild,
    g: &OwnedGeometry,
    stage: &mut Vec<u8>,
    work: &mut Work,
    was_update_req: bool,
) -> Option<(D3D12_RAYTRACING_GEOMETRY_DESC, u8)> {
    let OwnedGeometry::Triangles {
        flags: gflags,
        transform3x4,
        index_format,
        vertex_format,
        index_count,
        vertex_count,
        index_buffer,
        vertex_buffer,
        vertex_stride,
    } = *g
    else {
        return None;
    };
    if vertex_buffer == 0 || vertex_count == 0 {
        return None;
    }
    let mut staged = 0u8;
    // Bit 15 of StrideInBytes is title's winding-flip flag
    // for meshlet index buffers (`LoadTriangles`: `s14 >> 15`).
    let flip_winding = (vertex_stride & 0x8000) != 0;
    let actual_stride = vertex_stride & 0x7FFF;

    // Where the vertices come from: decoded into `stage` (sane already),
    // or the title's buffer on the card.
    let (mut vfmt, mut host_vb, mut vstride, vb_staged) = if vertex_format == TITLE_QUANT24_VFMT {
        let Some((vb_off, bias, scale, swizzle, first_pos)) =
            decode_title_quant24_vb(vertex_buffer, vertex_count, actual_stride, stage)
        else {
            static BAD_Q24: AtomicU64 = AtomicU64::new(0);
            if BAD_Q24.fetch_add(1, Ordering::Relaxed) < 16 {
                tracing::warn!(
                    rehydrate = b.is_rehydrate,
                    dest = format_args!("{:#x}", b.dest_va),
                    vb = format_args!("{vertex_buffer:#x}"),
                    vertex_count,
                    actual_stride,
                    "hwrt: failed to decode the title's quant24 VB; geometry given inactive"
                );
            }
            return None;
        };
        STATS[15].fetch_add(u64::from(vertex_count) * 12, Ordering::Relaxed);
        let qn = STATS[8].fetch_add(1, Ordering::Relaxed);
        if qn < 6 {
            tracing::debug!(
                idx = qn,
                rehydrate = b.is_rehydrate,
                dest = format_args!("{:#x}", b.dest_va),
                vcount = vertex_count,
                swizzle,
                bias = ?bias,
                scale = ?scale,
                v0 = ?first_pos,
                "hwrt: decoded the title's quant24 3D vertex buffer"
            );
        }
        staged |= 1;
        (DXGI_FORMAT_R32G32B32_FLOAT, vb_off, 12u64, true)
    } else {
        let vfmt = pc_vertex_format(vertex_format);
        let Some(valign) = dxr_vertex_align(vfmt) else {
            static BAD_FMT: AtomicU64 = AtomicU64::new(0);
            if BAD_FMT.fetch_add(1, Ordering::Relaxed) < 16 {
                tracing::warn!(
                    console_fmt = vertex_format,
                    pc_fmt = vfmt.0,
                    rehydrate = b.is_rehydrate,
                    "hwrt: unsupported BLAS vertex format; geometry given inactive"
                );
            }
            return None;
        };
        let fmt_sz = format_bytes(vfmt);
        let vstride = if actual_stride != 0 { actual_stride } else { fmt_sz };
        let vbytes = u64::from(vertex_count.saturating_sub(1))
            .saturating_mul(vstride)
            .saturating_add(fmt_sz.max(vstride))
            .max(16);
        let sh = crate::shadow::find(vertex_buffer, vbytes)?;
        sh.refresh(list, vertex_buffer, vbytes);
        list.keep(&sh.buffer);
        let host_vb = sh.gpu(vertex_buffer);
        if host_vb == 0 || !host_vb.is_multiple_of(valign) || !vstride.is_multiple_of(valign) {
            return None;
        }
        (vfmt, host_vb, vstride, false)
    };

    let (host_ib, icount, ifmt_eff, vcount_eff) = if index_format == TITLE_MESHLET_IFMT {
        if index_buffer == 0 || index_count < 3 {
            return None;
        }
        // Decoded on the CPU: triangles out of range are `0,0,0`
        // ([`sane_triangle`]).
        let decoded = if !b.is_rehydrate {
            // Dynamic/skinned BLASes rebuild every frame with the same
            // immutable meshlet IB: cache the decoded buffer once.
            self.cached_meshlet_ib(list, index_buffer, index_count, vertex_count, flip_winding)
        } else {
            // Static rehydrated BLASes are built once: pack into the
            // shared batch upload chunk without allocating per-mesh buffers.
            decode_title_meshlet_ib(index_buffer, index_count, vertex_count, flip_winding, stage).map(
                |(off, n)| {
                    STATS[9].fetch_add(1, Ordering::Relaxed);
                    STATS[15].fetch_add(u64::from(n) * 2, Ordering::Relaxed);
                    staged |= 2;
                    (off, n)
                },
            )
        };
        let Some((ib, decoded_icount)) = decoded else {
            static BAD_MIB: AtomicU64 = AtomicU64::new(0);
            if BAD_MIB.fetch_add(1, Ordering::Relaxed) < 16 {
                tracing::warn!(
                    rehydrate = b.is_rehydrate,
                    dest = format_args!("{:#x}", b.dest_va),
                    ib = format_args!("{index_buffer:#x}"),
                    index_count,
                    vertex_count,
                    "hwrt: failed to decode title meshlet IB; geometry given inactive"
                );
            }
            return None;
        };
        (ib, decoded_icount, DXGI_FORMAT_R16_UINT, vertex_count)
    } else {
        let ifmt = pc_index_format(index_format);
        if index_count > 0 || (index_buffer != 0 && ifmt != DXGI_FORMAT_UNKNOWN) {
            if index_buffer == 0
                || index_count < 3
                || !matches!(ifmt, DXGI_FORMAT_R16_UINT | DXGI_FORMAT_R32_UINT)
            {
                return None;
            }
            let icount = (index_count / 3) * 3;
            let isize = if ifmt == DXGI_FORMAT_R16_UINT { 2u64 } else { 4u64 };
            let ibytes = u64::from(icount).saturating_mul(isize).max(4);
            let sh = crate::shadow::find(index_buffer, ibytes)?;
            sh.refresh(list, index_buffer, ibytes);
            list.keep(&sh.buffer);
            let host_ib = sh.gpu(index_buffer);
            if host_ib == 0 || !host_ib.is_multiple_of(isize) {
                return None;
            }
            let mut eff_vc = vertex_count;
            // Shared terrain/patch pools sometimes pass a sub-patch
            // `vertex_count` smaller than `max_idx + 1`: widen the vertex
            // count when the same shadow buffer covers it. What the CPU
            // reads is a hint only (a buffer it cannot read, or one the
            // card writes, may hold other indices): the indices the build
            // reads are clamped on the card against the count given.
            let ib_key = (index_buffer, icount, ifmt.0);
            let cached_max = if was_update_req {
                self.validated_ibs.read().unwrap_or_else(|e| e.into_inner()).get(&ib_key).copied()
            } else {
                None
            };
            let scanned_max = if let Some(m) = cached_max {
                Some(m)
            } else if title_readable(index_buffer, ibytes) {
                let m: u32 = if ifmt == DXGI_FORMAT_R16_UINT {
                    // SAFETY: `title_readable` verified `ibytes`.
                    unsafe { std::slice::from_raw_parts(index_buffer as *const u16, icount as usize) }
                        .iter()
                        .copied()
                        .max()
                        .map_or(0, u32::from)
                } else {
                    // SAFETY: `title_readable` verified `ibytes`.
                    unsafe { std::slice::from_raw_parts(index_buffer as *const u32, icount as usize) }
                        .iter()
                        .copied()
                        .max()
                        .unwrap_or(0)
                };
                if !b.is_rehydrate {
                    self.validated_ibs.write().unwrap_or_else(|e| e.into_inner()).insert(ib_key, m);
                }
                Some(m)
            } else {
                None
            };
            if let Some(max_idx) = scanned_max
                && max_idx >= vertex_count
            {
                let exp_vc = max_idx.saturating_add(1);
                let exp_bytes = u64::from(max_idx)
                    .saturating_mul(vstride)
                    .saturating_add(format_bytes(vfmt).max(vstride));
                if !vb_staged
                    && let Some(sh_exp) = crate::shadow::find(vertex_buffer, exp_bytes)
                    && sh_exp.gpu(vertex_buffer) == host_vb
                {
                    sh_exp.refresh(list, vertex_buffer, exp_bytes);
                    list.keep(&sh_exp.buffer);
                    eff_vc = exp_vc;
                } else {
                    // Before, the whole geometry was left out (and those
                    // after it took its `GeometryIndex`): now only its
                    // triangles past the vertex count degenerate.
                    SANITY[3].fetch_add(1, Ordering::Relaxed);
                    static OOB_IB: AtomicU64 = AtomicU64::new(0);
                    if OOB_IB.fetch_add(1, Ordering::Relaxed) < 16 {
                        tracing::warn!(
                            rehydrate = b.is_rehydrate,
                            dest = format_args!("{:#x}", b.dest_va),
                            console_ifmt = index_format,
                            vertex_count,
                            icount,
                            max_idx,
                            "hwrt: BLAS index past the vertex count; those triangles degenerate"
                        );
                    }
                }
            }
            // The build's indices: the title's copied on the card, each
            // triangle naming a vertex at or past `eff_vc` made `0,0,0`.
            let tris = icount / 3;
            if tris > SANITIZE_MOST {
                return None;
            }
            let dst = self.work(list, work, u64::from(tris) * 12)?;
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("hardware RT: index clamp, {tris} triangles, {eff_vc} vertices"));
            self.sanitize(list4, &self.clamp_ib_pso, host_ib, dst, tris, eff_vc, u32::from(isize == 4));
            *bound = true;
            SANITY[0].fetch_add(1, Ordering::Relaxed);
            (dst, icount, DXGI_FORMAT_R32_UINT, eff_vc)
        } else {
            let vc = (vertex_count / 3) * 3;
            if vc < 3 {
                return None;
            }
            (0, 0, DXGI_FORMAT_UNKNOWN, vc)
        }
    };

    // Float positions from the title's buffer: copied on the card with
    // those not finite or farther than 1e10 made NaN (an inactive
    // triangle). Packed formats cannot hold such values.
    if !vb_staged && matches!(vfmt, DXGI_FORMAT_R32G32B32_FLOAT | DXGI_FORMAT_R32G32_FLOAT) {
        if vcount_eff > SANITIZE_MOST {
            return None;
        }
        let dst = self.work(list, work, u64::from(vcount_eff) * 12)?;
        let components = if vfmt == DXGI_FORMAT_R32G32B32_FLOAT { 3 } else { 2 };
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("hardware RT: vertex copy, {vcount_eff} vertices"));
        self.sanitize(list4, &self.copy_vb_pso, host_vb, dst, vcount_eff, vstride as u32, components);
        *bound = true;
        SANITY[1].fetch_add(1, Ordering::Relaxed);
        (vfmt, host_vb, vstride) = (DXGI_FORMAT_R32G32B32_FLOAT, dst, 12);
    }

    let host_tx = if transform3x4 != 0 {
        if let Some(sh) = crate::shadow::find(transform3x4, 48) {
            sh.refresh(list, transform3x4, 48);
            list.keep(&sh.buffer);
            let tx = sh.gpu(transform3x4);
            if tx.is_multiple_of(16) {
                tx
            } else if title_readable(transform3x4, 48) {
                let tx_off = align_stage(stage);
                // SAFETY: `title_readable(transform3x4, 48)` verified.
                let slice = unsafe { std::slice::from_raw_parts(transform3x4 as *const u8, 48) };
                stage.extend_from_slice(slice);
                staged |= 4;
                tx_off
            } else {
                0
            }
        } else {
            0
        }
    } else {
        0
    };

    Some((
        D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(gflags as i32),
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    Transform3x4: host_tx,
                    IndexFormat: ifmt_eff,
                    VertexFormat: vfmt,
                    IndexCount: icount,
                    VertexCount: vcount_eff,
                    IndexBuffer: host_ib,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                        StartAddress: host_vb,
                        StrideInBytes: vstride,
                    },
                },
            },
        },
        staged,
    ))
}

/// `bound`: set when it bound a pipeline of its own (the title's are set
/// again before its next dispatch, `crate::list::external`).
pub fn execute_build(&self, list: &HostList, bound: &mut bool, b: &OwnedBuild) {
    if !b.is_tlas {
        self.execute_blas_batch(list, bound, std::slice::from_ref(b));
        return;
    }
    let _span = crate::timeline::span("hwrt: TLAS build");
    let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>() else {
        return;
    };
    if b.dest_va == 0 {
        return;
    }
    let started = std::time::Instant::now();
    let want_compaction = b.postbuild.iter().any(|&(_, kind)| kind == 0);
    let mut flags = pc_build_flags(b.flags, want_compaction);
    let uav_barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        ..Default::default()
    };
    {
        // --- TLAS BUILD ---
        // Always perform full TLAS rebuild (fast on RT cores, avoids stale
        // instance-count / source-mismatch hazards).
        flags.0 &= !D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;
        let allow_update =
            (flags.0 & D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0) != 0;

        let n = b.num_descs;
        let mut host_inst_va = 0u64;
        let mut dst_inst_used: Option<ID3D12Resource> = None;
        if n > 0 && b.instance_descs_va != 0 {
            let ibytes = u64::from(n) * 64;
            let Some(src_shadow) = crate::shadow::find(b.instance_descs_va, ibytes) else {
                tracing::warn!(
                    va = format_args!("{:#x}", b.instance_descs_va),
                    n,
                    "hwrt: TLAS InstanceDescs shadow not found"
                );
                return;
            };
            src_shadow.refresh(list, b.instance_descs_va, ibytes);
            list.keep(&src_shadow.buffer);
            let src_gpu = src_shadow.gpu(b.instance_descs_va);
            let src_bias = (src_gpu & 15) as u32;
            let src_aligned = src_gpu & !15;

            // Instances of this build's own: another list's remap, or
            // another execution of this one in flight, never writes them.
            let Some((dst_inst_buf, _)) = self.lease(list, ibytes) else {
                return;
            };
            // Snapshot-at-submit hash table of all currently live BLAS mappings!
            // Rebuilt in cached CPU RAM only when `as_map_version` changes and
            // sequentially copied into the upload chunk (zero WC memory reads).
            let approx_blas = self.queue.lock().unwrap_or_else(|e| e.into_inner()).waiting.len()
                + self.lru.lock().unwrap_or_else(|e| e.into_inner()).evicted.len()
                + self.as_map.read().unwrap_or_else(|e| e.into_inner()).len();
            let cap = ((approx_blas + 1024) * 2).next_power_of_two().max(4096) as u32;
            let table_bytes = u64::from(cap) * 16;
            let tlas_va = b.dest_va;
            // The marks of the BLASes its instances name (#3706): a
            // word per slot, copied back, read when the list is reset.
            let Some((used_buf, used_va)) = self.lease(list, u64::from(cap) * 4) else {
                return;
            };
            let Some((readback, rb_bucket)) = self.readback(u64::from(cap) * 4) else {
                return;
            };
            let given: Arc<Mutex<Option<Arc<BlasRefs>>>> = Arc::new(Mutex::new(None));
            let given_fill = given.clone();
            let Some(table_buf) = list.plane_upload(table_bytes, (0, 0), move |dst_ptr| {
                let Some(mgr) = manager() else { return };
                let t0 = std::time::Instant::now();
                let refs = mgr.fill_blas_table(cap, dst_ptr as *mut [u64; 2]);
                *given_fill.lock().unwrap_or_else(|e| e.into_inner()) = Some(refs.clone());
                // The TLAS keeps the BLASes the table names until its
                // next build (those its builds in flight name are
                // retired, past them).
                let tlas = {
                    let map = mgr.as_map.read().unwrap_or_else(|e| e.into_inner());
                    map.get(&tlas_va).filter(|e| e.kind == AsKind::Tlas).cloned()
                };
                let old = match &tlas {
                    Some(tlas) => tlas.refs.lock().unwrap_or_else(|e| e.into_inner()).replace(refs),
                    None => Some(refs),
                };
                drop(tlas);
                if let Some(old) = old {
                    retire(old);
                }
                STATS[13].fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
            }) else {
                return;
            };
            list.keep(&table_buf);
            let stamp = self.lru.lock().unwrap_or_else(|e| e.into_inner()).submit(crate::frame::current());
            list.keep(&readback);
            list.hold(Box::new(Feedback { stamp, cap, readback: Some(readback.clone()), bucket: rb_bucket, table: given }));

            let stats_buf = {
                let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                list.keep(&pool.stats);
                pool.stats.clone()
            };

            // Run GPU instance-VA remapping compute shader right before TLAS build.
            let params: [u32; 4] = [n, cap - 1, src_bias, stamp];
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("hardware RT: instance remap, {n} instances (table {cap})"));
            let inst_to_read = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: unsafe { std::mem::transmute_copy(&dst_inst_buf) },
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        StateAfter: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    }),
                },
            };
            // SAFETY: open list, live buffers kept on list, the title's binding is set again after it (`bound`).
            unsafe {
                list4.ResourceBarrier(std::slice::from_ref(&uav_barrier));
                list4.SetComputeRootSignature(&self.remap_root);
                list4.SetPipelineState(&self.remap_pso);
                list4.SetComputeRoot32BitConstants(0, 4, params.as_ptr().cast(), 0);
                list4.SetComputeRootShaderResourceView(1, src_aligned);
                list4.SetComputeRootShaderResourceView(2, table_buf.GetGPUVirtualAddress());
                list4.SetComputeRootUnorderedAccessView(3, dst_inst_buf.GetGPUVirtualAddress());
                list4.SetComputeRootUnorderedAccessView(4, stats_buf.GetGPUVirtualAddress());
                list4.SetComputeRootUnorderedAccessView(5, used_va);
                list4.Dispatch(n.div_ceil(64), 1, 1);
                list4.ResourceBarrier(&[
                    inst_to_read,
                    crate::host::transition(
                        &used_buf,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    ),
                ]);
                list4.CopyBufferRegion(&readback, 0, &used_buf, 0, u64::from(cap) * 4);
                list4.ResourceBarrier(&[crate::host::transition(
                    &used_buf,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                )]);
                host_inst_va = dst_inst_buf.GetGPUVirtualAddress();
            }
            *bound = true;
            dst_inst_used = Some(dst_inst_buf);
        }

        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: flags,
            NumDescs: if host_inst_va != 0 { n } else { 0 },
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: host_inst_va,
            },
        };
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid inputs and out pointer.
        unsafe { self.device5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
        let Some((_, scratch_va)) = self.lease(list, info.ScratchDataSizeInBytes) else {
            return;
        };
        let Some(dest_as) = self.alloc_or_reuse_as(
            b.dest_va,
            AsKind::Tlas,
            info.ResultDataMaxSizeInBytes,
            allow_update,
            flags.0,
            0,
            Vec::new(),
            inputs.NumDescs,
            false,
        ) else {
            return;
        };
        list.keep(&dest_as.buffer);

        // SAFETY: open list, live resources kept on list.
        unsafe {
            list4.BuildRaytracingAccelerationStructure(
                &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: dest_as.gpu_va,
                    Inputs: inputs,
                    SourceAccelerationStructureData: 0,
                    ScratchAccelerationStructureData: scratch_va,
                },
                None,
            );
            if let Some(ref dst_inst_buf) = dst_inst_used {
                let inst_to_uav = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(
                            D3D12_RESOURCE_TRANSITION_BARRIER {
                                pResource: std::mem::transmute_copy(dst_inst_buf),
                                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                StateBefore: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                                StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            },
                        ),
                    },
                };
                list4.ResourceBarrier(&[uav_barrier, inst_to_uav]);
            } else {
                list4.ResourceBarrier(&[uav_barrier]);
            }
        }
        self.emit_postbuild(list, &list4, dest_as.gpu_va, info.ResultDataMaxSizeInBytes, &b.postbuild);
        STATS[13].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        let tlas_n = STATS[2].fetch_add(1, Ordering::Relaxed) + 1;
        // The card's counts are copied back at every TLAS build (32
        // bytes): the 5 s line reads its instances masked for a BLAS
        // not built yet (`report_line`).
        {
            let (remap_matched, remap_missed, first_missed_blas) = {
                let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((ref rb, ptr)) = pool.stats_rb {
                    // Zero-stall read of the previously completed snapshot,
                    // then queue a fresh GPU copy of `pool.stats` for the next log.
                    // SAFETY: persistently mapped 256-byte readback buffer.
                    let words = unsafe { std::slice::from_raw_parts(ptr, 4) };
                    let matched = words[0];
                    let missed = words[1];
                    let miss_va = u64::from(words[2]) | (u64::from(words[3]) << 32);
                    list.keep(&pool.stats);
                    list.keep(rb);
                    let to_src = D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            Transition: std::mem::ManuallyDrop::new(
                                D3D12_RESOURCE_TRANSITION_BARRIER {
                                    pResource: unsafe { std::mem::transmute_copy(&pool.stats) },
                                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                    StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                    StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                                },
                            ),
                        },
                    };
                    let to_uav = D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            Transition: std::mem::ManuallyDrop::new(
                                D3D12_RESOURCE_TRANSITION_BARRIER {
                                    pResource: unsafe { std::mem::transmute_copy(&pool.stats) },
                                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                    StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                                    StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                },
                            ),
                        },
                    };
                    // SAFETY: open list, buffers kept on list.
                    unsafe {
                        list4.ResourceBarrier(&[to_src]);
                        list4.CopyBufferRegion(rb, 0, &pool.stats, 0, 32);
                        list4.ResourceBarrier(&[to_uav]);
                    }
                    (matched, missed, miss_va)
                } else {
                    (0, 0, 0)
                }
            };
            if !(tlas_n <= 5 || tlas_n.is_multiple_of(600)) {
                return;
            }
            let live = self.as_map.read().unwrap_or_else(|e| e.into_inner()).len();
            tracing::info!(
                tlas_builds = tlas_n,
                blas_builds = STATS[0].load(Ordering::Relaxed),
                blas_refits = STATS[1].load(Ordering::Relaxed),
                blas_update_fb = STATS[10].load(Ordering::Relaxed),
                blas_waves = STATS[11].load(Ordering::Relaxed),
                blas_prep_ms = STATS[12].load(Ordering::Relaxed) / 1000,
                tlas_prep_ms = STATS[13].load(Ordering::Relaxed) / 1000,
                rehydrates = STATS[3].load(Ordering::Relaxed),
                copies = STATS[4].load(Ordering::Relaxed),
                evictions = STATS[5].load(Ordering::Relaxed),
                tlas_hits = STATS[6].load(Ordering::Relaxed),
                tlas_misses = STATS[7].load(Ordering::Relaxed),
                q24_vbs = STATS[8].load(Ordering::Relaxed),
                meshlet_ibs = STATS[9].load(Ordering::Relaxed),
                remap_matched,
                remap_missed,
                first_missed_blas = format_args!("{first_missed_blas:#x}"),
                live_as = live,
                instances = inputs.NumDescs,
                dest_va = format_args!("{:#x}", b.dest_va),
                "hwrt: built native DXR TLAS"
            );
        }
    }
}

pub fn emit_postbuild(
    &self,
    list: &HostList,
    list4: &ID3D12GraphicsCommandList4,
    as_gpu_va: u64,
    told: u64,
    descs: &[(u64, u32)],
) {
    if descs.is_empty() {
        return;
    }
    let pb_buf = {
        let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        list.keep(&pool.postbuild);
        pool.postbuild.clone()
    };
    for &(dest_va, info_type) in descs {
        if dest_va == 0 {
            continue;
        }
        let (pc_type, bytes) = match postbuild_answer(info_type, told) {
            PostbuildAnswer::Skip => continue,
            PostbuildAnswer::Size(size) => {
                let Some(sh) = crate::shadow::find(dest_va, 8) else {
                    continue;
                };
                sh.refresh(list, dest_va, 8);
                sh.gpu_writes(list, dest_va, 8);
                list.keep(&sh.buffer);
                // SAFETY: live buffer.
                let at = unsafe { sh.buffer.GetGPUVirtualAddress() } + sh.offset(dest_va);
                let words = [(0u64, size as u32), (4, (size >> 32) as u32)].map(|(k, v)| {
                    D3D12_WRITEBUFFERIMMEDIATE_PARAMETER { Dest: at + k, Value: v }
                });
                // SAFETY: open list; the shadow buffer is written by
                // copies here as below (common state, promoted).
                unsafe { list4.WriteBufferImmediate(2, words.as_ptr(), None) };
                #[cfg(feature = "diagnostics")]
                crate::dxr::note_answer("hardware", if info_type == 0 { "compacted" } else { "current" }, None, [size, 0, 0]);
                continue;
            }
            PostbuildAnswer::Host(t, bytes) => (t, bytes),
        };
        let Some(sh) = crate::shadow::find(dest_va, bytes) else {
            continue;
        };
        sh.refresh(list, dest_va, bytes);
        sh.gpu_writes(list, dest_va, bytes);
        list.keep(&sh.buffer);
        let pb_desc = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
            // SAFETY: live resource.
            DestBuffer: unsafe { pb_buf.GetGPUVirtualAddress() },
            InfoType: pc_type,
        };
        let to_src = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: unsafe { std::mem::transmute_copy(&pb_buf) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                }),
            },
        };
        let to_uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: unsafe { std::mem::transmute_copy(&pb_buf) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                }),
            },
        };
        // SAFETY: open list, live buffers kept on list.
        unsafe {
            list4.EmitRaytracingAccelerationStructurePostbuildInfo(&pb_desc, &[as_gpu_va]);
            list4.ResourceBarrier(&[to_src]);
            list4.CopyBufferRegion(&sh.buffer, sh.offset(dest_va), &pb_buf, 0, bytes);
            list4.ResourceBarrier(&[to_uav]);
        }
    }
}

pub fn execute_copy(&self, dest: u64, src: u64, _mode: u32) {
    if dest == 0 || src == 0 || dest == src {
        return;
    }
    let mut is_blas = false;
    {
        let mut map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&src).cloned() {
            is_blas = existing.kind == AsKind::Blas;
            // Zero-overhead Arc copy; `alloc_or_reuse_as` checks `Arc::strong_count`
            // so a future build/update at `src` allocates a fresh buffer without
            // mutating `dest`!
            map.insert(dest, existing);
            STATS[4].fetch_add(1, Ordering::Relaxed);
        }
    }
    if is_blas {
        self.as_map_version.fetch_add(1, Ordering::Release);
    }
    if is_blas {
        self.lru.lock().unwrap_or_else(|e| e.into_inner()).copied(dest, src, crate::frame::current());
    }
}
}
