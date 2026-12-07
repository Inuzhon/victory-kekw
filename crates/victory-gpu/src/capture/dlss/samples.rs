use super::*;

#[derive(Clone, Copy)]
pub(crate) struct ThirdRegionSample {
    pub(crate) bounds: [u32; 4],
    pub(crate) source: [u32; 2],
    pub(crate) presents: [u64; 2],
}

pub(crate) struct ThirdDrawSample {
    pub(crate) prefix: ThirdDrawPrefix,
    pub(crate) serials: [u64; 2],
    pub(crate) targets: [Arc<HostTexture>; 2],
    pub(crate) resource_formats: [i32; 2],
    pub(crate) view_formats: [i32; 2],
    pub(crate) region: Option<ThirdRegionSample>,
    pub(crate) arguments: ThirdDrawArguments,
    pub(crate) before: [Readback; 2],
    pub(crate) before_order: u64,
    pub(crate) after: Option<[Readback; 2]>,
    pub(crate) native_order: u64,
    pub(crate) after_order: u64,
    pub(crate) depth_always: bool,
    pub(crate) argument_readback: Option<Result<(ID3D12Resource, u64), &'static str>>,
    pub(crate) draw_order: Option<u64>,
    pub(crate) submission: Option<(Submission, [u64; 3])>,
}

pub(crate) fn copy_rtv_pair(list: &HostList, targets: &[Arc<HostTexture>; 2], region: Option<ThirdRegionSample>) -> Option<[Readback; 2]> {
    let textures = targets.each_ref().map(|target| &target.texture);
    let (rtv, copy) = (D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
    // Both targets are whole, locally tracked RTV subresources. The native
    // draw sees the original bindings and states once the copies are recorded.
    unsafe { crate::barstat::rb(&list.list, &textures.map(|t| crate::host::transition(t, rtv, copy))) };
    let [rt0, rt1] = textures.map(|texture| {
        if let Some(region) = region {
            let (buffer, footprint) = super::super::read_back_rgba8_region(&list.list, texture, region.bounds)?;
            list.keep(&buffer);
            Some(Readback { buffer, footprint, bytes_per_pixel: 4 })
        } else {
            copy_source(list, texture, 4)
        }
    });
    unsafe { crate::barstat::rb(&list.list, &textures.map(|t| crate::host::transition(t, copy, rtv))) };
    Some([rt0?, rt1?])
}

pub(crate) fn copy_before_third_draw(
    list: &HostList,
    prefix: ThirdDrawPrefix,
    targets: [Arc<HostTexture>; 2],
    views: [Option<i32>; 2],
    arguments: ThirdDrawArguments,
) -> Option<Box<ThirdDrawSample>> {
    let rtv = D3D12_RESOURCE_STATE_RENDER_TARGET.0 as u32;
    let serials = targets.each_ref().map(|texture| texture.serial);
    if prefix.previous_serials.is_some_and(|previous| previous != serials)
        || prefix.near_present != crate::queue::presented()
        || targets.iter().any(|target| {
            target.aliased_rt.is_some() || target.tiled.is_some() || list.recorded_texture_state(target) != Some(rtv)
        })
    {
        return None;
    }
    // SAFETY: the two live references are held by this list's state table.
    let desc = targets.each_ref().map(|target| unsafe { target.texture.GetDesc() });
    let [rt0, rt1] = desc;
    if !matches!(rt0.Format, DXGI_FORMAT_R8G8B8A8_TYPELESS | DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB)
        || rt1.Format != DXGI_FORMAT_R8G8B8A8_UNORM || rt0.Width != rt1.Width || rt0.Height != rt1.Height
        || !(1..=3840).contains(&rt0.Width) || !(1..=2160).contains(&rt0.Height)
        || desc.iter().any(|d| {
            d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || d.SampleDesc.Count != 1 || d.MipLevels != 1
                || d.DepthOrArraySize != 1 || !d.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)
        })
    {
        return None;
    }
    let resource_formats = [rt0.Format.0, rt1.Format.0];
    let view_formats = std::array::from_fn(|i| views[i].unwrap_or(resource_formats[i]));
    if ![DXGI_FORMAT_R8G8B8A8_UNORM.0, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB.0].contains(&view_formats[0])
        || view_formats[1] != DXGI_FORMAT_R8G8B8A8_UNORM.0
    {
        return None;
    }
    let source = [rt0.Width as u32, rt0.Height];
    let region = match Mode::from_env() {
        Mode::Full => None,
        Mode::SlotsOnly(_) | Mode::Invalid => return None,
        Mode::Region(region) => {
            if !region.fits(source) {
                static WARNED: OnceLock<()> = OnceLock::new();
                WARNED.get_or_init(|| {
                    tracing::warn!(region = ?region.bounds, ?source, "G-buffer third draw region: outside the render targets");
                });
                return None;
            }
            Some(region)
        }
    };
    let (bytes, limit, bytes_limit) = match region {
        Some(ThirdRegion { bounds: [x0, y0, x1, y1], frames }) =>
            (third_region_bytes(x1 - x0, y1 - y0, third_args_enabled()), frames, THIRD_REGION_BYTES_LIMIT),
        None => (third_draw_bytes(source[0], source[1]), THIRD_DRAW_LIMIT, THIRD_DRAW_BYTES_LIMIT),
    };
    let region = {
        let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if selection.bursts != prefix.burst || !selection.active(prefix.near_present) || selection.third_draw_copies >= limit
            || selection.third_draw_bytes + bytes > bytes_limit
        {
            return None;
        }
        let region = if let Some(region) = region {
            let present = prefix.near_present.saturating_add(1);
            if present <= selection.third_draw_present {
                return None;
            }
            let presents = *selection.third_windows.last()?;
            selection.third_draw_present = present;
            Some(ThirdRegionSample { bounds: region.bounds, source, presents })
        } else {
            None
        };
        selection.third_draw_copies += 1;
        selection.third_draw_bytes += bytes;
        region
    };
    let before = copy_rtv_pair(list, &targets, region)?;
    let before_order = CAPTURE_ORDER.fetch_add(1, Relaxed) + 1;
    Some(Box::new(ThirdDrawSample {
        prefix, serials, targets, resource_formats, view_formats, region, arguments, before, before_order,
        after: None, native_order: 0, after_order: 0, depth_always: false, argument_readback: None,
        draw_order: None, submission: None,
    }))
}

pub(crate) const MESH_ARGUMENT_BYTES: usize = 3 * size_of::<u32>();

pub(crate) fn copy_mesh_arguments(
    list: &HostList,
    source: &ID3D12Resource,
    batch_scratch: bool,
    args: &ThirdDrawArguments,
) -> Result<(ID3D12Resource, u64), &'static str> {
    let size = MESH_ARGUMENT_BYTES as u64;
    if args.max_count != 1 || args.stride != size as u32 || args.scratch_step < args.stride
        || args.counter.is_some() || !args.offset.is_multiple_of(4)
    {
        return Err("unsupported_shape");
    }
    let indirect = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;
    // The active batch owns its scratch and leaves it in INDIRECT_ARGUMENT.
    // A single or windowed clamp must have recorded that state for this buffer.
    if !batch_scratch && list.indirect_state(source) != indirect {
        return Err("unknown_state");
    }
    // SAFETY: the source is the still-live buffer used by ExecuteIndirect.
    let desc = unsafe { source.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER || !desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)
        || !args.offset.checked_add(size).is_some_and(|end| end <= desc.Width)
    {
        return Err("unsupported_buffer");
    }
    // SAFETY: the resource was confirmed to be a live buffer.
    let gpu_base = unsafe { source.GetGPUVirtualAddress() };
    if gpu_base == 0 || gpu_base.checked_add(args.offset) != Some(args.gpu_va) {
        return Err("mismatched_address");
    }
    let host = crate::host::host_made().ok_or("host_unavailable")?;
    let readback = host.read_back_buffer(size).ok_or("allocation_failed")?;
    list.keep(&readback);
    let copy = D3D12_RESOURCE_STATE_COPY_SOURCE;
    // SAFETY: an open list and in-bounds buffers. The scratch state is
    // restored before any subsequent clamp or ExecuteIndirect can use it.
    unsafe {
        crate::barstat::rb(&list.list, &[crate::host::transition(source, indirect, copy)]);
        list.list.CopyBufferRegion(&readback, 0, source, args.offset, size);
        crate::barstat::rb(&list.list, &[crate::host::transition(source, copy, indirect)]);
    }
    Ok((readback, CAPTURE_ORDER.fetch_add(1, Relaxed) + 1))
}

pub(crate) fn read_mesh_arguments(buffer: &ID3D12Resource) -> Option<[u8; MESH_ARGUMENT_BYTES]> {
    let mut bytes = [0; MESH_ARGUMENT_BYTES];
    let mut mapped = std::ptr::null_mut();
    let range = D3D12_RANGE { Begin: 0, End: bytes.len() };
    // SAFETY: called after the list fence; the buffer received exactly this
    // range, and it is kept alive through the copy and the map.
    unsafe {
        buffer.Map(0, Some(&range), Some(&mut mapped)).ok()?;
        if !mapped.is_null() {
            std::ptr::copy_nonoverlapping(mapped.cast::<u8>(), bytes.as_mut_ptr(), bytes.len());
        }
        buffer.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
    }
    (!mapped.is_null()).then_some(bytes)
}

impl ThirdDrawSample {
    pub(crate) fn is_third(&self) -> bool {
        self.prefix.ordinal == 3
    }

    /// Called after the witnessed ExecuteIndirect and any temporary PSO
    /// restoration, before recording further draw or dispatch work.
    pub(crate) fn copy_after(
        mut self: Box<Self>,
        list: &HostList,
        depth_always: bool,
        argument_buffer: &ID3D12Resource,
        batch_scratch: bool,
    ) -> Option<Box<Self>> {
        self.native_order = CAPTURE_ORDER.fetch_add(1, Relaxed) + 1;
        if third_args_enabled() {
            self.argument_readback = Some(copy_mesh_arguments(list, argument_buffer, batch_scratch, &self.arguments));
        }
        self.after = Some(copy_rtv_pair(list, &self.targets, self.region)?);
        self.after_order = CAPTURE_ORDER.fetch_add(1, Relaxed) + 1;
        self.depth_always = depth_always;
        Some(self)
    }

    /// Links the native call to the actual CBV sample made for this draw.
    pub(crate) fn confirmed(mut self: Box<Self>, sample: &CbvSample) -> Option<Box<Self>> {
        let prefix = &self.prefix;
        if !sample.native_mesh_indirect || !sample.matches_early_rtv(prefix.burst, prefix.near_present, self.serials) {
            return None;
        }
        self.draw_order = Some(sample.draw_order);
        Some(self)
    }

    pub(crate) fn submitted(&mut self, order: Submission, mark: Option<EarlyRt1Mark>) {
        if let (Some(mark), Some(draw_order)) = (mark, self.draw_order)
            && self.prefix.matches_mark(&mark, self.serials, draw_order)
        {
            self.submission = Some((order, mark.draw_orders));
        }
    }
}

pub(crate) struct GBufferSample {
    pub(crate) targets: GBufferTargets,
    pub(crate) burst: usize,
    pub(crate) capture_order: u64,
    pub(crate) near_present: u64,
    pub(crate) submission: Option<Submission>,
    pub(crate) readback: Readback,
}

pub(crate) struct DepthProbe {
    pub(crate) texture: Arc<HostTexture>,
    pub(crate) targets: GBufferTargets,
    pub(crate) burst: usize,
}

pub(crate) struct DepthSample {
    pub(crate) probe: DepthProbe,
    pub(crate) readback: Readback,
    pub(crate) source_format: i32,
    pub(crate) row_bytes: u64,
    pub(crate) capture_order: u64,
    pub(crate) near_present: u64,
    pub(crate) submission: Option<Submission>,
}

impl DepthSample {
    pub(crate) fn submitted(&mut self, submission: Submission) {
        self.submission = Some(submission);
    }
}

#[derive(Default)]
pub(crate) enum ResolveUav {
    #[default]
    None,
    Match(Arc<HostTexture>, GBufferTargets),
    Ambiguous,
}

pub(crate) struct ResolveScope {
    pub(crate) consumer: &'static ResolveConsumer,
    pub(crate) burst: usize,
    pub(crate) uav: ResolveUav,
}

thread_local! {
    static RESOLVE_SCOPE: RefCell<Option<ResolveScope>> = const { RefCell::new(None) };
}

pub(crate) struct ResolveBindings {
    pub(crate) previous: Option<ResolveScope>,
    pub(crate) active: bool,
}

impl Drop for ResolveBindings {
    fn drop(&mut self) {
        RESOLVE_SCOPE.with_borrow_mut(|scope| *scope = self.previous.take());
    }
}

/// Scope the UAV observations to this bind, including an inactive scope for
/// nested binds of other shaders. An early bind failure drops the observations.
pub(crate) fn resolve_bindings(pipeline: &crate::pipeline::host::HostPipeline, compute: bool) -> Option<ResolveBindings> {
    if !gbuffer_pre_resolve_enabled() {
        return None;
    }
    let consumer = gbuffer_pre_resolve_consumer();
    let scope = if compute && pipeline.stages.iter().any(|stage| stage.shader.hash == consumer.shader) {
        let selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        (selection.remaining > 0 && selection.gbuffer_pre_resolves < BURST)
            .then_some(ResolveScope { consumer, burst: selection.bursts, uav: ResolveUav::None })
    } else {
        None
    };
    let active = scope.is_some();
    let previous = RESOLVE_SCOPE.with_borrow_mut(|current| std::mem::replace(current, scope));
    Some(ResolveBindings { previous, active })
}

/// The descriptor binding prepared this exact texture as a UAV. Save only
/// a unique match to the RT1 serial registered by the skin draw.
pub(crate) fn resolve_uav(resource: This) {
    if !gbuffer_pre_resolve_enabled() {
        return;
    }
    RESOLVE_SCOPE.with_borrow_mut(|scope| {
        let Some(scope) = scope.as_mut() else { return };
        if matches!(scope.uav, ResolveUav::Ambiguous) {
            return;
        }
        let Some(texture) = crate::resource::host_copy(resource) else { return };
        let known = GBUFFER_TARGETS.lock().unwrap_or_else(|e| e.into_inner());
        let mut matches = known.iter().filter(|pair| pair.serials[1] == texture.serial);
        let Some(&targets) = matches.next() else { return };
        if matches.next().is_some() {
            scope.uav = ResolveUav::Ambiguous;
            return;
        }
        match &scope.uav {
            ResolveUav::None => scope.uav = ResolveUav::Match(texture, targets),
            ResolveUav::Match(previous, pair) if previous.serial == texture.serial && *pair == targets => {}
            _ => scope.uav = ResolveUav::Ambiguous,
        }
    });
}

pub(crate) struct PreResolveSample {
    pub(crate) consumer: &'static ResolveConsumer,
    pub(crate) targets: GBufferTargets,
    pub(crate) burst: usize,
    pub(crate) capture_order: u64,
    pub(crate) near_present: u64,
    pub(crate) submission: Option<Submission>,
    pub(crate) draw_orders: Option<[u64; 3]>,
    pub(crate) readback: Readback,
}

impl PreResolveSample {
    pub(crate) fn submitted(&mut self, submission: Submission) {
        self.submission = Some(submission);
    }
}

impl ResolveBindings {
    pub(crate) fn copy_before_dispatch(self, list: &HostList) {
        if !self.active {
            return;
        }
        let Some(ResolveScope { consumer, burst, uav: ResolveUav::Match(texture, targets) }) =
            RESOLVE_SCOPE.with_borrow_mut(Option::take)
        else {
            return;
        };
        let uav = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        if texture.aliased_rt.is_some() || list.recorded_texture_state(&texture) != Some(uav.0 as u32) {
            return;
        }
        let texture = &texture.texture;
        // SAFETY: the matched host texture is alive on this list.
        let desc = unsafe { texture.GetDesc() };
        if desc.Format != DXGI_FORMAT_R8G8B8A8_UNORM || desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || !desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)
            || desc.SampleDesc.Count != 1 || desc.MipLevels != 1 || desc.DepthOrArraySize != 1
            || !(1..=3840).contains(&desc.Width) || !(1..=2160).contains(&desc.Height)
        {
            return;
        }
        if !list.first_gbuffer_pre_resolve() {
            return;
        }
        {
            let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
            if selection.bursts != burst || selection.remaining == 0 || selection.gbuffer_pre_resolves >= BURST {
                return;
            }
            selection.gbuffer_pre_resolves += 1;
        }
        // The binding already established UAV state. Restore it before the
        // dispatch without changing the state the list keeps for the texture.
        let copy = D3D12_RESOURCE_STATE_COPY_SOURCE;
        unsafe { crate::barstat::rb(&list.list, &[crate::host::transition(texture, uav, copy)]) };
        let readback = copy_source(list, texture, 4);
        unsafe { crate::barstat::rb(&list.list, &[crate::host::transition(texture, copy, uav)]) };
        if let Some(readback) = readback {
            list.keep_gbuffer_pre_resolve(PreResolveSample {
                consumer,
                targets,
                burst,
                capture_order: CAPTURE_ORDER.fetch_add(1, Relaxed) + 1,
                near_present: crate::queue::presented() + 1,
                submission: None,
                draw_orders: None,
                readback,
            });
        }
    }
}

/// Only this consumer is known to end the skin DSV's write use before the
/// intermediate colour copies. Require that write state on this same list.
pub(crate) fn before_gbuffer_depth(
    list: &HostList,
    pipeline: &crate::pipeline::host::HostPipeline,
    depth: This,
) -> Option<DepthProbe> {
    if !gbuffer_depth_enabled() || depth.is_null()
        || !pipeline.stages.iter().any(|stage| stage.shader.hash == DEPTH_CONSUMER)
        || list.has_gbuffer_depth()
    {
        return None;
    }
    let burst = {
        let selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if selection.remaining == 0 || selection.gbuffer_depths >= BURST {
            return None;
        }
        selection.bursts
    };
    let texture = crate::resource::host_copy(depth)?;
    if texture.aliased_rt.is_some()
        || list.recorded_texture_state(&texture) != Some(D3D12_RESOURCE_STATE_DEPTH_WRITE.0 as u32)
    {
        return None;
    }
    let targets = GBUFFER_TARGETS
        .lock().unwrap_or_else(|e| e.into_inner())
        .iter().rev().find(|pair| pair.depth_serial == Some(texture.serial)).copied()?;
    Some(DepthProbe { texture, targets, burst })
}

pub(crate) fn copy_gbuffer_depth(list: &HostList, probe: DepthProbe) {
    if list.recorded_texture_state(&probe.texture) != Some(SHADER_READ.0 as u32) {
        return;
    }
    let texture = &probe.texture.texture;
    let Some(footprint) = DepthFootprint::new(texture) else {
        return;
    };
    {
        let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if selection.bursts != probe.burst || selection.remaining == 0 || selection.gbuffer_depths >= BURST {
            return;
        }
        selection.gbuffer_depths += 1;
    }
    if let Some(readback) = footprint.copy(list, texture, SHADER_READ) {
        list.keep_gbuffer_depth(DepthSample {
            probe,
            readback,
            source_format: footprint.source_format,
            row_bytes: footprint.row_bytes,
            capture_order: CAPTURE_ORDER.fetch_add(1, Relaxed) + 1,
            near_present: crate::queue::presented() + 1,
            submission: None,
        });
    }
}

pub(crate) struct DepthFootprint {
    pub(crate) placed: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    pub(crate) row_bytes: u64,
    pub(crate) source_format: i32,
}

impl DepthFootprint {
    pub(crate) fn new(texture: &ID3D12Resource) -> Option<Self> {
        // SAFETY: a live texture.
        let desc = unsafe { texture.GetDesc() };
        if !matches!(desc.Format, DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT)
            || desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || !desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)
            || desc.SampleDesc.Count != 1 || desc.MipLevels != 1 || desc.DepthOrArraySize != 1
            || !(1..=3840).contains(&desc.Width) || !(1..=2160).contains(&desc.Height)
        {
            return None;
        }
        let host = crate::host::host_made()?;
        let mut placed = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let (mut rows, mut row_bytes, mut total) = (0, 0, 0);
        // SAFETY: one mip and one slice make subresource 0 the depth plane.
        unsafe {
            host.device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut placed), Some(&mut rows), Some(&mut row_bytes), Some(&mut total))
        };
        let footprint = placed.Footprint;
        if !matches!(footprint.Format, DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
            | DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS | DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_R32_FLOAT | DXGI_FORMAT_D32_FLOAT)
            || footprint.Depth != 1 || u64::from(footprint.Width) != desc.Width || footprint.Height != desc.Height
            || rows != desc.Height || ![desc.Width * 4, desc.Width * 8].contains(&row_bytes)
            || row_bytes > u64::from(footprint.RowPitch) || total == u64::MAX
            || total < placed.Offset + u64::from(footprint.RowPitch) * u64::from(desc.Height - 1) + row_bytes
        {
            return None;
        }
        Some(Self { placed, row_bytes, source_format: desc.Format.0 })
    }

    pub(crate) fn copy(&self, list: &HostList, texture: &ID3D12Resource, state: D3D12_RESOURCE_STATES) -> Option<Readback> {
        let footprint = self.placed.Footprint;
        let depth_barrier = |before, after| {
            let mut barrier = crate::host::transition(texture, before, after);
            // SAFETY: host::transition initialized the transition member.
            unsafe { (*barrier.Anonymous.Transition).Subresource = 0 };
            barrier
        };
        let copy = D3D12_RESOURCE_STATE_COPY_SOURCE;
        // Only the depth plane moves. Restore its state even if the buffer
        // could not be allocated, before anything else reads the texture.
        if state != copy {
            // SAFETY: the caller holds the texture in this state on this open list.
            unsafe { crate::barstat::rb(&list.list, &[depth_barrier(state, copy)]) };
        }
        let result = copy_source(list, texture, (self.row_bytes / u64::from(footprint.Width)) as usize);
        if state != copy {
            // SAFETY: the transition above moved this plane to COPY_SOURCE.
            unsafe { crate::barstat::rb(&list.list, &[depth_barrier(copy, state)]) };
        }
        result.filter(|readback| {
            readback.footprint.Offset == self.placed.Offset
                && readback.footprint.Footprint.Format == footprint.Format
                && readback.footprint.Footprint.RowPitch == footprint.RowPitch
                && readback.footprint.Footprint.Depth == footprint.Depth
                && readback.extent() == [footprint.Width, footprint.Height]
        })
    }
}

impl GBufferSample {
    pub(crate) fn submitted(&mut self, submission: Submission) {
        self.submission = Some(submission);
    }

    pub(crate) fn same_group(&self, burst: usize, serials: [u64; 2]) -> bool {
        self.burst == burst && self.targets.serials == serials
    }
}

/// Records a readback beside the title's CopyResource, already in COPY_SOURCE.
pub(crate) fn copy_gbuffer(list: &HostList, src: This, from: &ID3D12Resource, to: &ID3D12Resource) {
    if !full_gbuffer_enabled() {
        return;
    }
    let burst = {
        let selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if selection.remaining == 0 || selection.gbuffer_copies >= 2 * BURST {
            return;
        }
        selection.bursts
    };
    let slot = list.gbuffer_captures();
    if slot > 1 {
        return;
    }
    // SAFETY: the title's copy holds both resources.
    let (source, destination) = unsafe { (from.GetDesc(), to.GetDesc()) };
    let (source_format, destination_format) = if slot == 0 {
        (DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB)
    } else {
        (DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM)
    };
    if source.Format != source_format || destination.Format != destination_format
        || source.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || source.SampleDesc.Count != 1
        || source.MipLevels != 1 || source.DepthOrArraySize != 1 || source.Width > 3840 || source.Height > 2160
    {
        return;
    }
    let Some(texture) = crate::resource::host_copy(src) else { return };
    let targets = GBUFFER_TARGETS
        .lock().unwrap_or_else(|e| e.into_inner())
        .iter().rev().find(|pair| pair.serials[slot] == texture.serial).copied();
    let Some(targets) = targets else { return };
    if slot == 1 && !list.matches_gbuffer_start(burst, targets.serials) {
        return;
    }
    {
        let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if selection.bursts != burst || selection.remaining == 0 || selection.gbuffer_copies >= 2 * BURST {
            return;
        }
        selection.gbuffer_copies += 1;
    }
    if let Some(readback) = copy_source(list, from, 4) {
        list.keep_gbuffer_capture(GBufferSample {
            targets,
            burst,
            capture_order: CAPTURE_ORDER.fetch_add(1, Relaxed) + 1,
            near_present: crate::queue::presented() + 1,
            submission: None,
            readback,
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Submission {
    pub(crate) number: u64,
    pub(crate) list: usize,
    pub(crate) queue: usize,
}
