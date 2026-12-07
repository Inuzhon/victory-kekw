use super::*;

impl State {
/// A descriptor a shader reads through a table: its host slot made if
/// it changed, constant data copied, textures made readable.
/// What draws and dispatches share: heaps, our root signature, the
/// pipeline, and per stage the user data, root views and the
/// descriptors its tables hold.
/// False if the draw or dispatch must not run: a root SRV it reads
/// could not be given a view.
pub(crate) fn bind(&mut self, list: &HostList, p: &HostPipeline, compute: bool) -> bool {
    #[cfg(feature = "diagnostics")]
    let resolve_bindings = crate::capture::dlss::resolve_bindings(p, compute);
    #[cfg(feature = "diagnostics")]
    let gbuffer_depth = if compute {
        crate::capture::dlss::before_gbuffer_depth(list, p, self.depth as This)
    } else {
        None
    };
    #[cfg(feature = "diagnostics")]
    let _face = crate::facewatch::binding(p);
    #[cfg(feature = "diagnostics")]
    let mut mark = crate::copystat::stage_mark();
    let l = &list.list;
    // Textures picked by index, before anything asks for them.
    self.early_textures(list, p, compute);
    if crate::host::walls_trace() {
        self.walls_census(p, compute);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::stage("bind.early_textures", &mut mark);
    // A list without a view heap: one of the title's for the views the
    // host itself puts into heap slots.
    if self.heaps[0] == 0
        && p.stages.iter().any(|s| !s.root_uavs.is_empty() || !s.root_srvs.is_empty())
        && let Some(heap) = crate::descriptor::lent_heap()
    {
        once!("a dispatch without a view heap that needs one gets the title's");
        self.heaps[0] = heap;
    }
    // Heaps first: a root signature with directly indexed heaps must be
    // set after them, with both a view heap and a sampler heap bound.
    if !self.host_heaps_set || self.host_heaps != self.heaps {
        let mut view_heap: Option<ID3D12DescriptorHeap> = None;
        let mut sampler_heap: Option<ID3D12DescriptorHeap> = None;
        #[cfg(feature = "diagnostics")]
        let mut view_heap_id = 0;
        for &h in &self.heaps {
            if h == 0 {
                continue;
            }
            let title_heap = crate::descriptor::heap(h as This);
            if let Some(host_heap) = title_heap.host() {
                if title_heap.samplers() {
                    sampler_heap = Some(host_heap.heap.clone());
                } else {
                    view_heap = Some(host_heap.heap.clone());
                    #[cfg(feature = "diagnostics")]
                    { view_heap_id = host_heap.id(); }
                }
            }
        }
        if view_heap.is_none() {
            view_heap = crate::host::host().and_then(|h| h.fallback_view_heap().cloned());
        }
        if sampler_heap.is_none() {
            sampler_heap = crate::host::host().and_then(|h| h.fallback_sampler_heap().cloned());
        }
        let mut heaps: [Option<ID3D12DescriptorHeap>; 2] = [None, None];
        let mut n_heaps = 0;
        if let Some(h) = view_heap {
            list.keep(&h);
            heaps[n_heaps] = Some(h);
            n_heaps += 1;
        }
        if let Some(h) = sampler_heap {
            list.keep(&h);
            heaps[n_heaps] = Some(h);
            n_heaps += 1;
        }
        if n_heaps > 0 {
            // SAFETY: an open list and shader-visible heaps.
            unsafe { l.SetDescriptorHeaps(&heaps[..n_heaps]) };
        }
        #[cfg(feature = "diagnostics")]
        { self.host_view_heap_id = view_heap_id; }
        self.host_heaps = self.heaps;
        self.host_heaps_set = true;
        self.host_roots = [0; 2];
    }
    // The depth target a draw only tests, for the views of it that the
    // draw's shaders read (`readable`).
    let tested = if !compute && self.depth_state == DEPTH_READ {
        self.depth
    } else {
        0
    };
    TESTED_DEPTH.set((tested, false));
    // A mesh pipeline is not left bound under a pipeline of another
    // kind (`crate::mesh_rest`); one the rest pipeline took the place of
    // is bound again, with its root signature (and the topology, which a
    // rest draw sets).
    if !p.mesh {
        list.leave_mesh();
    }
    self.rested(list);
    let root = p.root.as_raw() as usize;
    if self.host_roots[usize::from(compute)] != root {
        #[cfg(test)]
        {
            self.root_binds[usize::from(compute)] += 1;
        }
        // SAFETY: an open list and a live root signature.
        unsafe {
            if compute {
                l.SetComputeRootSignature(&p.root);
            } else {
                l.SetGraphicsRootSignature(&p.root);
            }
        }
        self.host_roots[usize::from(compute)] = root;
    }
    // By host object: a title pipeline released and another made at its
    // address is another host pipeline (the list keeps the old one).
    if self.host_pipeline != p.pso.as_raw() as usize {
        // SAFETY: an open list and a live pipeline.
        unsafe { l.SetPipelineState(&p.pso) };
        self.host_pipeline = p.pso.as_raw() as usize;
        if p.mesh {
            list.mesh_bound();
        }
        // The title may release the pipeline before it submits the list.
        list.bind_pipeline(&p.name, &p.pso, &p.root);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::stage("bind.heaps_root_pso", &mut mark);
    #[cfg(feature = "diagnostics")]
    {
        self.skin_heap_base = None;
    }
    for stage in &p.stages {
        let t = stage.translated();
        #[cfg(feature = "diagnostics")]
        if compute && stage.shader.hash.as_str() == "24f989b98dcb03f0" {
            let keep_stores = crate::switch::on("VICTORY_DIAG_SKIN_KEEP_STORES");
            let writeback = crate::switch::on("VICTORY_DIAG_SKIN_WRITEBACK");
            if keep_stores || writeback {
                self.keep_skin_output(stage, keep_stores, writeback);
            }
        }
        STORES.set(t.stores);
        if t.stores && crate::picked::on() && crate::picked::picks(&stage.shader, &t.picks) {
            crate::picked::runs_in(list);
        }
        let made = self.tables(list, &t.tables, compute);
        STORES.set(true);
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("bind.tables", &mut mark);
        if made.iter().any(|m| m.1 == u32::MAX) {
            TABLE_SLOT_DROPS.fetch_add(1, Ordering::Relaxed);
            once!("a draw whose descriptor table found no free slots is dropped");
            return false;
        }
        if stage.shader.ambient.is_some() {
            self.ambient_tables.clear();
            self.ambient_tables.extend(made.iter().copied());
        }
        // What the shader stores through root views and raw addresses is
        // copied back into title memory afterwards.
        let writes = (t.stores || !write_skip())
            && !crate::pipeline::builder_quarantined(self.pipeline as This);
        // Title memory by address: what the shader finds it by.
        let mut view_addresses = t.host.root_srvs.contains(&victory_shader::emit::SLOT_MEMORY).then(|| {
            snapshot_view_addresses(&t.host.user_data, |slot, dword| self.view_address_for_shader(compute, slot, dword))
        });
        let memory = if let Some(view_addresses) = &view_addresses {
            // Only through a store by address: what it stores through
            // views is declared with them.
            let use_ = if crate::pipeline::is_builder(self.pipeline as This) || writes && t.stores_by_address {
                if let Some(b) = &mut self.batch {
                    b.anywhere = true;
                }
                crate::memory::Use::Builds { back: writes }
            } else {
                crate::memory::Use::Reads
            };
            let Some(ready) = self.memory_ready(list, t, compute, use_, view_addresses) else {
                once!("a shader that reads title memory by address without a view heap to hold its views: the draw is dropped");
                return false;
            };
            Some(ready)
        } else {
            None
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("bind.memory_ready", &mut mark);
        if let Some((param, dwords)) = stage.user_data {
            // (A root signature holds 64 dwords.)
            let mut room = [0u32; 64];
            let mut more = Vec::new();
            let values: &mut [u32] = match room.get_mut(..dwords as usize) {
                Some(values) => values,
                None => {
                    more.resize(dwords as usize, 0);
                    &mut more
                }
            };
            for u in &t.host.user_data {
                if let RootType::Other(kind) = u.root {
                    if (USER_VIEW_ADDRESS..=USER_VIEW_ADDRESS + 1).contains(&kind) {
                        // A shader can take a view's address without reading the page directory.
                        let addresses = view_addresses.get_or_insert_with(|| {
                            snapshot_view_addresses(&t.host.user_data, |slot, dword| {
                                self.view_address_for_shader(compute, slot, dword)
                            })
                        });
                        if let Some(&(_, address)) = addresses.iter().find(|&&(key, _)| key == (u.slot, u.dword)) {
                            values[u.index as usize] = (address >> (32 * (kind - USER_VIEW_ADDRESS))) as u32;
                            continue;
                        }
                    }
                    values[u.index as usize] =
                        self.host_word(compute, kind, u.slot, u.dword, memory.as_ref());
                    continue;
                }
                let fresh = made
                    .iter()
                    .find(|m| m.0 == u.slot && u.root == RootType::Table);
                values[u.index as usize] = match fresh {
                    Some(&(_, offset)) => offset,
                    None => self.user_value(compute, u.slot, u.root, u.dword),
                };
            }
            #[cfg(feature = "diagnostics")]
            {
                if stage.shader.hash.as_str() == crate::capture::dlss::CBV_MESH
                    && crate::switch::on("VICTORY_DLSS_CAPTURE_SKIN_BANKS")
                {
                    self.skin_heap_base = values.get(8).copied();
                }
                if !compute && stage.shader.hash.as_str() == crate::capture::material::PIXEL_SHADER
                    && let Some(frame) = crate::capture::material::frame()
                {
                    match self.material_binding(stage, values)
                        .and_then(|binding| crate::capture::material::record(list, frame, binding))
                    {
                        Ok(Some(probe)) => list.keep_material_probe(probe),
                        Ok(None) => {},
                        Err(reason) => crate::capture::material::skipped(reason),
                    }
                }
                self.user.clear();
                self.user.extend_from_slice(values);
            }
            // SAFETY: an open list; `values` covers the parameter.
            unsafe {
                if compute {
                    l.SetComputeRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                } else {
                    l.SetGraphicsRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                }
            }
        }
        for (views, srv) in [(&stage.root_cbvs, false), (&stage.root_srvs, true)] {
            for &RootViewBinding { slot, param, biased } in views {
                if srv && slot == victory_shader::emit::SLOT_MEMORY {
                    // Ours: the directory of title memory by address.
                    if let Some(m) = &memory {
                        // SAFETY: an open list; the directory lives as
                        // long as the process and the list holds it.
                        unsafe {
                            if compute {
                                l.SetComputeRootShaderResourceView(param, m.directory);
                            } else {
                                l.SetGraphicsRootShaderResourceView(param, m.directory);
                            }
                        }
                    }
                    continue;
                }
                if srv && slot == victory_shader::emit::SLOT_STRIDES {
                    // Ours, not the title's: the shader picks buffers
                    // from the view heap by an index it computes.
                    match self.heap_buffers(list) {
                        // SAFETY: an open list; the table lives as long
                        // as the heap the list holds.
                        Some(gpu) => unsafe {
                            if compute {
                                l.SetComputeRootShaderResourceView(param, gpu);
                            } else {
                                l.SetGraphicsRootShaderResourceView(param, gpu);
                            }
                        },
                        None => once!("a shader picks buffers from a view heap that is not set"),
                    }
                    continue;
                }
                if srv && matches!(slot, victory_shader::emit::SLOT_TABLE_STRIDES | victory_shader::emit::SLOT_VIEW_ADDRESSES) {
                    // Reading descriptor metadata does not need the underlying buffers uploaded.
                    let addresses = slot == victory_shader::emit::SLOT_VIEW_ADDRESSES;
                    match self.heap_strides(list, addresses) {
                        // SAFETY: an open list; the table lives as long
                        // as the heap the list holds.
                        Some(gpu) => unsafe {
                            if compute {
                                l.SetComputeRootShaderResourceView(param, gpu);
                            } else {
                                l.SetGraphicsRootShaderResourceView(param, gpu);
                            }
                        },
                        None => {
                            once!("a shader reads descriptor metadata without a view heap set");
                            if slot == victory_shader::emit::SLOT_VIEW_ADDRESSES {
                                return false;
                            }
                        }
                    }
                    continue;
                }
                #[cfg(windows)]
                if srv
                    && (victory_shader::emit::SLOT_TLAS_BASE..=victory_shader::emit::SLOT_TLAS_MAX)
                        .contains(&slot)
                {
                    // Ours (`VICTORY_HW_RT=1`): the host structure of the
                    // console structure whose address is in the buffer
                    // descriptor the title's table holds there (an empty
                    // structure until it is built: every ray misses).
                    // (Ported from Leslie-d-a/VIctory-NVIDIA-HWRT 61e389e0.)
                    let console_va = t
                        .host
                        .ray_queries
                        .tlas_srvs
                        .iter()
                        .find(|&&(s, _, _)| s == slot)
                        .map_or(0, |&(_, table, dword)| self.view_address(compute, table, dword));
                    let gpu = crate::hwrt::tlas_gpu_va(list, console_va);
                    if gpu == 0 {
                        once!(slot, "a ray query without hardware ray tracing on: the dispatch is dropped");
                        return false;
                    }
                    // SAFETY: an open list; `tlas_gpu_va` keeps the host
                    // structure on it.
                    unsafe {
                        if compute {
                            l.SetComputeRootShaderResourceView(param, gpu);
                        } else {
                            l.SetGraphicsRootShaderResourceView(param, gpu);
                        }
                    }
                    continue;
                }
                let tabled = srv && crate::pipeline::host::bounded_root_srvs();
                let Some(&Root::View(address)) = self.roots_ref(compute).get(usize::from(slot))
                else {
                    once!(slot, "a shader reads a root view the title did not set");
                    // A table left unset is undefined: a null view.
                    if tabled && !self.root_srv_table(list, None, param, compute, false) {
                        return false;
                    }
                    continue;
                };
                if tabled {
                    if !self.root_srv_table(list, Some(address), param, compute, biased) {
                        return false;
                    }
                    continue;
                }
                let Some(mut gpu) = self.root_view(list, address, srv) else {
                    continue;
                };
                if biased {
                    gpu -= u64::from(self.host_word(
                        compute,
                        victory_shader::emit::USER_VIEW_BIAS,
                        slot,
                        0,
                        None,
                    ));
                }
                // SAFETY: an open list; the address is in live memory.
                unsafe {
                    match (compute, srv) {
                        (false, false) => l.SetGraphicsRootConstantBufferView(param, gpu),
                        (false, true) => l.SetGraphicsRootShaderResourceView(param, gpu),
                        (true, false) => l.SetComputeRootConstantBufferView(param, gpu),
                        (true, true) => l.SetComputeRootShaderResourceView(param, gpu),
                    }
                }
            }
        }
        for &RootViewBinding { slot, param, .. } in &stage.root_uavs {
            if slot == victory_shader::emit::SLOT_PAIR_MISSES {
                // Ours: where a console wave's halves note a meeting that ran out.
                if let Some(gpu) = crate::pairmiss::address() {
                    // SAFETY: an open list; the buffer lives as long as the process.
                    unsafe {
                        if compute {
                            l.SetComputeRootUnorderedAccessView(param, gpu);
                        } else {
                            l.SetGraphicsRootUnorderedAccessView(param, gpu);
                        }
                    }
                }
                continue;
            }
            if slot == victory_shader::emit::SLOT_MEET {
                if let Some(gpu) = crate::host::bind_defrag_counter(&list.list) {
                    // SAFETY: an open list; the buffer lives for the process.
                    unsafe {
                        if compute {
                            l.SetComputeRootUnorderedAccessView(param, gpu);
                        }
                    }
                }
                continue;
            }
            if slot == victory_shader::emit::SLOT_FAULTS {
                // Ours: where shaders note the pages they found empty.
                if let Some(m) = &memory {
                    // SAFETY: an open list; the buffer lives as long as
                    // the process and the list holds it.
                    unsafe {
                        if compute {
                            l.SetComputeRootUnorderedAccessView(param, m.faults);
                        } else {
                            l.SetGraphicsRootUnorderedAccessView(param, m.faults);
                        }
                    }
                }
                continue;
            }
            if slot == victory_shader::emit::SLOT_SAMPLED {
                // Ours: where shaders mark the texture slots they read.
                if let Some(gpu) = crate::sampled::gpu() {
                    // SAFETY: an open list; the buffer lives as long as
                    // the process.
                    unsafe {
                        if compute {
                            l.SetComputeRootUnorderedAccessView(param, gpu);
                        } else {
                            l.SetGraphicsRootUnorderedAccessView(param, gpu);
                        }
                    }
                }
                continue;
            }
            let address = match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::View(address)) => Some(address),
                _ => {
                    once!(slot, "a shader writes through a root view the title did not set");
                    None
                }
            };
            if !self.root_uav(list, address, param, compute, writes) {
                return false;
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("bind.roots", &mut mark);
    }
    #[cfg(feature = "diagnostics")]
    if let Some(probe) = gbuffer_depth {
        crate::capture::dlss::copy_gbuffer_depth(list, probe);
    }
    #[cfg(feature = "diagnostics")]
    if let Some(bindings) = resolve_bindings {
        bindings.copy_before_dispatch(list);
    }
    true
}
}
