use super::super::*;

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
}
