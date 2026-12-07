use super::*;

impl HwRtManager {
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
}
