use super::*;

impl PlanePass {
/// The root signature and pipeline for a twin of 16-bit steps (`steps`)
/// or of floats and the depth format `format`.
/// `VICTORY_PLANE_ASIDE=1` (off without it): made on a thread of ours at
/// the first ask, such planes stay as they are until it is made, and the
/// list thread asking never waits in the driver.
pub(super) fn pipeline(&'static self, steps: bool, format: DXGI_FORMAT) -> Option<PlanePipeline> {
    let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, _, pipeline)) = made.iter().find(|m| (m.0, m.1) == (steps, format.0)) {
        return pipeline.clone();
    }
    if !cfg!(test) && std::env::var_os("VICTORY_PLANE_ASIDE").is_some_and(|v| v == "1") {
        made.push((steps, format.0, None));
        drop(made);
        let _ = std::thread::Builder::new().name("victory-plane-pipeline".into()).spawn(move || {
            let pipeline = Self::made_now(steps, format);
            let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(kept) = made.iter_mut().find(|m| (m.0, m.1) == (steps, format.0)) {
                kept.2 = pipeline;
            }
        });
        return None;
    }
    let pipeline = Self::made_now(steps, format);
    made.push((steps, format.0, pipeline.clone()));
    pipeline
}

pub(super) fn made_now(steps: bool, format: DXGI_FORMAT) -> Option<PlanePipeline> {
    match Self::make(steps, format) {
        Ok(pipeline) => Some(pipeline),
        Err(e) => {
            tracing::warn!(
                error = %e,
                steps,
                format = format.0,
                "no pipeline to draw a depth plane from its twin: such planes stay as they are"
            );
            None
        }
    }
}

pub(super) fn make(steps: bool, format: DXGI_FORMAT) -> windows::core::Result<PlanePipeline> {
    use windows::core::s;
    let device = &host().ok_or_else(windows::core::Error::empty)?.device;
    let source = if steps { PLANE_STEPS } else { PLANE_FLOATS };
    let ps = compile(source, s!("plane"), s!("ps_5_1"))?;
    // Both stages of one kind: when DXC made the pixel shader (Wine's
    // own compiler leaves out its root signature), it makes this too.
    let vs = if crate::hlsl::is_dxil(&ps) {
        crate::hlsl::dxc_compile_for("the depth planes' corners", PLANE_CORNERS, "corner", "vs_6_0")?
    } else {
        compile(PLANE_CORNERS, s!("corner"), s!("vs_5_1"))?
    };
    let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
        pShaderBytecode: bytes.as_ptr().cast(),
        BytecodeLength: bytes.len(),
    };
    // SAFETY: the root signature is inside the pixel shader; the
    // description points at live data and never releases its pointer.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &ps[..])?;
        let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            VS: code(&vs[..]),
            PS: code(&ps[..]),
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            // Every texel is written; stencil stays off.
            DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            DSVFormat: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let pipeline: ID3D12PipelineState = device.CreateGraphicsPipelineState(&desc)?;
        Ok((root, pipeline))
    }
}
}


impl CardBatcher {
pub(super) fn clear(&mut self) {
    self.groups.clear();
    self.nodes.clear();
    if !self.index.is_empty() {
        self.index.clear();
    }
}

pub(super) fn shrink_if_oversized(&mut self) {
    if self.groups.capacity() > CARD_RECORD_SCRATCH_CAP {
        self.groups = Vec::new();
    }
    if self.nodes.capacity() > CARD_RECORD_SCRATCH_CAP {
        self.nodes = Vec::new();
    }
    if self.index.capacity() > CARD_RECORD_SCRATCH_CAP {
        self.index = Default::default();
    }
}

pub(super) fn push(&mut self, key: CardBatchKey, idx: usize, pieces: u64) {
    debug_assert!(self.nodes.len() < CARD_BATCH_NO_NEXT as usize);
    let node_idx = self.nodes.len() as u32;
    self.nodes.push(CardBatchNode { idx, next: CARD_BATCH_NO_NEXT });
    // Fast path: consecutive ranges for the same copy/skew/size/mode.
    if let Some(last) = self.groups.last_mut()
        && last.key == key
    {
        self.nodes[last.tail as usize].next = node_idx;
        last.tail = node_idx;
        last.pieces += pieces;
        last.count += 1;
        return;
    }
    let existing = if !self.index.is_empty() {
        self.index.get(&key).copied()
    } else {
        self.groups.iter().position(|g| g.key == key)
    };
    if let Some(g) = existing {
        let group = &mut self.groups[g];
        self.nodes[group.tail as usize].next = node_idx;
        group.tail = node_idx;
        group.pieces += pieces;
        group.count += 1;
    } else {
        let g = self.groups.len();
        self.groups.push(CardBatchGroup {
            key,
            pieces,
            count: 1,
            head: node_idx,
            tail: node_idx,
        });
        if !self.index.is_empty() {
            self.index.insert(key, g);
        } else if self.groups.len() > CARD_BATCH_LINEAR_LIMIT {
            self.index.reserve(self.groups.len() * 2);
            for (gi, grp) in self.groups.iter().enumerate() {
                self.index.insert(grp.key, gi);
            }
        }
    }
}

pub(super) fn groups(&self) -> &[CardBatchGroup] {
    &self.groups
}

pub(super) fn iter_group(&self, group: &CardBatchGroup) -> CardBatchIter<'_> {
    CardBatchIter {
        nodes: &self.nodes,
        cur: group.head,
    }
}
}


impl CardPlan {
/// [`lazy`] is told which of its pieces the compare found written.
pub(super) fn lazy_found(&self, differs: &[u32]) {
    for r in self.ranges.iter().filter(|r| r.lazy && r.compared) {
        lazy::found(&r.shadow, &r.span, |p| differs.get((r.at + p) as usize).is_some_and(|&d| torn::flagged(d)));
    }
}

/// `crate::picked` is told where what it looked at changed, by the
/// compare's results.
pub(super) fn picked_found(&self, differs: &[u32]) {
    for r in self.ranges.iter().filter(|r| r.picked) {
        let changed = (0..r.span.pieces).find(|p| differs.get((r.at + p) as usize).is_some_and(|&d| torn::flagged(d)));
        if let Some(p) = changed {
            crate::picked::found(&r.shadow, r.shadow.card_piece(&r.span, p).0);
        }
    }
}

/// Verification mode (`VICTORY_GPU_RO_CHECK=1`): warns if any compared
/// 64 KiB piece that changed on the card overlaps a GPU-read-only region.
pub(super) fn check_gpu_ro(&self, differs: &[u32]) {
    if !crate::shadow::gpu_ro_check() {
        return;
    }
    static WARNED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for r in self.ranges.iter().filter(|r| !r.picked && r.compared) {
        let (base, shadow_len) = r.shadow.span();
        for p in 0..r.span.pieces {
            if !differs.get((r.at + p) as usize).is_some_and(|&d| torn::flagged(d)) {
                continue;
            }
            let (lo, hi) = r.shadow.card_piece(&r.span, p);
            let at = base + lo as u64;
            let len = (hi - lo) as u64;
            if crate::shadow::overlaps_gpu_readonly(at, len) {
                let n = WARNED.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 16 || n.is_power_of_two() {
                    tracing::warn!(
                        hit = n,
                        piece = format_args!("{at:#x}..{:#x}", at + len),
                        declared = format_args!("{:#x}..{:#x}", r.declared.0, r.declared.1),
                        shadow = format_args!("{base:#x}+{shadow_len:#x}"),
                        "VICTORY_GPU_RO_CHECK: GPU compare saw changed bytes inside a GPU-read-only region"
                    );
                }
            }
        }
    }
}
}


impl CaptureRing {
/// Up to `want` slots of `slots` in all, in one run.
pub(super) fn take(&mut self, want: u32, slots: u32) -> Option<(u32, u32)> {
    if want == 0 {
        return None;
    }
    let Some(&(tail, _)) = self.held.front() else {
        self.head = 0;
        let n = want.min(slots);
        self.held.push_back((0, n));
        self.head = n;
        return (n > 0).then_some((0, n));
    };
    // Held: from the tail to the head, or (wrapped, the head below the
    // tail) from the tail to the end and from 0 to the head; the head on
    // the tail is all held (runs are never empty). Free: the rest.
    let (at, room) = if self.head > tail {
        let end = slots - self.head;
        if end >= want || end >= tail { (self.head, end) } else { (0, tail) }
    } else {
        (self.head, tail - self.head)
    };
    let n = want.min(room);
    if n == 0 {
        return None;
    }
    self.held.push_back((at, n));
    self.head = at + n;
    Some((at, n))
}

/// The oldest run is let go (its plan is done with).
pub(super) fn give_back(&mut self, run: (u32, u32)) {
    if let Some(i) = self.held.iter().position(|&r| r == run) {
        self.held.remove(i);
    }
}
}
