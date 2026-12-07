use super::*;

impl Player {
/// Which copies a copy is counted with: by the memory it crosses.
pub(super) fn copy_kind(&self, c: &Cmd) -> &'static str {
    let pc = |id: u32| {
        self.objects.get(&id).is_some_and(|o| {
            matches!(&self.frame.resources[o.index].place,
                Place::Committed { props, .. } if gpu::seen(props) != Seen::No)
        })
    };
    let res = |l: &Loc| match l {
        Loc::Sub { res, .. } | Loc::Placed { res, .. } => *res,
    };
    match c {
        Cmd::CopyBuffer { dst, src, .. } => match (pc(*dst), pc(*src)) {
            (false, true) => "copies of buffers, PC to card",
            (true, false) => "copies of buffers, card to PC",
            (true, true) => "copies of buffers, PC to PC",
            (false, false) => "copies of buffers, card to card",
        },
        Cmd::CopyTexture { dst, src, .. } => match (pc(res(dst)), pc(res(src))) {
            (false, true) => "copies of textures, PC to card",
            (true, _) => "copies of textures, to the PC",
            (false, false) => "copies of textures, card to card",
        },
        Cmd::CopyResource { .. } => "copies of whole resources",
        _ => "copies",
    }
}

pub(super) unsafe fn command(&self, l: &ID3D12GraphicsCommandList, c: &Cmd, version: usize) {
    let res = |id: u32| self.resource(id);
    let view = |s: &Slot| self.targets.get(s).copied().unwrap_or_default();
    // SAFETY: the caller's.
    unsafe {
        match c {
            Cmd::Draw {
                vertices,
                instances,
                first,
                first_instance,
            } => l.DrawInstanced(*vertices, *instances, *first, *first_instance),
            Cmd::DrawIndexed {
                indices,
                instances,
                first,
                base,
                first_instance,
            } => {
                l.DrawIndexedInstanced(*indices, *instances, *first, *base, *first_instance);
            }
            Cmd::Dispatch { groups } => l.Dispatch(groups[0], groups[1], groups[2]),
            Cmd::DispatchMesh { groups } => {
                if let Ok(l) = l.cast::<ID3D12GraphicsCommandList6>() {
                    l.DispatchMesh(groups[0], groups[1], groups[2]);
                }
            }
            Cmd::CopyBuffer {
                dst,
                dst_at,
                src,
                src_at,
                len,
            } => {
                if let (Some(dst), Some(src)) = (res(*dst), res(*src)) {
                    l.CopyBufferRegion(dst, *dst_at, src, *src_at, *len);
                }
            }
            Cmd::CopyTexture { dst, at, src, part } => {
                let side = |loc: &Loc| match loc {
                    Loc::Sub { res: id, sub } => Some(gpu::sub_location(res(*id)?, *sub)),
                    Loc::Placed {
                        res: id,
                        offset,
                        format,
                        size,
                        pitch,
                    } => {
                        let f = D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT(*format),
                            Width: size[0],
                            Height: size[1],
                            Depth: size[2],
                            RowPitch: *pitch,
                        };
                        Some(gpu::placed_location(
                            res(*id)?,
                            D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: *offset,
                                Footprint: f,
                            },
                        ))
                    }
                };
                if let (Some(dst), Some(src)) = (side(dst), side(src)) {
                    let part = part.map(|p| D3D12_BOX {
                        left: p[0],
                        top: p[1],
                        front: p[2],
                        right: p[3],
                        bottom: p[4],
                        back: p[5],
                    });
                    l.CopyTextureRegion(
                        &dst,
                        at[0],
                        at[1],
                        at[2],
                        &src,
                        part.as_ref().map(|p| p as *const _),
                    );
                }
            }
            Cmd::CopyResource { dst, src } => {
                if let (Some(dst), Some(src)) = (res(*dst), res(*src)) {
                    l.CopyResource(dst, src);
                }
            }
            Cmd::Resolve {
                dst,
                dst_sub,
                src,
                src_sub,
                format,
            } => {
                if let (Some(dst), Some(src)) = (res(*dst), res(*src)) {
                    l.ResolveSubresource(dst, *dst_sub, src, *src_sub, DXGI_FORMAT(*format));
                }
            }
            Cmd::ResolveRegion {
                dst,
                dst_sub,
                at,
                src,
                src_sub,
                part,
                format,
                mode,
            } => {
                if let (Some(dst), Some(src), Ok(l)) =
                    (res(*dst), res(*src), l.cast::<ID3D12GraphicsCommandList1>())
                {
                    let part = part.map(to_rect);
                    let part = part.as_ref().map(|r| r as *const _);
                    l.ResolveSubresourceRegion(
                        dst,
                        *dst_sub,
                        at[0],
                        at[1],
                        src,
                        *src_sub,
                        part,
                        DXGI_FORMAT(*format),
                        D3D12_RESOLVE_MODE(*mode),
                    );
                }
            }
            Cmd::Topology { kind } => l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(*kind)),
            Cmd::Viewports { all } => {
                let all: Vec<D3D12_VIEWPORT> = all
                    .iter()
                    .map(|v| D3D12_VIEWPORT {
                        TopLeftX: v[0],
                        TopLeftY: v[1],
                        Width: v[2],
                        Height: v[3],
                        MinDepth: v[4],
                        MaxDepth: v[5],
                    })
                    .collect();
                l.RSSetViewports(&all);
            }
            Cmd::Scissors { all } => {
                l.RSSetScissorRects(&all.iter().map(|r| to_rect(*r)).collect::<Vec<_>>())
            }
            Cmd::BlendFactor { factor } => l.OMSetBlendFactor(factor.as_ref()),
            Cmd::StencilRef { value } => l.OMSetStencilRef(*value),
            Cmd::DepthBounds { min, max } => {
                if let Ok(l) = l.cast::<ID3D12GraphicsCommandList1>() {
                    l.OMSetDepthBounds(*min, *max);
                }
            }
            Cmd::Pipeline { pso } => {
                if let Some(p) = self.pipelines.get(pso) {
                    l.SetPipelineState(p);
                }
            }
            Cmd::Barriers { all } => {
                let all: Vec<D3D12_RESOURCE_BARRIER> =
                    all.iter().filter_map(|b| self.barrier(b)).collect();
                barriers(l, &all);
            }
            Cmd::GlobalSync {} => self.wait_for_all(l),
            Cmd::Heaps { heaps } => {
                let all: Vec<Option<ID3D12DescriptorHeap>> = heaps
                    .iter()
                    .filter_map(|id| {
                        Some(Some(self.descriptors.get(id)?.0.get(version)?.heap.clone()))
                    })
                    .collect();
                l.SetDescriptorHeaps(&all);
            }
            Cmd::RootSignature { graphics, root } => {
                let root = self.roots.get(root);
                if *graphics {
                    l.SetGraphicsRootSignature(root)
                } else {
                    l.SetComputeRootSignature(root)
                }
            }
            Cmd::Table {
                graphics,
                param,
                heap,
                slot,
            } => {
                if let Some((versions, step)) = self.descriptors.get(heap)
                    && let Some(v) = versions.get(version)
                {
                    let at = D3D12_GPU_DESCRIPTOR_HANDLE {
                        ptr: v.gpu + u64::from(*slot) * step,
                    };
                    if *graphics {
                        l.SetGraphicsRootDescriptorTable(*param, at)
                    } else {
                        l.SetComputeRootDescriptorTable(*param, at)
                    }
                }
            }
            Cmd::Constants {
                graphics,
                param,
                offset,
                values,
            } => {
                let (n, data) = (values.len() as u32, values.as_ptr().cast());
                if *graphics {
                    l.SetGraphicsRoot32BitConstants(*param, n, data, *offset);
                } else {
                    l.SetComputeRoot32BitConstants(*param, n, data, *offset);
                }
            }
            Cmd::RootView {
                graphics,
                kind,
                param,
                va,
            } => {
                let va = self.va(va);
                match (*kind, *graphics) {
                    (slot::CBV, true) => l.SetGraphicsRootConstantBufferView(*param, va),
                    (slot::CBV, false) => l.SetComputeRootConstantBufferView(*param, va),
                    (slot::SRV, true) => l.SetGraphicsRootShaderResourceView(*param, va),
                    (slot::SRV, false) => l.SetComputeRootShaderResourceView(*param, va),
                    (_, true) => l.SetGraphicsRootUnorderedAccessView(*param, va),
                    (_, false) => l.SetComputeRootUnorderedAccessView(*param, va),
                }
            }
            Cmd::IndexBuffer { view } => {
                let v = view
                    .as_ref()
                    .map(|(va, size, format)| D3D12_INDEX_BUFFER_VIEW {
                        BufferLocation: self.va(va),
                        SizeInBytes: *size,
                        Format: DXGI_FORMAT(*format),
                    });
                l.IASetIndexBuffer(v.as_ref().map(|v| v as *const _));
            }
            Cmd::VertexBuffers {
                start,
                views,
                count,
            } => match views {
                Some(views) => {
                    let all: Vec<D3D12_VERTEX_BUFFER_VIEW> = views
                        .iter()
                        .map(|(va, size, stride)| D3D12_VERTEX_BUFFER_VIEW {
                            BufferLocation: self.va(va),
                            SizeInBytes: *size,
                            StrideInBytes: *stride,
                        })
                        .collect();
                    l.IASetVertexBuffers(*start, Some(&all));
                }
                None => l.IASetVertexBuffers(
                    *start,
                    Some(&vec![D3D12_VERTEX_BUFFER_VIEW::default(); *count as usize]),
                ),
            },
            Cmd::Targets { colors, depth } => {
                let colors: Vec<D3D12_CPU_DESCRIPTOR_HANDLE> =
                    colors.iter().map(view).collect();
                let depth = depth.as_ref().map(view);
                l.OMSetRenderTargets(
                    colors.len() as u32,
                    (!colors.is_empty()).then_some(colors.as_ptr()),
                    false,
                    depth.as_ref().map(|d| d as *const _),
                );
            }
            Cmd::ClearDepth {
                view: v,
                flags,
                depth,
                stencil,
                rects,
            } => {
                let rects: Vec<RECT> = rects.iter().map(|r| to_rect(*r)).collect();
                let rects = (!rects.is_empty()).then_some(&rects[..]);
                if self.objects.contains_key(&v.res) {
                    l.ClearDepthStencilView(
                        view(v),
                        D3D12_CLEAR_FLAGS(*flags),
                        *depth,
                        *stencil,
                        rects,
                    );
                }
            }
            Cmd::ClearTarget {
                view: v,
                color,
                rects,
            } => {
                let rects: Vec<RECT> = rects.iter().map(|r| to_rect(*r)).collect();
                let rects = (!rects.is_empty()).then_some(&rects[..]);
                if self.objects.contains_key(&v.res) {
                    l.ClearRenderTargetView(view(v), color, rects);
                }
            }
            Cmd::ClearUavFloat { heap, index, view: v, color, rects } => {
                if let Some((versions, step)) = self.descriptors.get(heap)
                    && let Some(version) = versions.get(version)
                    && let (Some(resource), Some(cpu)) = (res(v.res), self.targets.get(v))
                {
                    let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
                        ptr: version.gpu + u64::from(*index) * step,
                    };
                    let rects: Vec<RECT> = rects.iter().map(|r| to_rect(*r)).collect();
                    l.ClearUnorderedAccessViewFloat(gpu, *cpu, resource, color, &rects);
                }
            }
            Cmd::Discard {
                res: id,
                rects,
                subs,
            } => {
                if let Some(r) = res(*id) {
                    let rects: Vec<RECT> = rects.iter().map(|r| to_rect(*r)).collect();
                    let region = subs.map(|s| D3D12_DISCARD_REGION {
                        NumRects: rects.len() as u32,
                        pRects: if rects.is_empty() {
                            std::ptr::null()
                        } else {
                            rects.as_ptr()
                        },
                        FirstSubresource: s[0],
                        NumSubresources: s[1],
                    });
                    l.DiscardResource(r, region.as_ref().map(|r| r as *const _));
                }
            }
            Cmd::BeginQuery { heap, kind, index } => {
                if let Some(h) = self.queries.get(heap) {
                    l.BeginQuery(h, D3D12_QUERY_TYPE(*kind), *index);
                }
            }
            Cmd::EndQuery { heap, kind, index } => {
                if let Some(h) = self.queries.get(heap) {
                    l.EndQuery(h, D3D12_QUERY_TYPE(*kind), *index);
                }
            }
            Cmd::ResolveQuery {
                heap,
                kind,
                first,
                count,
                dst,
                at,
            } => {
                if let (Some(h), Some(dst)) = (self.queries.get(heap), res(*dst)) {
                    l.ResolveQueryData(h, D3D12_QUERY_TYPE(*kind), *first, *count, dst, *at);
                }
            }
            Cmd::Indirect {
                signature,
                most,
                args,
                at,
                count,
                count_at,
            } => {
                if let (Some(s), Some(a)) = (self.signatures.get(signature), res(*args)) {
                    l.ExecuteIndirect(s, *most, a, *at, res(*count), *count_at);
                }
            }
            Cmd::WriteImmediate { all } => {
                if let Ok(l) = l.cast::<ID3D12GraphicsCommandList2>() {
                    let all: Vec<&(Va, u32, i32)> =
                        all.iter().filter(|(va, _, _)| self.va(va) != 0).collect();
                    let params: Vec<D3D12_WRITEBUFFERIMMEDIATE_PARAMETER> = all
                        .iter()
                        .map(|(va, v, _)| D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                            Dest: self.va(va),
                            Value: *v,
                        })
                        .collect();
                    let modes: Vec<D3D12_WRITEBUFFERIMMEDIATE_MODE> = all
                        .iter()
                        .map(|(_, _, m)| D3D12_WRITEBUFFERIMMEDIATE_MODE(*m))
                        .collect();
                    if !params.is_empty() {
                        l.WriteBufferImmediate(
                            params.len() as u32,
                            params.as_ptr(),
                            Some(modes.as_ptr()),
                        );
                    }
                }
            }
        }
    }
}

pub(super) fn barrier(&self, b: &Barrier) -> Option<D3D12_RESOURCE_BARRIER> {
    Some(match b {
        Barrier::Transition {
            flags,
            res,
            sub,
            before,
            after,
        } => {
            let mut t =
                gpu::transition(self.resource(*res)?, *sub, *before as u32, *after as u32);
            t.Flags = D3D12_RESOURCE_BARRIER_FLAGS(*flags);
            t
        }
        Barrier::Uav { flags, res } => {
            let mut u = uav_barrier(if *res == NONE {
                None
            } else {
                Some(self.resource(*res)?)
            });
            u.Flags = D3D12_RESOURCE_BARRIER_FLAGS(*flags);
            u
        }
        Barrier::Alias {
            flags,
            before,
            after,
        } => {
            let side = |id: &u32| -> std::mem::ManuallyDrop<Option<ID3D12Resource>> {
                // SAFETY: a borrowed pointer (or none) never released.
                self.resource(*id)
                    .map_or(std::mem::ManuallyDrop::new(None), |r| unsafe {
                        std::mem::transmute_copy(r)
                    })
            };
            D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
                Flags: D3D12_RESOURCE_BARRIER_FLAGS(*flags),
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                        pResourceBefore: side(before),
                        pResourceAfter: side(after),
                    }),
                },
            }
        }
    })
}

/// Sends the frame, waits for it, and reads the timestamps.
pub(super) fn send(&mut self, s: &Sends, o: &Options) -> Result<Vec<u64>> {
    let cast = |l: &ID3D12GraphicsCommandList| l.cast::<ID3D12CommandList>().map(Some);
    let mut submissions: Vec<Vec<Option<ID3D12CommandList>>> = Vec::new();
    for (delta, lists) in &s.steps {
        if let Some(d) = delta {
            submissions.push(vec![cast(&d.list)?]);
        }
        let mut all = Vec::new();
        for l in lists {
            all.push(cast(&l.list)?);
        }
        if !all.is_empty() {
            submissions.push(all);
        }
    }
    if o.one_submit {
        let mut all = Vec::new();
        for (i, lists) in submissions.into_iter().enumerate() {
            if i > 0
                && let Some(joint) = s.joints.get(i)
            {
                all.push(cast(&joint.1)?);
            }
            all.extend(lists);
        }
        submissions = vec![all];
    }
    // SAFETY: closed lists whose last run has finished.
    unsafe {
        for all in &submissions {
            if !o.wait_lists {
                self.worker.queue.ExecuteCommandLists(all);
                if o.pace > 0.0 {
                    let until = Instant::now() + std::time::Duration::from_secs_f64(o.pace / 1e3);
                    while Instant::now() < until {
                        std::thread::yield_now();
                    }
                }
                continue;
            }
            for l in all {
                self.worker.queue.ExecuteCommandLists(std::slice::from_ref(l));
                self.worker.idle()?;
            }
        }
        self.worker
            .queue
            .ExecuteCommandLists(&[cast(&s.resolve.1)?]);
    }
    self.worker
        .idle()
        .context("the card was lost running the frame")?;
    // SAFETY: the mapping of `count` resolved timestamps.
    Ok(unsafe { std::slice::from_raw_parts(s.data as *const u64, s.count as usize) }.to_vec())
}

/// Runs the frame as the options say.
pub fn run(&mut self, o: &Options) -> Result<Report> {
    let mut made = self.prepare(o)?;
    let _awake = if o.awake { crate::host::awake::start(&self.device, || true) } else { None };
    let mut stamps = Vec::new();
    for _ in 0..o.loops.max(1) {
        stamps.push(self.once(o, &mut made)?);
    }
    self.picture(o, &mut made.1)?;
    self.finish(o, made, &stamps)
}

/// The lists for a run as the options say.
pub(super) fn prepare(&mut self, o: &Options) -> Result<(Sends, Report)> {
    let mut report = Report {
        notes: self.notes.clone(),
        ..Default::default()
    };
    self.set_merging(o.merge)?;
    let clamps = if o.skip_clamps {
        self.clamp_results(&mut report)?
    } else {
        Vec::new()
    };
    let submits = self.edited(o, &mut report, &clamps);
    Ok((self.build(&submits, o)?, report))
}

/// One run of the frame, noted in the report; its timestamps.
pub(super) fn once(&mut self, o: &Options, (built, report): &mut (Sends, Report)) -> Result<Vec<u64>> {
    self.restore(o.restore).context("restoring the recorded frame")?;
    self.fresh = false;
    let stamps = self.send(built, o).context("executing recorded command lists")?;
    if let Some((db, _, hash, _)) = self.picture_now().context("reading the replayed picture")? {
        report.pictures.push((db, hash));
    }
    let ms = |a: u32, b: u32| {
        stamps[b as usize].saturating_sub(stamps[a as usize]) as f64 * 1e3 / self.frequency
    };
    let lists: Vec<&Built> = built.steps.iter().flat_map(|(_, l)| l).collect();
    let (Some(first), Some(last)) = (lists.first(), lists.last()) else {
        bail!("no lists to run");
    };
    let delta = built.steps.iter().filter_map(|(d, _)| d.as_ref());
    report.delta_ms.push(
        delta
            .filter(|d| d.first > first.first)
            .map(|d| ms(d.first, d.last))
            .sum(),
    );
    report.frame_ms.push(ms(first.first, last.last));
    let each = |l: &[Built]| match (l.first(), l.last()) {
        (Some(a), Some(b)) => ms(a.first, b.last),
        _ => 0.0,
    };
    report.submits = built
        .steps
        .iter()
        .map(|(_, l)| (l.len(), each(l)))
        .collect();
    report
        .busy_ms
        .push(report.submits.iter().map(|s| s.1).sum());
    Ok(stamps)
}

/// The report after the last run.
pub(super) fn finish(&mut self, o: &Options, (built, mut report): (Sends, Report), stamps: &[Vec<u64>]) -> Result<Report> {
    if o.detailed {
        self.detail(&built, stamps, o, &mut report);
    }
    if self.merging {
        let notes = self.merge_notes(o.loops)?;
        report.notes.extend(notes);
    }
    if let Some(q) = &self.info {
        report.notes.extend(debug_messages(q));
    }
    Ok(report)
}
}
