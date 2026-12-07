use super::*;

impl State {
/// As [`State::prepare`], for draws (`mesh` false) or mesh dispatches.
pub(crate) fn prepare_for(&mut self, list: &HostList, indexed: bool, mesh: bool) -> bool {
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
}
