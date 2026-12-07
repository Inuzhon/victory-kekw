use super::*;

impl HwRtManager {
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
}
