use super::*;

impl HwRtManager {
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
}
