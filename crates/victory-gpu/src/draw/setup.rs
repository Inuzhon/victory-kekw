use super::*;

impl State {
/// Gives back only dynamic slots once this detached list's host fence
/// has completed. Leave backing state to the original cleanup point.
pub(crate) fn release_landed_slots(&mut self) {
    if !self.tables_gone {
        self.release_dynamic_slots();
    }
}

pub(super) fn release_dynamic_slots(&mut self) {
    for (heap, id, first, n) in self.dynamic.drain(..) {
        crate::descriptor::release_dynamic(heap, id, first, n, true);
    }
}

/// The list's submission has run (submissions are waited for): the
/// dynamic slots its tables were made in are given back, not kept
/// until the title resets the list. A frame of the opening cutscene
/// asks for 12,500 tables; held until the resets they ran the 131,072
/// slots out, and up to 4,900 draws a frame went without their tables.
/// shortcut: a list the title runs a second time without a reset then
/// reads slots others may have taken (logged once).
pub(crate) fn tables_done(&mut self, retire_resources: bool) {
    if self.tables_gone && self.dynamic.is_empty() && self.shared.is_empty() {
        return;
    }
    if self.tables_gone {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("a list ran again after its descriptor tables were given back"));
    }
    crate::descriptor::release_dynamic_batch(&self.dynamic, retire_resources);
    self.dynamic.clear();
    for (heap, id, first) in self.shared.drain(..) {
        SharedTables::let_go(heap, id, first, retire_resources);
    }
    self.fresh_tables.clear();
    self.recording = 0;
    self.root_srv_slots.clear();
    self.root_uav_slots.clear();
    self.root_views.clear();
    self.root_tails.clear();
    self.tables_gone = true;
}

pub(crate) fn reset(&mut self, pipeline: This) {
    for (heap, id, first, n) in self.dynamic.drain(..) {
        crate::descriptor::release_dynamic(heap, id, first, n, true);
    }
    for (heap, id, first) in self.shared.drain(..) {
        SharedTables::let_go(heap, id, first, true);
    }
    self.pipeline = pipeline as usize;
    self.heaps = [0; 2];
    self.graphics.clear();
    self.compute.clear();
    self.vertex = Default::default();
    self.index = IndexView::default();
    self.targets.clear();
    self.depth = 0;
    self.depth_state = 0;
    self.targets_synced = false;
    self.last_depth_state = 0;
    self.topology = 0;
    self.topology_set = false;
    self.host_targets = None;
    self.target_bounds = None;
    self.viewports.clear();
    self.scissors.clear();
    self.host_scissors.clear();
    self.blend = None;
    self.stencil = None;
    self.depth_bounds = None;
    self.window = None;
    self.batch = None;
    #[cfg(feature = "diagnostics")]
    self.user.clear();
    self.ambient_tables.clear();
    self.host_pipeline = 0;
    self.host_roots = [0; 2];
    self.host_heaps = [0; 2];
    self.host_heaps_set = false;
    self.fresh_tables.clear();
    self.root_srv_slots.clear();
    self.root_uav_slots.clear();
    self.root_views.clear();
    self.root_tails.clear();
    self.tables_gone = false;
    self.recording = 0;
    self.rebinds = [0; 2];
}

/// Clears guest and cached host bindings within a recording, retaining
/// resources and descriptor-table allocations needed by previously
/// recorded commands.
pub(crate) fn clear_state(&mut self, pipeline: This) {
    self.pipeline = pipeline as usize;
    self.sample_mask = None;
    self.trace_masked = false;
    self.heaps = [0; 2];
    self.graphics.clear();
    self.compute.clear();
    self.vertex = Default::default();
    self.index = IndexView::default();
    self.targets.clear();
    self.depth = 0;
    self.depth_state = 0;
    self.targets_synced = false;
    self.last_depth_state = 0;
    self.topology = 0;
    self.topology_set = false;
    self.host_targets = None;
    self.target_bounds = None;
    self.viewports.clear();
    self.scissors.clear();
    self.host_scissors.clear();
    self.blend = None;
    self.stencil = None;
    self.depth_bounds = None;
    self.window = None;
    self.batch = None;
    #[cfg(feature = "diagnostics")]
    self.user.clear();
    self.ambient_tables.clear();
    self.host_pipeline = 0;
    self.host_roots = [0; 2];
    self.host_heaps = [0; 2];
    self.host_heaps_set = false;
}

/// The title's topology; console-only ones become host lists (see
/// [`crate::primitive`]).
pub(crate) fn set_topology(&mut self, list: &HostList, topology: u32) {
    self.topology = topology;
    self.topology_set = true;
    let host = match topology {
        RECTANGLES => 4,
        TRIANGLE_FAN | LINE_LOOP | QUADS | QUAD_STRIP => {
            once!(topology, "console topology drawn as a triangle list");
            4
        }
        t => t,
    };
    // SAFETY: an open list.
    unsafe {
        list.list
            .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(host as i32))
    };
}

/// `OMSetSampleMaskX(mask)`: the mask later draws are made under
/// ([`State::pixel_mask`]).
pub(crate) fn set_sample_mask(&mut self, mask: u64) {
    self.sample_mask = (mask != u64::MAX).then_some(mask);
}

/// The pixels of each 2x2 quad the sample mask keeps, as the masked
/// pixel shaders read them (`victory_shader::emit::USER_PIXEL_MASK`):
/// bit `i` is sample 0 of pixel `i` (16 mask bits a pixel). `None` when
/// it keeps all four.
pub(super) fn pixel_mask(&self) -> Option<u32> {
    let mask = self.sample_mask?;
    let pixels = (0..4).fold(0, |m, i| m | (((mask >> (16 * i)) & 1) as u32) << i);
    (pixels != 0xf).then_some(pixels)
}

/// The rest pipeline was bound on `list` since this state last bound
/// (`crate::mesh_rest`): what it replaced is set again by the next bind.
pub(super) fn rested(&mut self, list: &HostList) {
    let rests = list.rests();
    if self.host_rests == rests {
        return;
    }
    self.host_rests = rests;
    self.host_pipeline = 0;
    self.host_roots[0] = 0;
    if crate::mesh_rest::mode() == crate::mesh_rest::Mode::Draw && self.topology_set {
        self.set_topology(list, self.topology);
    }
}

pub(crate) fn set_pipeline(&mut self, pipeline: This) {
    self.rebound(OTHERS, self.pipeline != pipeline as usize);
    self.pipeline = pipeline as usize;
}

pub(crate) fn set_heaps(&mut self, heaps: &[This]) {
    let was = std::mem::take(&mut self.heaps);
    for &h in heaps {
        if !h.is_null() {
            let samplers = crate::descriptor::heap(h).samplers();
            self.heaps[usize::from(samplers)] = h as usize;
        }
    }
    self.rebound(OTHERS, was != self.heaps);
}

/// The title changed (`changed`) what the next draw or dispatch binds:
/// root constants ([`CONSTANTS`]) or the rest ([`OTHERS`]).
pub(super) fn rebound(&mut self, what: usize, changed: bool) {
    self.rebinds[what] += u64::from(changed);
}

/// The times the title changed what the next draw or dispatch binds:
/// root constants, and the rest (pipeline, heaps, tables, root views,
/// vertex and index buffers). Setting what is set changes nothing
/// ([`crate::indirect::merge`]).
pub(crate) fn rebinds(&self) -> [u64; 2] {
    self.rebinds
}

#[cfg(test)]
pub(crate) fn host_roots(&self) -> [usize; 2] {
    self.host_roots
}

pub(super) fn roots(&mut self, compute: bool) -> &mut Vec<Root> {
    if compute {
        &mut self.compute
    } else {
        &mut self.graphics
    }
}

pub(crate) fn set_table(&mut self, compute: bool, slot: u32, handle: u64) {
    let changed = set(self.roots(compute), slot, Root::Table(handle));
    self.rebound(OTHERS, changed);
}

pub(crate) fn set_view(&mut self, compute: bool, slot: u32, address: u64) {
    let changed = set(self.roots(compute), slot, Root::View(address));
    self.rebound(OTHERS, changed);
}

pub(crate) fn set_constants(&mut self, compute: bool, slot: u32, values: &[u32], offset: u32) {
    let roots = self.roots(compute);
    let s = slot as usize;
    let mut changed = false;
    if !matches!(roots.get(s), Some(Root::Constants(_))) {
        changed = set(roots, slot, Root::Constants(Vec::new()));
    }
    if let Root::Constants(c) = &mut roots[s] {
        let end = offset as usize + values.len();
        if c.len() < end {
            c.resize(end, 0);
            changed = true;
        }
        changed |= c[offset as usize..end] != *values;
        c[offset as usize..end].copy_from_slice(values);
    }
    self.rebound(CONSTANTS, changed);
}

pub(crate) fn set_vertex_buffers(&mut self, start: u32, views: &[VertexView]) {
    let mut changed = false;
    for (i, v) in views.iter().enumerate() {
        if let Some(slot) = self.vertex.get_mut(start as usize + i) {
            changed |= *slot != *v;
            *slot = *v;
        }
    }
    self.rebound(OTHERS, changed);
}

pub(crate) fn clear_vertex_buffers(&mut self, start: u32, count: u32) {
    let mut changed = false;
    for slot in self.vertex.iter_mut().skip(start as usize).take(count as usize) {
        changed |= *slot != VertexView::default();
        *slot = VertexView::default();
    }
    self.rebound(OTHERS, changed);
}

pub(crate) fn set_index_buffer(&mut self, view: Option<&IndexView>) {
    let index = view.copied().unwrap_or_default();
    self.rebound(OTHERS, self.index != index);
    self.index = index;
}

/// Render targets and depth, set on the host list at once, unless it has
/// the same ones already: the title sets the same targets again and
/// again, each time a host view per target and a call of the driver
/// (25,662 times in a frame of another fork). `VICTORY_BIND_CACHE=0`
/// sets them every time.
pub(crate) fn set_targets(&mut self, list: &HostList, handles: &[u64], depth: u64) {
    let Some(host) = crate::host::host() else {
        return;
    };
    self.targets_synced = false;
    self.last_depth_state = 0;
    self.targets.clear();
    let mut views = Few::<_, 8>::default();
    let mut keys = Few::<_, 8>::default();
    for &h in handles {
        let Some(record) = crate::descriptor::rtv_record(h) else {
            once!(
                handle = format_args!("{h:#x}"),
                "render target without a recorded view"
            );
            continue;
        };
        let Some(texture) = crate::resource::host_resource(record.resource) else {
            // A typed null view (or a target without a host copy) still
            // takes its slot: left out, the next live target would move
            // into it and the pixel shader's outputs reach the wrong
            // targets.
            // shortcut: a view without a description or a format has no
            // null view to stand for it and is left out, as before.
            let null = record
                .desc()
                .filter(|d| d.Format.0 != 0 && d.ViewDimension.0 != 0);
            if let Some(desc) = null {
                views.push((None, Some(desc)));
                keys.push((0, record.key()));
            }
            continue;
        };
        self.targets.push(record.resource as usize);
        #[cfg(feature = "diagnostics")]
        crate::capture::note_target(record.resource);
        views.push((Some(texture), record.desc()));
        keys.push((texture.as_raw() as usize, record.key()));
    }
    self.depth = 0;
    self.depth_state = DEPTH_WRITE;
    let dsv = crate::descriptor::dsv_record(depth).and_then(|record| {
        let texture = crate::resource::host_resource(record.resource)?;
        let desc = record.depth_desc();
        self.depth = record.resource as usize;
        self.depth_state = depth_state(texture, desc.as_ref());
        if crate::resource::depth_and_unordered(record.resource) {
            crate::resource::DEPTH_UNORDERED[1].fetch_add(1, Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        crate::capture::note_target(record.resource);
        Some((texture, record.key(), desc))
    });
    let depth_key = dsv.as_ref().map(|&(texture, key, _)| (texture.as_raw() as usize, key));
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *CACHE.get_or_init(|| std::env::var("VICTORY_BIND_CACHE").map_or(true, |v| v != "0"))
        && self.host_targets.as_ref().is_some_and(|bound| {
            bound.keys.0.as_slice() == &*keys && bound.keys.1 == depth_key
        })
    {
        return;
    }
    let mut bounds: Option<(i32, i32)> = None;
    let mut fold_bounds = |(w, h): (i32, i32)| {
        bounds = Some(match bounds {
            Some((bw, bh)) => (bw.min(w), bh.min(h)),
            None => (w, h),
        });
    };
    for &(texture, ref desc) in views.iter() {
        if let Some(t) = texture
            && let Some(b) = rtv_bounds(t, desc.as_ref())
        {
            fold_bounds(b);
        }
    }
    if let Some((texture, _, desc)) = &dsv {
        fold_bounds(dsv_bounds(texture, desc.as_ref()));
    }
    let bounds_changed = self.target_bounds != bounds;
    self.target_bounds = bounds;
    let bound = BoundTargets {
        keys: (keys.to_vec(), depth_key),
        colour: views.iter().map(|&(texture, desc)| (texture.cloned(), desc)).collect(),
        depth: dsv.map(|(texture, _, desc)| (texture.clone(), desc)),
    };
    bound.restore(list, host);
    self.host_targets = Some(bound);
    if bounds_changed {
        self.sync_scissors(list, false);
    }
}

/// Viewports, scissors, the blend factor and the stencil reference: set
/// on the host list at once, and kept for [`State::replay`].
pub(crate) fn set_viewports(&mut self, list: &HostList, viewports: &[D3D12_VIEWPORT]) {
    #[cfg(feature = "diagnostics")]
    if let Some(v) = viewports.first() {
        crate::host::spans::viewport(v.Width as u32, v.Height as u32);
    }
    self.viewports.clear();
    self.viewports.extend_from_slice(viewports);
    crate::draw::viewports(list, viewports);
}

pub(crate) fn set_scissors(&mut self, list: &HostList, rects: &[RECT]) {
    self.scissors.clear();
    self.scissors.extend_from_slice(rects);
    if rects.is_empty() {
        self.host_scissors.clear();
        crate::draw::scissors(list, rects);
        return;
    }
    self.sync_scissors(list, true);
}

/// Sends `self.scissors` to `list`, clamped to `self.target_bounds` when a
/// render target or depth buffer is bound so viewport/scissor render area
/// never exceeds the bound target (`D3D12_MESSAGE_ID_DRAW_POTENTIALLY_OUTSIDE_OF_VALID_RENDER_AREA`).
pub(super) fn sync_scissors(&mut self, list: &HostList, force: bool) {
    if self.scissors.is_empty() {
        return;
    }
    let full = RECT {
        left: 0,
        top: 0,
        right: 16384,
        bottom: 16384,
    };
    let mut clamped: Few<RECT, 16> = Few::default();
    for &r in &self.scissors {
        let base = if scissor_test() { full } else { r };
        clamped.push(clamp_scissor(base, self.target_bounds));
    }
    if force || self.host_scissors.as_slice() != &*clamped {
        self.host_scissors.clear();
        self.host_scissors.extend_from_slice(&clamped);
        crate::draw::scissors(list, &clamped);
    }
}

pub(crate) fn set_blend_factor(&mut self, list: &HostList, factor: Option<&[f32; 4]>) {
    self.blend = factor.copied();
    crate::draw::blend_factor(list, factor);
}

pub(crate) fn set_stencil_ref(&mut self, list: &HostList, reference: u32) {
    self.stencil = Some(reference);
    crate::draw::stencil_ref(list, reference);
}

pub(crate) fn set_depth_bounds(&mut self, list: &HostList, min: f32, max: f32) {
    self.depth_bounds = Some([min, max]);
    crate::draw::depth_bounds(list, min, max);
}

/// Restore guest bindings after a list cut or an internal depth pass.
/// The next draw or dispatch sets its pipeline, heaps and root arguments.
pub(crate) fn replay(&mut self, list: &HostList) {
    self.mesh_arguments_ordered = false;
    self.targets_synced = false;
    self.last_depth_state = 0;
    self.host_pipeline = 0;
    self.host_roots = [0; 2];
    self.host_heaps = [0; 2];
    self.host_heaps_set = false;
    if self.topology_set {
        self.set_topology(list, self.topology);
    }
    self.host_scissors.clear();
    if let (Some(targets), Some(host)) = (&self.host_targets, crate::host::host()) {
        targets.restore(list, host);
    }
    if !self.viewports.is_empty() {
        crate::draw::viewports(list, &self.viewports);
    }
    if !self.scissors.is_empty() && self.host_scissors.is_empty() {
        self.sync_scissors(list, true);
    }
    if let Some(factor) = self.blend {
        crate::draw::blend_factor(list, Some(&factor));
    }
    if let Some(reference) = self.stencil {
        crate::draw::stencil_ref(list, reference);
    }
    if let Some([min, max]) = self.depth_bounds {
        crate::draw::depth_bounds(list, min, max);
    }
}
}
