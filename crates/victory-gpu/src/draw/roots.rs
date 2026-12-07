use super::*;

impl State {
/// The user-data value of a root argument, as translated shaders read
/// it: a table's byte offset in its heap, a constant's value.
pub(super) fn user_value(&self, compute: bool, slot: u8, root: RootType, dword: u32) -> u32 {
    match (self.roots_ref(compute).get(usize::from(slot)), root) {
        (Some(Root::Table(handle)), RootType::Table) => match self.heap_of(*handle) {
            Some(heap) => (handle - heap.start) as u32,
            None => {
                once!(
                    handle = format_args!("{handle:#x}"),
                    "descriptor table outside the bound heaps"
                );
                0
            }
        },
        (Some(Root::Constants(c)), RootType::Constants) => {
            c.get(dword as usize).copied().unwrap_or(0)
        }
        // The host's own ([`Self::host_word`]): no root argument.
        (_, RootType::Other(_)) => 0,
        _ => {
            once!(
                slot,
                ?root,
                "a shader reads a root argument the title did not set"
            );
            0
        }
    }
}

/// A user-data dword the host computes for a translated shader
/// (`victory_shader::emit::USER_MEMORY_BASE`, `USER_VIEW_ADDRESS`).
pub(super) fn host_word(
    &self,
    compute: bool,
    kind: u32,
    slot: u8,
    dword: u32,
    memory: Option<&crate::memory::Ready>,
) -> u32 {
    use victory_shader::emit::{USER_MEMORY_BASE, USER_ROOT_ADDRESS, USER_VIEW_BIAS};
    if kind == USER_MEMORY_BASE {
        return memory.map_or(0, |m| m.base);
    }
    if kind == victory_shader::emit::USER_PIXEL_MASK {
        return self.pixel_mask().unwrap_or(0xf);
    }
    // All of every group, unless the dispatch says otherwise.
    if kind == victory_shader::emit::USER_DISPATCH_THREADS_X {
        return 0;
    }
    if kind == USER_ROOT_ADDRESS || kind == USER_ROOT_ADDRESS + 1 {
        return match self.roots_ref(compute).get(usize::from(slot)) {
            Some(&Root::View(address)) if kind == USER_ROOT_ADDRESS => address as u32,
            Some(&Root::View(address)) => (address >> 32) as u32,
            _ => 0,
        };
    }
    if kind == USER_VIEW_BIAS {
        // The view begins on 16 bytes of the copy the address finds
        // (`root_uav`, `root_srv_table`).
        // shortcut: found again here, not taken from the list's slot.
        return match self.roots_ref(compute).get(usize::from(slot)) {
            Some(&Root::View(address)) => crate::shadow::find(address, 1).map_or(0, |s| {
                // SAFETY: a live buffer.
                let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                ((s.gpu(address) - base) & 15) as u32
            }),
            _ => 0,
        };
    }
    if kind != USER_VIEW_ADDRESS && kind != USER_VIEW_ADDRESS + 1 {
        once!(kind, "a shader reads a host value this build does not know");
        return 0;
    }
    let address = self.view_address_for_shader(compute, slot, dword);
    (address >> (32 * (kind - USER_VIEW_ADDRESS))) as u32
}

pub(super) fn view_address_for_shader(&self, compute: bool, slot: u8, dword: u32) -> u64 {
    let address = self.view_address(compute, slot, dword);
    if address == 0 {
        // The first few say what lies there instead.
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
            let view = match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4),
                _ => None,
            };
            tracing::warn!(slot, dword, ?view, "a shader takes the address of a buffer view that is not there: it reads 0");
        }
    }
    address
}

/// The title address the view at dword `dword` of the table in root
/// slot `slot` starts at, 0 without one.
pub(super) fn view_address(&self, compute: bool, slot: u8, dword: u32) -> u64 {
    match self.roots_ref(compute).get(usize::from(slot)) {
        Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4)
            .and_then(|view| crate::descriptor::host::view_address(&view))
            .unwrap_or(0),
        _ => 0,
    }
}

/// For a shader that reads title memory by address
/// ([`crate::memory`]): its directory, fault notes and view slots,
/// with the pages made ready of the root views the list has set and of
/// the views whose addresses it takes (`t`: the ray-tracing structures
/// it walks).
pub(super) fn memory_ready(
    &self,
    list: &HostList,
    t: &crate::pipeline::Translated,
    compute: bool,
    use_: crate::memory::Use,
    view_addresses: &ViewAddresses,
) -> Option<crate::memory::Ready> {
    let heap = match self.heaps[0] {
        0 => None,
        h => crate::descriptor::heap(h as This).host(),
    }?;
    let (mut addresses, mut constants) = (Vec::new(), Vec::new());
    // (What it may write: its root views of unordered access.)
    let written: Vec<u64> = t
        .used
        .iter()
        .filter(|u| u.kind == ResourceType::Uav && u.root == RootType::Descriptor)
        .filter_map(|u| match self.roots_ref(compute).get(usize::from(u.slot)) {
            Some(&Root::View(address)) => Some(address),
            _ => None,
        })
        .collect();
    for root in self.roots_ref(compute) {
        match root {
            // (Of a program that only walks structures, the structures'
            // views below: its root views are constants and tables.)
            Root::View(address) if use_ != crate::memory::Use::Reads => addresses.push(*address),
            Root::Constants(values) => constants.extend_from_slice(values),
            _ => {}
        }
    }
    addresses.extend(view_addresses.iter().map(|&(_, address)| address));
    crate::memory::ready(list, heap, &addresses, &written, &constants, use_, t.threads)
}

/// The bound heap holding `handle`.
pub(super) fn heap_of(&self, handle: u64) -> Option<&'static crate::descriptor::Heap> {
    self.heaps
        .iter()
        .filter(|&&h| h != 0)
        .map(|&h| crate::descriptor::heap(h as This))
        .find(|h| h.index(handle).is_some())
}

/// The draw that makes a mirror view's material mask reads the view's
/// colour: the 2D texture of 8 bits a channel among its tables' views.
pub(super) fn mirror_colour(&self, p: &HostPipeline) {
    for stage in &p.stages {
        let t = stage.translated();
        for u in t.used.iter().filter(|u| u.kind == ResourceType::Srv && u.root == RootType::Table) {
            let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot)) else {
                continue;
            };
            let Some(view) = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4) else {
                continue;
            };
            let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
            let View::Shader(resource, _) = view else {
                continue;
            };
            let Some(texture) = crate::resource::host_resource(resource as This) else {
                continue;
            };
            // SAFETY: a live resource.
            let d = unsafe { texture.GetDesc() };
            if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && matches!(d.Format.0, 27..=29) {
                crate::mirror::note_colour(resource);
                return;
            }
        }
    }
}

/// Before the sky is drawn into a mirror view's lit image (this draw's
/// first target): the light around, added there within the draw's
/// scissor. True if the pass was recorded (it leaves its own state on
/// the host list).
pub(super) fn mirror_light(&self, list: &HostList) -> bool {
    const RENDER_TARGET: u32 = 0x4;
    const PIXEL_SHADER_RESOURCE: u32 = 0x80;
    let (Some(&lit), Some(colour)) = (self.targets.first(), crate::mirror::colour()) else {
        return false;
    };
    if crate::mirror::level() == 0.0 || colour == lit {
        return false;
    }
    let rect = match (self.scissors.first(), self.viewports.first()) {
        (Some(rect), _) => *rect,
        (None, Some(v)) => RECT {
            left: v.TopLeftX as i32,
            top: v.TopLeftY as i32,
            right: (v.TopLeftX + v.Width) as i32,
            bottom: (v.TopLeftY + v.Height) as i32,
        },
        (None, None) => return false,
    };
    crate::list::ensure_state(list, lit as This, RENDER_TARGET);
    crate::list::ensure_state(list, colour as This, PIXEL_SHADER_RESOURCE);
    crate::mirror::light(list, lit as This, colour as This, rect)
}

/// Brings the host list up to date for a draw; false if the draw cannot
/// run on the host.
pub(super) fn prepare(&mut self, list: &HostList, indexed: bool) -> bool {
    self.prepare_for(list, indexed, false)
}

/// As [`State::prepare`], for draws (`mesh` false) or mesh dispatches.
pub(super) fn prepare_for(&mut self, list: &HostList, indexed: bool, mesh: bool) -> bool {
    #[cfg(feature = "diagnostics")]
    if crate::pipeline::is_skipped(self.pipeline as This) {
        return false;
    }
    // Under a sample mask: the pipeline whose pixel shader discards the
    // pixels it leaves out, once made (the plain one meanwhile).
    // (`VICTORY_SAMPLE_MASK=0`: the plain one always, as before #1407.)
    let masked = self
        .pixel_mask()
        .filter(|_| sample_mask_on())
        .and_then(|_| crate::pipeline::host_pipeline_masked(self.pipeline as This));
    self.trace_masked = masked.is_some() && crate::run_trace::recorder().is_some();
    let Some(p) = masked.or_else(|| crate::pipeline::host_pipeline(self.pipeline as This)) else {
        return false;
    };
    // The tracking of what the host list already has (`host_roots` and the
    // rest) is valid for one recording of one host list: another list, or
    // the same list after a reset began a new recording, has none of it
    // bound, so the tracking is cleared when either changed. Without
    // this, a pipeline whose root signature the previous recording bound
    // skipped `Set*RootSignature` on the new recording, whose draws the
    // driver refused at `Close` (0x80070057).
    let list_now = (std::ptr::from_ref(list) as usize, list.epoch());
    if self.host_list != list_now {
        self.host_list = list_now;
        self.host_pipeline = 0;
        self.host_roots = [0; 2];
        self.host_heaps = [0; 2];
        self.host_heaps_set = false;
    }
    if p.compute || p.mesh != mesh {
        once!(mesh, "a draw or mesh dispatch with another kind of pipeline");
        return false;
    }
    if p.rects && self.topology != RECTANGLES {
        // Its geometry stage would turn each triangle into a rectangle.
        once!("a rectangle pipeline drawn with another topology");
    }
    // A mirror's view (`crate::mirror`): the draw that makes its material
    // mask names the image of its surfaces' colour; right before the sky
    // is drawn into its lit image the light around is added there (the
    // view's own lighting has the sun's alone without the title's rays).
    if let Some(part) = p.stages.iter().find_map(|s| s.shader.mirror) {
        match part {
            crate::mirror::Part::Mask => self.mirror_colour(p),
            crate::mirror::Part::Sky => {
                if self.mirror_light(list) {
                    self.replay(list);
                }
            }
        }
    }
    if !self.bind(list, p, false) {
        return false;
    }
    let l = &list.list;
    // Vertex buffers the input layout reads.
    let mut views = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
    let mut count = 0;
    for (slot, (view, &v)) in views.iter_mut().zip(&self.vertex).enumerate() {
        if p.slots & 1 << slot == 0 {
            continue;
        }
        count = slot + 1;
        if v.address == 0 || v.size == 0 {
            continue;
        }
        let Some(shadow) = crate::shadow::find_any(v.address, u64::from(v.size)) else {
            continue;
        };
        shadow.refresh(list, v.address, u64::from(v.size));
        *view = D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: shadow.gpu(v.address),
            SizeInBytes: v.size.min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
            StrideInBytes: v.stride,
        };
    }
    // SAFETY: an open list; the views name live host buffers.
    unsafe {
        if count > 0 {
            l.IASetVertexBuffers(0, Some(&views[..count]));
        }
    }
    if indexed {
        let v = self.index;
        let Some(shadow) = crate::shadow::find_any(v.address, u64::from(v.size)) else {
            return false;
        };
        shadow.refresh(list, v.address, u64::from(v.size));
        let view = D3D12_INDEX_BUFFER_VIEW {
            BufferLocation: shadow.gpu(v.address),
            SizeInBytes: v.size.min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
            Format: DXGI_FORMAT(v.format as i32),
        };
        // SAFETY: an open list; the view names a live host buffer.
        unsafe { l.IASetIndexBuffer(Some(&view)) };
    }
    const RENDER_TARGET: u32 = 0x4;
    if !self.targets_synced {
        for &t in &self.targets {
            crate::list::ensure_state(list, t as This, RENDER_TARGET);
        }
        self.targets_synced = true;
    }
    if self.depth != 0 {
        // A depth texture shaders also write: what they wrote, first.
        list.twin_use(self.depth as This, false, true);
        // A view that writes neither plane keeps the texture readable:
        // the depth read state, together with the shader read states
        // if this draw's shaders read the same texture (the write state
        // put it out of the state those views need, and a move to it
        // and back for every such draw).
        let state = if self.depth_state == DEPTH_READ {
            let (tested, read) = TESTED_DEPTH.get();
            if read && tested == self.depth {
                DEPTH_READ | SHADER_RESOURCE
            } else {
                DEPTH_READ
            }
        } else {
            DEPTH_WRITE
        };
        if state != self.last_depth_state {
            crate::list::ensure_state(list, self.depth as This, state);
            self.last_depth_state = state;
        }
    }
    true
}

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

/// Binds a root UAV: a raw unordered access view of the title buffer's
/// host copy from `address` on, as a one-view table (a null view
/// without an address, without a host copy shaders can write, or at an
/// address not on 16 bytes), or as a root descriptor with
/// `VICTORY_ROOT_SRV_DIRECT=1` (the dispatch is dropped then if there
/// is nothing to bind). With `writes`, what the shader stored is copied
/// back into title memory when the list has run. False if the draw
/// must be dropped.
/// shortcut: a root view has no size: the view, the refresh and the
/// copy back cover all that is left of the title's buffer
/// (`VICTORY_ROOT_UAV_MB` sets a limit for all three).
pub(super) fn root_uav(
    &mut self,
    list: &HostList,
    address: Option<u64>,
    param: u32,
    compute: bool,
    writes: bool,
) -> bool {
    const UNORDERED: i32 = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0;
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let limit = *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_ROOT_UAV_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(u64::MAX, |mb| mb << 20)
    });
    let find = |a: u64| {
        let s = crate::shadow::find(a, 1)?;
        // SAFETY: a live buffer.
        let flags = unsafe { s.buffer.GetDesc() }.Flags;
        if flags.0 & UNORDERED == 0 {
            once!("a root UAV of a buffer whose host copy shaders cannot write");
            return None;
        }
        s.expose_gpu_write();
        Some(s)
    };
    let pipeline = self.pipeline;
    let ready = |a: u64, s: &std::sync::Arc<crate::shadow::Shadow>| {
        let len = s.root_left(a).min(limit);
        s.refresh(list, a, len);
        if writes {
            s.shader_writes(list, a, len, pipeline);
        }
    };
    if !crate::pipeline::host::bounded_root_srvs() {
        let Some((a, s)) = address.and_then(|a| Some((a, find(a)?))) else {
            once!("a root UAV with nothing to bind: the draw is dropped");
            return false;
        };
        ready(a, &s);
        // From the 16 bytes below: the shader adds the rest.
        // SAFETY: a live buffer.
        let base = unsafe { s.buffer.GetGPUVirtualAddress() };
        let gpu = base + ((s.gpu(a) - base) & !15);
        // SAFETY: an open list; the address is in a live buffer.
        unsafe {
            if compute {
                list.list.SetComputeRootUnorderedAccessView(param, gpu);
            } else {
                list.list.SetGraphicsRootUnorderedAccessView(param, gpu);
            }
        }
        return true;
    }
    let heap = match self.heaps[0] {
        0 => None,
        h => Some(crate::descriptor::heap(h as This)),
    };
    let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
        once!("a root UAV without a bound view heap: the draw is dropped");
        return false;
    };
    let key = (std::ptr::from_ref(heap) as usize, address.unwrap_or(0));
    let index = if let Some(&(index, ref shadow)) = self.root_uav_slots.get(&key) {
        if let Some((a, s)) = address.zip(shadow.as_ref()) {
            ready(a, s);
        }
        index
    } else {
        let shadow = address.and_then(|a| find(a).map(|s| (a, s)));
        let Some(index) = host.dynamic(1).or_else(|| unparked_room(key.0, host, 1)).or_else(|| {
            crate::host::settle_for_fence();
            host.dynamic(1)
        }) else {
            return false;
        };
        self.dynamic.push((key.0, host.id(), index, 1));
        if let Some((a, s)) = &shadow {
            // SAFETY: a live buffer.
            let base = unsafe { s.buffer.GetGPUVirtualAddress() };
            let offset = s.gpu(*a) - base;
            // Raw views start on 16 bytes: from the 16 bytes
            // below, and the shader adds the rest to its offsets
            // (`victory_shader::emit::USER_VIEW_BIAS`). (An address
            // not on 16 bytes got a null view at first: the
            // builder's counters are at such addresses.)
            let bias = offset & 15;
            host.raw_uav_at(index, &s.buffer, offset - bias, s.root_left(*a).min(limit) + bias);
            ready(*a, s);
        } else {
            host.null_raw_uav_at(index);
        }
        self.root_uav_slots
            .insert(key, (index, shadow.map(|(_, s)| s)));
        index
    };
    let handle = host.gpu_handle(index);
    // SAFETY: an open list; the slot is in the bound view heap.
    unsafe {
        if compute {
            list.list.SetComputeRootDescriptorTable(param, handle);
        } else {
            list.list.SetGraphicsRootDescriptorTable(param, handle);
        }
    }
    true
}

/// Binds a root SRV as a one-view table
/// ([`crate::pipeline::host::bounded_root_srvs`]): a raw view of the
/// title buffer's host copy from `address` to the copy's end, or a null
/// view (no address, no host copy, or an address not on 16 bytes). One
/// dynamic slot per address per list, given back with the list's
/// others. False if no slot could be had or no view heap is bound.
pub(super) fn root_srv_table(
    &mut self,
    list: &HostList,
    address: Option<u64>,
    param: u32,
    compute: bool,
    biased: bool,
) -> bool {
    let heap = match self.heaps[0] {
        0 => None,
        h => Some(crate::descriptor::heap(h as This)),
    };
    let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
        once!("a root SRV without a bound view heap: the draw is dropped");
        return false;
    };
    // A view that begins early is another view than one that does not
    // (title addresses stay below bit 63).
    let key = (
        std::ptr::from_ref(heap) as usize,
        address.unwrap_or(0) | u64::from(biased) << 63,
    );
    let index = if let Some((index, shadow)) = self.root_srv_slots.get(&key).map(|(i, s)| (*i, s.clone())) {
        // As for root descriptors (`root_view`): all that is left of the
        // buffer is brought up to date. The first 1 MiB only left what lay
        // past it stale (most mesh vertex streams reach further).
        if let Some((a, s)) = address.zip(shadow.as_ref()) {
            self.refresh_tail(list, s, a);
        }
        index
    } else {
        let shadow = address.and_then(|a| crate::shadow::find(a, 1).map(|s| (a, s)));
        let Some(index) = host.dynamic(1).or_else(|| unparked_room(key.0, host, 1)).or_else(|| {
            crate::host::settle_for_fence();
            host.dynamic(1)
        }) else {
            return false;
        };
        self.dynamic.push((key.0, host.id(), index, 1));
        match &shadow {
            Some((a, s)) => {
                // SAFETY: a live buffer.
                let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                let offset = s.gpu(*a) - base;
                if biased {
                    // From the 16 bytes below; the shader adds the
                    // rest (`victory_shader::emit::USER_VIEW_BIAS`).
                    let bias = offset & 15;
                    host.raw_at(index, &s.buffer, offset - bias, s.root_left(*a) + bias);
                } else if offset.is_multiple_of(16) {
                    host.raw_at(index, &s.buffer, offset, s.root_left(*a));
                } else {
                    // Raw views start on 16 bytes; one from the
                    // aligned start would shift every read.
                    once!(
                        address = format_args!("{a:#x}"),
                        "a root SRV not on 16 bytes reads zeros"
                    );
                    host.null_raw_at(index);
                }
                self.refresh_tail(list, s, *a);
            }
            None => host.null_raw_at(index),
        }
        self.root_srv_slots
            .insert(key, (index, shadow.map(|(_, s)| s)));
        index
    };
    let handle = host.gpu_handle(index);
    // SAFETY: an open list; the slot is in the bound view heap.
    unsafe {
        if compute {
            list.list.SetComputeRootDescriptorTable(param, handle);
        } else {
            list.list.SetGraphicsRootDescriptorTable(param, handle);
        }
    }
    true
}

/// [`root_view`], or what it gave for the same view earlier in the list
/// when nothing it looks at has moved since (`root_views`). Draws mostly
/// bind the root views the draw before bound.
pub(super) fn root_view(&mut self, list: &HostList, address: u64, srv: bool) -> Option<u64> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| crate::switch::on("VICTORY_ROOT_SAME")) {
        return root_view(list, address, srv);
    }
    let key = (address, u64::from(srv));
    let at = (list.epoch(), crate::shadow::changes());
    if let Some(&(epoch, changes, gpu, _len)) = self.root_views.get(&key)
        && (epoch, changes) == at
    {
        #[cfg(feature = "diagnostics")]
        {
            crate::copystat::add(crate::copystat::C::RootSameHit, 1);
            crate::book::root(gpu, _len);
        }
        return Some(gpu);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::RootSameMiss, 1);
    let (gpu, len) = root_view_len(list, address, srv)?;
    if let Some(len) = len {
        self.root_views.insert(key, (at.0, at.1, gpu, len));
    }
    Some(gpu)
}

/// Brings a host copy up to date from `address` to its end for a root
/// SRV table, less what an earlier tail of the list since its last
/// title write already asked for (`root_tails`). With
/// `VICTORY_ROOT_TAILS` unset every one is asked in full, as before.
pub(super) fn refresh_tail(&mut self, list: &HostList, s: &std::sync::Arc<crate::shadow::Shadow>, address: u64) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let left = s.root_left(address);
    if !*ON.get_or_init(|| crate::switch::on("VICTORY_ROOT_TAILS")) {
        s.refresh(list, address, left);
        return;
    }
    let epoch = list.epoch();
    let key = (std::sync::Arc::as_ptr(s) as usize, address + left);
    let low = match self.root_tails.get(&key) {
        Some(&(e, low)) if e == epoch => low,
        _ => u64::MAX,
    };
    let len = left.min(low.saturating_sub(address));
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::RootTailAsked, left);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::RootTailCovered, left - len);
    if len > 0 {
        s.refresh(list, address, len);
        self.root_tails.insert(key, (epoch, address));
    }
}

/// For a shader that picks buffers from the view heap by an index it
/// computes (SM 6.6 dynamic resources): the GPU address of the heap's
/// table of element strides, with every buffer view of the heap given
/// its host slot and its memory brought up to date when `list` is
/// submitted. Tables tell us which views a draw reads; nothing tells
/// us which of the heap's a computed index names, so all of them are
/// made ready, once per list.
/// shortcut: the buffers are read, not written: what such a shader
/// writes through a picked unordered access view stays in the host
/// copy. A list refreshes them where it first runs such a shader;
/// title writes recorded later in the same list are not seen.
pub(super) fn heap_buffers(&self, list: &HostList) -> Option<u64> {
    let heap = self
        .heaps
        .iter()
        .filter(|&&h| h != 0)
        .map(|&h| crate::descriptor::heap(h as This))
        .find(|h| !h.samplers())?;
    let host = heap.host()?;
    let gpu = host.strides_gpu()?;
    // Stride buffers have aligned GPU addresses. Tag the list key so it
    // is distinct from aligned guest resource pointers.
    if !list.first_use(gpu as usize | 1) {
        return Some(gpu);
    }
    // The list may outlive the title's heap object, which owns the table.
    if let Some(buffer) = host.strides_buffer() {
        list.keep(buffer);
    }
    // The pass itself once per frame: per list it ran up to 51 times a
    // frame over 81,000 views and 4,100 host copies, 18 s of every
    // frame (2026-11-24, run 11).
    // shortcut: what the title writes into such buffers between lists
    // of one frame is seen a frame late.
    let frame = crate::frame::current();
    if host.buffer_frame.swap(frame, Ordering::Relaxed) == frame {
        return Some(gpu);
    }
    let started = std::time::Instant::now();
    let mut stage = crate::timeline::span("the heap pass: begun, or done here");
    if crate::host::aside::on() {
        let at = std::ptr::from_ref(heap) as usize;
        list.refreshes_coming(move || {
            crate::descriptor::with_heap(at, |heap| {
                // The list retains the original stride buffer. A newly
                // allocated heap at the same CPU address has another one.
                heap.host().filter(|h| h.strides_gpu() == Some(gpu)).map(|h| heap_buffer_pass(heap, h, frame))
            })
                .flatten()
                .unwrap_or_default()
        });
    } else {
        for (shadow, from, to) in heap_buffer_pass(heap, host, frame) {
            shadow.refresh(list, from, to - from);
        }
    }
    #[cfg(feature = "diagnostics")]
    let refreshed = std::time::Instant::now();
    stage.next("the heap pass: textures");
    let _ = self.heap_textures(list, heap, host, None);
    stage.end();
    #[cfg(feature = "diagnostics")]
    HEAP_SPLIT[2].fetch_add(refreshed.elapsed().as_nanos() as u64, Ordering::Relaxed);
    HEAP_BUFFER_PASSES.fetch_add(1, Ordering::Relaxed);
    HEAP_BUFFER_MICROS.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    crate::cores::log::note(crate::cores::log::HEAP, started.elapsed().as_micros() as u64);
    Some(gpu)
}

/// The GPU address of the bound view heap's stride/kind table without
/// running the bindless heap buffer/texture sweep (for shaders that only
/// inspect descriptors already mirrored via their descriptor tables).
pub(super) fn heap_strides(&self, list: &HostList, addresses: bool) -> Option<u64> {
    let heap = self
        .heaps
        .iter()
        .filter(|&&h| h != 0)
        .map(|&h| crate::descriptor::heap(h as This))
        .find(|h| !h.samplers())?;
    let host = heap.host()?;
    let gpu = host.strides_gpu()?;
    // Tag bit 1 (distinct from `heap_buffers`'s `| 1` and aligned guest pointers).
    if list.first_use(gpu as usize | 2)
        && let Some(buffer) = host.strides_buffer()
    {
        list.keep(buffer);
    }
    if addresses { host.view_addresses_gpu() } else { Some(gpu) }
}

/// Ensures textures claimed by background copy-queue uploads
/// (`VICTORY_UPLOAD_AHEAD=1`) or deferred behind the `neutral()` gray
/// stand-in (`VICTORY_SHOW_AFTER=1` / `shows_other`) have finished
/// uploading and flipped to their real descriptors before a one-shot
/// decoration bake draw samples them.
pub(super) fn flush_for_bake(
    &self,
    list: &HostList,
    host: &crate::descriptor::host::HostHeap,
    mut sync: Option<&mut BakeSync>,
) {
    static RESCUED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    let drained = crate::texture::ahead::drain();
    let mut settled = false;
    let mut flipped = 0usize;
    for _ in 0..4 {
        let need_settle = host.needs_gpu_settle_for_bake();
        if need_settle {
            settled = true;
            crate::host::settle_for_fence();
        }
        flipped += host.texture_views_remade();
        flipped += host.texture_slots_flip();
        if !need_settle || !host.needs_gpu_settle_for_bake() {
            break;
        }
    }
    let pending = host.take_pending_list_flips();
    let mut promoted = 0usize;
    if !pending.is_empty() {
        let this_list = (std::ptr::from_ref(list) as usize, list.epoch());
        let sampled = UsedResource {
            kind: ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        };
        for item in pending {
            let (origin, index, handle, key) = (item.origin, item.index(), item.handle(), item.key());
            if !host.slot_still_at(handle, key) {
                continue;
            }
            let Some(view) = crate::descriptor::view(handle) else {
                continue;
            };
            if let View::Placed(_, resource, desc) = &view {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let len = crate::resource::placed_bytes(resource).unwrap_or(1);
                if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                    host.restore_pending_list_flip(item);
                    continue;
                }
            }
            if sync.is_some() || origin != this_list {
                let placed = crate::descriptor::host::placed_texture(&view);
                if let Some(&View::Shader(resource, _)) = placed.as_ref().or(Some(&view)) {
                    let resource = resource as This;
                    let Ok(texture) = crate::resource::host_resource_for_upload(resource) else {
                        host.restore_pending_list_flip(item);
                        continue;
                    };
                    let title_fills = texture.is_some_and(crate::texture::title_written);
                    let first = match (&placed, &view) {
                        (Some(_), View::Placed(_, _, desc)) => crate::resource::first_mip(desc),
                        _ => 0,
                    };
                    if let (Some(sync), Some(copy)) = (sync.as_deref_mut(), crate::resource::host_copy(resource)) {
                        sync.keep.push(copy);
                    }
                    if title_fills
                        && !crate::texture::ahead::there(resource)
                        && (sync.is_some() || !crate::texture::unchanged(resource, first))
                    {
                        let was_staged = crate::texture::is_staged(resource);
                        let _ = crate::residency::take_staging_deferred();
                        readable(list, sampled.kind, &view);
                        let failed = crate::residency::take_staging_deferred() || crate::residency::upload_refused();
                        if !was_staged {
                            crate::texture::unstage(resource);
                        }
                        if failed {
                            host.restore_pending_list_flip(item);
                            continue;
                        }
                    }
                }
            }
            if let Some(sync) = sync.as_deref_mut() {
                sync.publish.push((index, handle, key));
            } else {
                let _ = host.mirror(index, handle, true);
            }
            promoted += 1;
        }
    }
    if drained > 0 || settled || flipped > 0 || promoted > 0 {
        let n = RESCUED[0].fetch_add(1, Ordering::Relaxed) + 1;
        let all_drained = RESCUED[1].fetch_add(drained as u64, Ordering::Relaxed) + drained as u64;
        let all_flipped = RESCUED[2].fetch_add(flipped as u64, Ordering::Relaxed) + flipped as u64;
        let all_promoted = RESCUED[3].fetch_add(promoted as u64, Ordering::Relaxed) + promoted as u64;
        if n.is_power_of_two() {
            tracing::info!(
                frame = crate::frame::current(),
                flushes = n,
                drained_ahead = all_drained,
                flipped = all_flipped,
                promoted_from_lists = all_promoted,
                settled,
                "flushed deferred texture stand-ins before decoration bake"
            );
        }
    }
}
}
