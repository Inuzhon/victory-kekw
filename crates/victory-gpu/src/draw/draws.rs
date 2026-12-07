use super::*;

impl State {
pub(crate) fn draw(
    &mut self,
    list: &HostList,
    vertices: u32,
    instances: u32,
    first: u32,
    first_instance: u32,
) {
    self.window = None;
    #[cfg(feature = "diagnostics")]
    self.trace("draw", vertices, first);
    if crate::streamline::hudless_wanted() {
        self.before_shown_target(list, vertices == 3 && instances == 1);
    }
    let ready = self.prepare(list, false);
    // A pipeline with the rectangle geometry stage draws the title's
    // vertices as they are; any other gets its rectangles expanded.
    let rects = self.topology == RECTANGLES && !self.completes_rects();
    let expanded = if rects {
        (vertices / 3).checked_mul(6)
    } else {
        Some(vertices)
    };
    let ran = ready
        && expanded.is_some()
        && (!rects || self.rectangles(list, vertices, first));
    if ran {
        // Rectangles were expanded into their own vertex buffers.
        let (count, from) = if rects {
            (expanded.unwrap_or(0), 0)
        } else {
            (vertices, first)
        };
        #[cfg(feature = "diagnostics")]
        list.note_op(|| self.op_text(format!("draw {count}x{instances}"), false));
        let frontend = if count == 3 && instances == 1 { self.native_frontend_viewport() } else { None };
        if let Some(viewport) = frontend {
            viewports(list, &[viewport]);
        }
        // SAFETY: an open list with everything set.
        unsafe {
            list.list
                .DrawInstanced(count, instances, from, first_instance)
        };
        if frontend.is_some() {
            viewports(list, &self.viewports);
        }
        if count == 3 && instances == 1 {
            self.record_framegen_camera(list);
        }
        self.drew(crate::pipeline::host_pipeline(self.pipeline as This), Some(list));
        self.finish_depth_writes(list);
        DRAWN.fetch_add(1, Ordering::Relaxed);
    }
    if !ran {
        list.taint_queries();
        DROPPED.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        dropped(self.pipeline);
    }
}

/// With frame generation (`crate::streamline`), before a draw into one
/// colour target without depth: if the target is one the title presents,
/// the draw is told there, where the colour without the interface is
/// copied in front of the title's interface composite. `triangle`: one
/// triangle, one instance (the composite's shape). Only copies and
/// barriers are recorded; the target is moved back to a render target by
/// the draw's own preparation.
pub(super) fn before_shown_target(&self, list: &HostList, triangle: bool) {
    if self.depth != 0 {
        return;
    }
    let &[target] = self.targets.as_slice() else {
        return;
    };
    let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
        return;
    };
    if p.compute || p.mesh {
        return;
    }
    crate::streamline::before_target_draw(list, target as This, p, triangle);
}

/// Whether the bound pipeline completes rectangles itself, in the
/// geometry stage rectangle pipelines get (`HostPipeline::rects`).
pub(super) fn completes_rects(&self) -> bool {
    crate::pipeline::host_pipeline(self.pipeline as This).is_some_and(|p| p.rects)
}

/// With a 1440p output (`VICTORY_NATIVE_1440P=1`, set by the runner when
/// it patches the image for it): the frontend's last triangle is drawn
/// in output pixels, but some screens project it against the legacy
/// 3840x2160 canvas; for that draw the viewport is the canvas, so that
/// the projection lands on the 2560x1440 target. The scissor and target
/// stay 1440p. From DexNom's fork (`State::native_frontend_viewport`,
/// GPL-3.0-or-later).
pub(super) fn native_frontend_viewport(&self) -> Option<D3D12_VIEWPORT> {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var("VICTORY_NATIVE_1440P").as_deref() == Ok("1"))
        || self.depth != 0
    {
        return None;
    }
    let [viewport] = self.viewports.as_slice() else {
        return None;
    };
    if (viewport.TopLeftX, viewport.TopLeftY, viewport.Width, viewport.Height) != (0.0, 0.0, 2560.0, 1440.0) {
        return None;
    }
    let pipeline = crate::pipeline::host_pipeline(self.pipeline as This)?;
    if !pipeline.stages.iter().any(|stage| stage.shader.hash == "0602c2384acbb3b2")
        || !pipeline.stages.iter().any(|stage| stage.shader.hash == "a78d088fa55aa495")
    {
        return None;
    }
    let Root::Table(table) = self.roots_ref(false).first()? else {
        return None;
    };
    let View::Constant(address, 480) = crate::descriptor::view(table.checked_add(64)?)? else {
        return None;
    };
    let mut matrix = [0u8; 64];
    if !crate::host::read_into(address.checked_add(64)? as *const u8, &mut matrix) {
        return None;
    }
    #[rustfmt::skip]
    let legacy_projection: [f32; 16] = [
        2.0 / 3840.0, 0.0, 0.0, 0.0,
        0.0, -2.0 / 2160.0, 0.0, 0.0,
        0.0, 0.0, -1.0, 0.0,
        -1.0, 1.0, 0.0, 1.0,
    ];
    if !matrix.as_chunks::<4>().0.iter().zip(legacy_projection).all(|(word, expected)| f32::from_le_bytes(*word) == expected)
    {
        return None;
    }
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| tracing::info!("the frontend's legacy 4K projection drawn on the 1440p target"));
    Some(D3D12_VIEWPORT { Width: 3840.0, Height: 2160.0, ..*viewport })
}

/// Binds vertex buffers holding the rectangles of vertices `first..first
/// + count` as triangles, made when the list is submitted.
pub(super) fn rectangles(&self, list: &HostList, count: u32, first: u32) -> bool {
    let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
        return false;
    };
    for slot in 0..32 {
        let elements: Vec<(u32, u32)> = p
            .inputs
            .iter()
            .filter(|e| e.slot == slot && !e.per_instance)
            .map(|e| (e.offset, e.format))
            .collect();
        if elements.is_empty() {
            continue;
        }
        let v = self.vertex[slot as usize];
        let Some((from, src_bytes, dst_bytes)) = rectangle_vertex_bounds(v, count, first)
            .filter(|&(from, src_bytes, _)| crate::shadow::find(from, src_bytes).is_some())
        else {
            once!(slot, "rectangle vertices outside their buffer");
            return false;
        };
        let Some((gpu, to)) = list.scratch(u64::from(dst_bytes)) else {
            return false;
        };
        let (from, to, stride) = (from as usize, to as usize, v.stride as usize);
        let (src_len, dst_len) = (src_bytes as usize, dst_bytes as usize);
        list.defer_host_read(from, src_len, move || {
            // The vertices are read through the kernel, at submission; in
            // place only if that fails, with no change of mapping under
            // the read (see `crate::watch::title_memory_reading`): while
            // the world streams a change is under way most of the time,
            // and this is the thread that submits.
            let mut read = vec![0u8; src_len];
            let held = (!crate::host::read_into(from as *const u8, &mut read)).then(crate::watch::title_memory_reading);
            // SAFETY: the vertices lie in a title buffer (checked when
            // recorded) and the scratch memory is the list's.
            let (src, dst) = unsafe {
                (
                    if held.is_some() { std::slice::from_raw_parts(from as *const u8, src_len) } else { &read[..] },
                    std::slice::from_raw_parts_mut(to as *mut u8, dst_len),
                )
            };
            crate::primitive::expand_rects(src, dst, stride, &elements);
        });
        let view = D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: gpu,
            SizeInBytes: dst_bytes,
            StrideInBytes: v.stride,
        };
        // SAFETY: an open list; the view names live scratch memory.
        unsafe { list.list.IASetVertexBuffers(slot, Some(&[view])) };
    }
    true
}

pub(crate) fn draw_indexed(
    &mut self,
    list: &HostList,
    indices: u32,
    instances: u32,
    first: u32,
    base: i32,
    first_instance: u32,
) {
    self.window = None;
    #[cfg(feature = "diagnostics")]
    self.trace("indexed", indices, first);
    if crate::streamline::hudless_wanted() {
        self.before_shown_target(list, false);
    }
    // Indexed rectangles are drawn by the rectangle geometry stage
    // alone (nothing expands them on the CPU).
    let lost = self.topology == RECTANGLES && !self.completes_rects();
    if lost {
        once!("indexed rectangles not drawn");
    }
    let ran = !lost && self.prepare(list, true);
    if ran {
        #[cfg(feature = "diagnostics")]
        list.note_op(|| self.op_text(format!("indexed {indices}x{instances}"), false));
        // SAFETY: an open list with everything set.
        unsafe {
            list.list
                .DrawIndexedInstanced(indices, instances, first, base, first_instance)
        };
        self.drew(crate::pipeline::host_pipeline(self.pipeline as This), Some(list));
        self.finish_depth_writes(list);
        DRAWN.fetch_add(1, Ordering::Relaxed);
    }
    if !ran {
        list.taint_queries();
        DROPPED.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        dropped(self.pipeline);
    }
}

pub(super) fn finish_depth_writes(&mut self, list: &HostList) {
    if list.twins_written() {
        self.replay(list);
    }
}

/// Shaders that can write buffers were recorded: arguments may be others
/// from here on.
pub(super) fn buffers_written(&mut self) {
    self.mesh_arguments_ordered = false;
    self.quiet = false;
    match &mut self.batch {
        Some(batch) if batches() >= 2 => batch.wrote = true,
        batch => *batch = None,
    }
}

/// `VICTORY_BARRIER_STATS`: what a dispatch of `p` touches, from its bindings (`None`: not known).
pub(super) fn barstat_access(&self, p: &HostPipeline, compute: bool) -> Option<crate::barstat::Access> {
    use crate::barstat::{Access, Key};
    let mut a = Access::default();
    let roots = self.roots_ref(compute);
    // A view as the shader reads or writes it; false if it is not understood.
    let view = |a: &mut Access, v: &View| -> bool {
        let (resource, counter, write) = match v {
            View::Constant(address, size) => {
                a.range(*address, u64::from(*size), false);
                return true;
            }
            View::Sampler(_) | View::ConsoleSampler(_) => return true,
            View::Placed(..) => return false,
            View::Shader(r, _) => (*r, 0, false),
            View::Unordered(r, c, _) => (*r, *c, true),
        };
        let one = |a: &mut Access, r: usize, range: Option<(u64, u64)>| -> bool {
            if let Some((at, len)) = range {
                a.range(at, len, write);
            } else if let Some((data, size)) = crate::resource::buffer_bytes(r as This) {
                a.range(data as u64, size, write);
            } else if crate::resource::alias_of(r as This).is_some() {
                return false;
            } else {
                let twin = crate::resource::twin_resource(r as This).map(|t| t.as_raw() as usize);
                let host = crate::resource::host_resource(r as This).map(|t| t.as_raw() as usize);
                if twin.is_none() && host.is_none() {
                    return false;
                }
                for t in twin.into_iter().chain(host) {
                    a.0.push((Key::Texture(t), write));
                }
            }
            true
        };
        if !one(a, resource, crate::descriptor::host::buffer_range(v).filter(|r| r.1 > 0)) {
            return false;
        }
        counter == 0 || one(a, counter, None)
    };
    for stage in &p.stages {
        let t = stage.translated();
        if stage.root_srvs.iter().any(|b| b.slot == victory_shader::emit::SLOT_MEMORY || b.slot == victory_shader::emit::SLOT_STRIDES) {
            return None;
        }
        for group in &t.tables.groups {
            if !group.indexed.is_empty() {
                return None;
            }
            let Some(&Root::Table(table)) = roots.get(usize::from(group.slot)) else {
                return None;
            };
            for u in &group.entries {
                let v = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4)?;
                if !view(&mut a, &v) {
                    return None;
                }
            }
        }
        for (views, write) in [(&stage.root_cbvs, false), (&stage.root_srvs, false), (&stage.root_uavs, true)] {
            for &RootViewBinding { slot, .. } in views {
                if slot == victory_shader::emit::SLOT_FAULTS || slot == victory_shader::emit::SLOT_TABLE_STRIDES {
                    continue;
                }
                let Some(&Root::View(address)) = roots.get(usize::from(slot)) else {
                    return None;
                };
                let (start, len) = crate::shadow::extent(address)?;
                a.range(address, start + len - address.min(start + len), write);
            }
        }
    }
    Some(a)
}

/// Confirms that the guest targets still name the two actual host RTVs.
#[cfg(feature = "diagnostics")]
pub(super) fn early_rtv_bindings(&self) -> Option<(
    [std::sync::Arc<crate::resource::HostTexture>; 2],
    [Option<&D3D12_RENDER_TARGET_VIEW_DESC>; 2],
)> {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;

    let bound = self.host_targets.as_ref()?;
    let (Some(bound_rt0), rt0_view) = bound.colour.first()? else { return None };
    let (Some(bound_rt1), rt1_view) = bound.colour.get(1)? else { return None };
    let raw_rt0 = *self.targets.first()? as This;
    let raw_rt1 = *self.targets.get(1)? as This;
    let rt0 = crate::resource::made_copy(raw_rt0)?;
    let rt1 = crate::resource::made_copy(raw_rt1)?;
    if rt0.texture.as_raw() != bound_rt0.as_raw() || rt1.texture.as_raw() != bound_rt1.as_raw()
        || rt0.serial == rt1.serial || crate::resource::is_aliased(raw_rt1)
    {
        return None;
    }
    if rt1_view.as_ref().is_some_and(|view| {
        view.Format != DXGI_FORMAT_R8G8B8A8_UNORM || !Self::rtv_uses_subresource_zero(view)
    }) {
        return None;
    }
    Some(([rt0, rt1], [rt0_view.as_ref(), rt1_view.as_ref()]))
}

#[cfg(feature = "diagnostics")]
pub(super) fn rtv_uses_subresource_zero(view: &D3D12_RENDER_TARGET_VIEW_DESC) -> bool {
    if view.ViewDimension != D3D12_RTV_DIMENSION_TEXTURE2D {
        return false;
    }
    // SAFETY: the RTV dimension identifies this union member.
    let plane = unsafe { view.Anonymous.Texture2D };
    plane.MipSlice == 0 && plane.PlaneSlice == 0
}

/// A draw with the pipeline `p` was recorded (as [`State::buffers_written`]
/// if its shaders can store to buffers).
pub(super) fn drew(&mut self, p: Option<&HostPipeline>, _list: Option<&HostList>) {
    #[cfg(feature = "diagnostics")]
    self.note_gbuffer_draw(p, _list, false, None);
    self.draw_bookkeeping(p);
}

#[cfg(feature = "diagnostics")]
pub(super) fn keep_skin_output(&self, compute: &crate::pipeline::host::Stage, keep_stores: bool, writeback: bool) {
    // The recorded skinning program stores packed vertices through RAW
    // UAV [4]+25. Resolve the real guest view before table refreshes.
    // This experiment does not select the alternate output at [4]+24.
    let Some(word) = compute.translated().host.user_data.iter().find(|word| word.index == 4 && word.root == RootType::Table) else {
        return;
    };
    let Some(&Root::Table(table)) = self.roots_ref(true).get(usize::from(word.slot)) else { return };
    let Some(handle) = table.checked_add(25 * 32) else { return };
    let Some(heap) = self.heap_of(table) else { return };
    if heap.index(handle).is_none() {
        return;
    }
    let Some(view @ (View::Unordered(..) | View::Placed(true, ..))) = crate::descriptor::view(handle) else { return };
    let Some((copy, guest, len)) = crate::descriptor::host::buffer_copy(&view) else { return };
    if keep_stores && copy.carded() && !copy.stores_kept() {
        copy.keep_stores();
        tracing::info!(
            shadow = copy.id(), guest = format_args!("{guest:#x}"), len,
            "skinning buffer uses changed-word uploads (VICTORY_DIAG_SKIN_KEEP_STORES)"
        );
    }
    if writeback && copy.require_skin_writeback() {
        let (_, bytes) = copy.span();
        tracing::info!(
            shadow = copy.id(), guest = format_args!("{guest:#x}"), bytes, view_bytes = len,
            "skinning buffer keeps WC copy-back (VICTORY_DIAG_SKIN_WRITEBACK)"
        );
    }
}

#[cfg(feature = "diagnostics")]
pub(super) fn material_binding(
    &self,
    stage: &crate::pipeline::host::Stage,
    values: &[u32],
) -> Result<crate::capture::material::Binding, &'static str> {
    use crate::capture::material::{Binding, Slot};
    let roots = self.roots_ref(false);
    let stage = stage.translated();
    // The shader reads the material SRV at u8+160 dwords and its row
    // selector at byte 28 of the CBV at u9+56 dwords. Use the same host
    // slots as the translated shader, including fresh descriptor tables.
    let binding = |index: u32, dwords: u32| {
        let data = stage.host.user_data.iter().find(|word| word.index == index && word.root == RootType::Table)?;
        let Some(Root::Table(table)) = roots.get(usize::from(data.slot)) else { return None };
        let byte_offset = dwords * 4;
        let handle = table.checked_add(u64::from(byte_offset))?;
        let heap = self.heap_of(handle)?;
        let host = heap.host()?;
        // Fresh tables use slots beyond the title range. The resource
        // lookup below checks both title and dynamic slot bounds.
        let slot = values.get(index as usize)?.checked_add(byte_offset)? >> 5;
        let identity = Slot { heap: std::ptr::from_ref(heap) as usize, heap_id: host.id(), index: slot };
        Some((crate::descriptor::view(handle)?, identity, host))
    };
    let (view, srv, host) = binding(8, 160).ok_or("material SRV unavailable")?;
    let (shadow, base, bytes) = crate::descriptor::host::buffer_copy(&view).ok_or("material SRV has no shadow")?;
    if host.shows(srv.index, &shadow.buffer) != Some(true) {
        return Err("material host slot shows a different shadow");
    }
    let Some((View::Constant(address, size), cbv, host)) = binding(9, 56) else {
        return Err("material selector CBV unavailable");
    };
    if size < 32 {
        return Err("material selector CBV is too small");
    }
    let cbv_buffer = host.shown(cbv.index).ok_or("material selector host slot has no buffer")?;
    let selector = address.checked_add(28).ok_or("material selector address overflow")?;
    Ok(Binding { shadow, base, bytes, srv, selector, cbv, cbv_buffer })
}

#[cfg(feature = "diagnostics")]
pub(super) fn note_skin_banks(&self, sample: &mut crate::capture::dlss::CbvSample, mesh: &crate::pipeline::host::Stage) {
    use crate::capture::dlss::SkinBank;
    const OFFSETS: [u64; 6] = [0xf2188, 0xf2358, 0xfa2f8, 0xfa308, 0xfa318, 0x1037f8];
    let Some(word) = mesh.translated().host.user_data.iter().find(|word| word.index == 8 && word.root == RootType::Table) else {
        return;
    };
    let Some(&Root::Table(table)) = self.roots_ref(false).get(usize::from(word.slot)) else { return };
    let Some(heap) = self.heap_of(table) else { return };
    let Some(host) = heap.host() else { return };
    let Some(base_index) = heap.index(table) else { return };
    let Some(host_base) = self.skin_heap_base else { return };
    for bank in [33, 84] {
        // The exact mesh shader reads table byte offset plus bank * 32,
        // then shifts by five and clamps the shader-visible heap index.
        let index = (host_base.wrapping_add(bank * 32) >> 5).min(999_999);
        let guest_index = base_index + bank;
        let guest_range = heap.handle(guest_index).and_then(crate::descriptor::view)
            .as_ref().and_then(crate::descriptor::host::buffer_range);
        let shown = host.shown(index);
        let (mut shadow, mut guest_words) = (None, Vec::new());
        if let Some((base, len)) = guest_range {
            if let Some(buffer) = &shown {
                shadow = crate::shadow::peek_overlapping(base, 1).into_iter()
                    .find(|copy| copy.buffer.as_raw() == buffer.as_raw())
                    .map(|copy| (copy.id(), copy.carded(), copy.written(), copy.stores_kept()));
            }
            for offset in OFFSETS.into_iter().filter(|offset| offset + 4 <= len) {
                let mut raw = [0; 4];
                let value = base.checked_add(offset)
                    .filter(|&address| crate::host::read_into(address as *const u8, &mut raw))
                    .map(|_| u32::from_le_bytes(raw));
                guest_words.push((offset, value));
            }
        }
        sample.skin_bank(SkinBank {
            bank, root: word.slot, index, guest_index, heap_id: host.id(), guest_range,
            // SAFETY: the retained buffer is the native SRV backing in this host slot.
            host_buffer: shown.map(|buffer| unsafe { (buffer.GetGPUVirtualAddress(), buffer.GetDesc().Width) }),
            shadow, guest_words,
        });
    }
}

#[cfg(feature = "diagnostics")]
pub(super) fn note_gbuffer_draw(
    &self,
    p: Option<&HostPipeline>,
    list: Option<&HostList>,
    native_mesh_indirect: bool,
    third_draw: Option<Box<crate::capture::dlss::ThirdDrawSample>>,
) {
    if let Some(p) = p {
        use crate::capture::dlss;
        dlss::note_skin_targets(p, &self.targets, self.depth as This);
        if let Some(list) = list && let Some(mut sample) = dlss::cbv_sample(p, &self.targets) {
            if (dlss::early_rt1_enabled() || dlss::third_draw_enabled())
                && let Some((targets, _)) = self.early_rtv_bindings()
            {
                sample.note_early_rtvs(targets.each_ref().map(|target| target.serial));
            }
            if native_mesh_indirect {
                sample.note_native_mesh_indirect();
            }
            let roots = self.roots_ref(false);
            for stage in &p.stages {
                let label = match stage.shader.hash.as_str() {
                    dlss::CBV_MESH => "mesh",
                    dlss::CBV_PIXEL => "pixel",
                    _ => continue,
                };
                if label == "mesh" && third_draw.is_some() && crate::switch::on("VICTORY_DLSS_CAPTURE_SKIN_BANKS") {
                    self.note_skin_banks(&mut sample, stage);
                }
                // Same guest descriptor lookup as the draw listing. A
                // CBV that points at host scratch cannot give us its address.
                for u in stage
                    .translated()
                    .used
                    .iter()
                    .filter(|u| u.kind == ResourceType::Cbv && u.root == RootType::Table)
                {
                    let Some(Root::Table(table)) = roots.get(usize::from(u.slot)) else { continue };
                    let handle = table + u64::from(u.table_offset_dwords) * 4;
                    if let Some(View::Constant(src, len)) = crate::descriptor::view(handle) {
                        sample.binding(label, u.slot, u.table_offset_dwords, src, len);
                    }
                }
            }
            list.keep_gbuffer_cbv(sample, third_draw);
        }
    }
}

pub(super) fn draw_bookkeeping(&mut self, p: Option<&HostPipeline>) {
    let recorded = if self.trace_masked {
        crate::pipeline::host_pipeline_masked(self.pipeline as This)
    } else {
        p
    };
    if let Some(recorded) = recorded { recorded.trace_recorded(); }
    if crate::barstat::on() {
        self.bar.other_work();
    }
    if p.is_none_or(|p| p.stages.iter().any(|stage| stage.translated().stores)) {
        self.mesh_arguments_ordered = false;
        self.batch = None;
    }
    if p.is_none_or(|p| p.stages.iter().any(|stage| stage.translated().writes)) {
        self.quiet = false;
    }
}

/// A copy, clear or resolve was recorded ([`quiet_waits`]).
pub(crate) fn wrote(&mut self) {
    self.quiet = false;
}

/// Whether a full wait recorded now in `list` has anything to wait for,
/// or is kept anyway ([`quiet_waits`]).
pub(crate) fn wait_needed(&mut self, list: &HostList) -> bool {
    if list.first_use(Self::QUIET_USE) {
        self.quiet = false;
    }
    let needed = !self.quiet;
    self.quiet = true;
    #[cfg(feature = "diagnostics")]
    if !needed {
        crate::copystat::add(crate::copystat::C::WaitsQuiet, 1);
    }
    needed || !quiet_waits()
}
}
