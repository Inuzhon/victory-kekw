use super::*;

/// `DispatchX(x, y, z, flags)`: a dispatch with console flags, of which the
/// host follows one: the counts are threads, not groups (`draw.rs`
/// `THREAD_DIMENSIONS`; the ray-tracing structure builder dispatches this way).
pub(crate) extern "system" fn dispatch_x(this: This, x: u32, y: u32, z: u32, flags: u32) {
    count_dispatch();
    #[cfg(windows)]
    with_state(this, |list, s| s.dispatch(list, x, y, z, flags));
    #[cfg(not(windows))]
    let _ = (this, x, y, z, flags);
}

pub(crate) extern "system" fn begin_query(this: This, heap: This, kind: u32, index: u32) {
    #[cfg(windows)]
    if let Some((list, direct)) = occlusion_list(this, kind) {
        if direct {
            list.flush_indirect();
        }
        list.queries.lock().unwrap_or_else(|e| e.into_inner()).begin(list, heap, kind, index, direct);
    }
    let _ = (this, heap, kind, index);
}

pub(crate) extern "system" fn end_query(this: This, heap: This, kind: u32, index: u32) {
    #[cfg(windows)]
    if let Some((list, direct)) = occlusion_list(this, kind) {
        if direct {
            list.flush_indirect();
        }
        list.queries.lock().unwrap_or_else(|e| e.into_inner()).end(list, heap, kind, index);
    }
    let _ = (this, heap, kind, index);
}

#[cfg(windows)]
pub(crate) fn occlusion_list<'a>(this: This, kind: u32) -> Option<(&'a crate::host::HostList, bool)> {
    use windows::Win32::Graphics::Direct3D12::D3D12_COMMAND_LIST_TYPE_DIRECT;
    if kind > 1 || !crate::query::enabled() {
        return None;
    }
    let list = host_list(this)?;
    // SAFETY: a type query on our host list.
    Some((list, unsafe { list.list.GetType() } == D3D12_COMMAND_LIST_TYPE_DIRECT))
}

/// `ResolveQueryData(heap, type, first, count, buffer, offset)`: writes
/// each query's result into the buffer once the list has run. Timestamps
/// (type 2) use the existing clock approximation. Occlusion uses measured
/// results when enabled, otherwise a conservative visible result.
pub(crate) extern "system" fn resolve_queries(
    this: This,
    heap: This,
    kind: u32,
    first: u32,
    count: u32,
    buffer: This,
    offset: u64,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    const OCCLUSION: u32 = 0;
    const BINARY: u32 = 1;
    const TIMESTAMP: u32 = 2;
    const PIPELINE_STATISTICS: u32 = 3;
    let Some((data, size)) = crate::resource::buffer_bytes(buffer) else {
        return;
    };
    let (what, bytes) = match kind {
        OCCLUSION => (Written::Value(1 << 20), 8),
        BINARY => (Written::Value(1), 8),
        TIMESTAMP => (Written::GpuTimestamp, 8),
        PIPELINE_STATISTICS => (Written::Value(0), 88),
        _ => (Written::Value(0), 16),
    };
    let Some(end) = offset.checked_add(u64::from(count) * bytes) else {
        return;
    };
    if end > size {
        return;
    }
    #[cfg(windows)]
    let measured_occlusion = kind <= BINARY && crate::query::enabled();
    #[cfg(windows)]
    let host = measured_occlusion.then(|| host_list_held(this)).flatten();
    #[cfg(windows)]
    if measured_occlusion && count != 0
        && let Some(list) = host
    {
        list.queries.lock().unwrap_or_else(|e| e.into_inner()).hold_destination(buffer);
    }
    let _ = (heap, first);
    for i in 0..u64::from(count) {
        // Wider results are written as 8-byte pieces.
        for piece in 0..bytes / 8 {
            // SAFETY: inside the buffer, checked above.
            let at = unsafe { data.add((offset + i * bytes + piece * 8) as usize) };
            let what = if piece == 0 { what } else { Written::Value(0) };
            #[cfg(windows)]
            let what = if measured_occlusion {
                let visible = if kind == BINARY { 1 } else { 1 << 20 };
                let slot = host.zip(first.checked_add(i as u32)).and_then(|(list, index)| {
                    list.queries.lock().unwrap_or_else(|e| e.into_inner()).result_slot(heap, index)
                });
                slot.map_or(Written::OcclusionFallback(visible), |slot| {
                    Written::ResolveOcclusion { slot, kind, visible }
                })
            } else {
                what
            };
            defer_write(this, at as u64, what, 8);
        }
    }
}

pub(crate) extern "system" fn set_pipeline(this: This, pipeline: This) {
    crate::pipeline::bound(pipeline);
    #[cfg(windows)]
    with_binding(this, |state| state.set_pipeline(pipeline));
    #[cfg(not(windows))]
    let _ = this;
}

/// Pipeline syncs: waits for earlier work and cache flushes, at the top or
/// bottom of the pipe `(flags, control, address, size)`. The host orders
/// nothing between dispatches by itself: what shaders wrote is waited for
/// here as at the title's barriers (the ray-tracing structure builder has
/// no other wait between its stages).
/// (Arguments may be what earlier shaders wrote from here on:
/// `State::synced`.)
pub(crate) extern "system" fn sync(this: This, flags: u32, control: u32, address: u64, size: u64) {
    #[cfg(windows)]
    {
        // A full wait orders every earlier shader write, mesh arguments included.
        with_state(this, |_, state| state.title_barrier(true));
        if let Some(list) = host_list(this) {
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            #[cfg(feature = "diagnostics")]
            {
                // The shapes of the title's calls, each once.
                static SEEN: std::sync::Mutex<Vec<(u32, u32, bool)>> = std::sync::Mutex::new(Vec::new());
                let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                let shape = (flags, control, address == 0);
                if seen.len() < 64 && !seen.contains(&shape) {
                    seen.push(shape);
                    tracing::info!(
                        flags = format_args!("{flags:#x}"),
                        control = format_args!("{control:#x}"),
                        address = format_args!("{address:#x}"),
                        size = format_args!("{size:#x}"),
                        "a pipeline sync"
                    );
                }
                crate::copystat::add(crate::copystat::C::WaitsForGroups, 1);
            }
            if crate::host::place::narrow_sync() {
                use std::sync::atomic::Ordering::Relaxed;
                if !sync_flags_need_uav(flags) {
                    crate::host::place::NARROW_STATS[7].fetch_add(1, Relaxed);
                    return;
                }
                crate::host::place::NARROW_STATS[8].fetch_add(1, Relaxed);
            }
            title_wait(this, true);
            if wait_needed(this) && !wait_shared(list) {
                // SAFETY: the same layout; no resource named.
                let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
                // SAFETY: an open list.
                unsafe { crate::barstat::rb(&list.list, &[barrier]) };
            }
        }
    }
    let _ = (this, flags, control, address, size);
}

/// Reset with console flags `(allocator, pipeline, flags)`; the flags only
/// tune the console's command memory.
pub(crate) extern "system" fn reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    reset(this, allocator, pipeline)
}

/// Newer lists' 0x4a0 `(size, alignment) -> pointer`: memory the list
/// owns until it is reset, which the CPU writes and the GPU reads at the
/// same address; null on failure. The title's BVH builder puts
/// its instance descriptions there (and wrote through our old
/// `E_NOTIMPL` as a pointer).
pub(crate) extern "system" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    let align = usize::try_from(alignment).unwrap_or(0).max(16);
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let Some(mut block) = Upload::new(len) else {
        return std::ptr::null_mut();
    };
    let start = block.start();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let at = unsafe { start.add(start.align_offset(align)) };
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    uploads.lock().unwrap_or_else(|e| e.into_inner()).push(block);
    at
}

/// `OMSetSampleMaskX(mask)`: which samples of a 2x2 quad's pixels draws
/// may write, 16 bits per pixel.
/// Draws with a pixel shader under a mask that leaves pixels out take a
/// pipeline whose pixel shader discards them (`State::pixel_mask`), by each
/// pixel's sample 0 bit: host targets have one sample. The first mask that
/// leaves samples out is logged.
pub(crate) extern "system" fn sample_mask_x(this: This, mask: u64) {
    #[cfg(windows)]
    with_binding(this, |s| s.set_sample_mask(mask));
    #[cfg(not(windows))]
    let _ = this;
    use std::sync::atomic::{AtomicBool, Ordering};
    static SEEN: AtomicBool = AtomicBool::new(false);
    if mask != u64::MAX && !SEEN.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            mask = format_args!("{mask:#018x}"),
            "a sample mask that leaves samples out: masked draws discard those pixels"
        );
    }
}

/// Draw state the host has no use for (root signatures: ours come with
/// the pipeline): any arguments,
/// nothing returned.
pub(crate) extern "system" fn ignored_state(_: This) {}

/// `SetPixelShaderDepthForceZOrderX(ForceOrder)` (0x248, newer lists
/// 0x258). The host has no such switch, so it is not
/// applied; each value the title sets is logged once, to show whether it
/// forces the order at all. Which value a list starts with is not
/// known, so both are logged.
// shortcut: not applied.
pub(crate) extern "system" fn depth_force_z_order_x(_: This, force: i32) {
    static NOTED: Noted = Noted::new();
    if NOTED.first(force as u32 as u64) {
        tracing::warn!(
            force,
            "SetPixelShaderDepthForceZOrderX: a depth order the host does not apply"
        );
    }
}

/// `RSSetShadingRate(baseShadingRate, combiners)` (0x3e0, newer lists
/// 0x3f0): `combiners` is null or two
/// `D3D12_SHADING_RATE_COMBINER`s. Not applied; each distinct setting
/// other than 1x1 with pass-through combiners (`D3D12_SHADING_RATE_1X1`,
/// `D3D12_SHADING_RATE_COMBINER_PASSTHROUGH`, both 0), D3D12's reset
/// state, is logged once (the first eight), to show whether the title
/// shades coarsely at all.
// shortcut: not applied; every pixel is shaded at full rate.
pub(crate) extern "system" fn shading_rate(_: This, rate: u32, combiners: *const [u32; 2]) {
    static NOTED: Noted = Noted::new();
    // SAFETY: the title passes null or two combiners.
    let [first, second] = unsafe { combiners.as_ref() }.copied().unwrap_or([0, 0]);
    let setting =
        u64::from(rate) | u64::from(first & 0xffff) << 16 | u64::from(second & 0xffff) << 32;
    if setting != 0 && NOTED.first(setting) {
        tracing::warn!(
            rate = format_args!("{rate:#x}"),
            combiners = ?[first, second],
            "RSSetShadingRate: a shading rate the host does not apply"
        );
    }
}
