use super::*;

/// A clear the host never did, counted by why: 0 colour clear with no host
/// list, 1 no view recorded at its handle, 2 no host texture, 3 to 5 the same
/// for depth clears. The first of each kind is logged with its handle, then
/// every 4096th.
#[cfg(windows)]
pub(crate) fn clear_lost(why: usize, handle: u64, resource: This) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static LOST: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
    const WHY: [&str; 3] = ["no host list", "no view at the handle", "no host texture"];
    let n = LOST[why].fetch_add(1, Relaxed) + 1;
    if n == 1 || n.is_multiple_of(4096) {
        tracing::warn!(
            depth = why >= 3,
            why = WHY[why % 3],
            lost = n,
            handle = format_args!("{handle:#x}"),
            resource = ?resource,
            "a clear the host never did"
        );
    }
}

pub(crate) extern "system" fn clear_rtv(
    this: This,
    handle: u64,
    color: *const [f32; 4],
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        let Some(list) = host_list(this) else {
            return clear_lost(0, handle, std::ptr::null());
        };
        let Some(record) = crate::descriptor::rtv_record(handle) else {
            return clear_lost(1, handle, std::ptr::null());
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return clear_lost(2, handle, record.resource);
        };
        // SAFETY: the title passes four floats (null is tolerated).
        let Some(color) = (unsafe { color.as_ref() }) else {
            return;
        };
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        const RENDER_TARGET: u32 = 0x4;
        let rtv = host.rtv(Some(texture), record.desc().as_ref());
        // SAFETY: an open list, a fresh view of a live texture.
        unsafe {
            if let Some((_, before)) = list.transition(record.resource, RENDER_TARGET) {
                use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES as State;
                crate::barstat::rb(&list.list, &[crate::host::transition(
                    texture,
                    State(before as i32),
                    State(RENDER_TARGET as i32),
                )]);
            }
            list.list.ClearRenderTargetView(rtv, color, rects);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, handle, color, count, rects);
}

/// `ClearDepthStencilView(handle, flags, depth, stencil, count, rects)`;
/// flags: 1 depth, 2 stencil.
pub(crate) extern "system" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::D3D12_CLEAR_FLAGS;
        // Strip console-only clear flags; D3D12 rejects `ClearFlags == 0`.
        let flags = flags as i32 & 3;
        if flags == 0 {
            return;
        }
        with_state(this, |_, state| state.wrote());
        let Some(list) = host_list(this) else {
            return clear_lost(3, handle, std::ptr::null());
        };
        let Some(record) = crate::descriptor::dsv_record(handle) else {
            return clear_lost(4, handle, std::ptr::null());
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return clear_lost(5, handle, record.resource);
        };
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        const DEPTH_WRITE: u32 = 0x10;
        // A depth texture shaders also write: what they wrote, first (the
        // clear may be of one slice or of some rectangles).
        list.twin_use(record.resource, false, true);
        ensure_state(list, record.resource, DEPTH_WRITE);
        if crate::resource::depth_and_unordered(record.resource) {
            crate::resource::DEPTH_UNORDERED[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let dsv = host.dsv(texture, record.depth_desc().as_ref());
        // SAFETY: an open list, a fresh view of a live texture.
        unsafe {
            list.list
                .ClearDepthStencilView(dsv, D3D12_CLEAR_FLAGS(flags), depth, stencil, rects)
        };
    }
    #[cfg(not(windows))]
    let _ = (this, handle, flags, depth, stencil, count, rects);
}

/// `ClearUnorderedAccessViewUint` (0x1a8) and `…Float` (0x1b0), `(view in
/// the current heap, view's CPU handle, resource, values, rectangle count,
/// rectangles)`: a texture's unordered access view set to
/// `values`, on the host list at its place in the title's. The view is the
/// one the title recorded at its CPU handle. The host takes a clear's views
/// from heaps of ours ([`ClearViews`]), the shader-visible one put on the
/// list for the clear; the title's heaps, root signatures and pipeline go
/// back after, as for any external pass. The texture is the host's from
/// then on (what the title's memory holds is older).
///
/// shortcut: a buffer's view is not cleared (logged once): a buffer's host
/// copy mirrors title memory by address, which this does not reach; add
/// it when a title clears one.
pub(crate) extern "system" fn clear_uav_uint(
    this: This,
    _gpu: u64,
    cpu: u64,
    resource: This,
    values: *const [u32; 4],
    count: u32,
    rects: *const Rect,
) {
    // SAFETY: the title passes four integers (null is tolerated).
    if let Some(&values) = unsafe { values.as_ref() } {
        clear_uav(this, cpu, resource, ClearValues::Uint(values), count, rects);
    }
}

/// See [`clear_uav_uint`].
pub(crate) extern "system" fn clear_uav_float(
    this: This,
    _gpu: u64,
    cpu: u64,
    resource: This,
    values: *const [f32; 4],
    count: u32,
    rects: *const Rect,
) {
    // SAFETY: the title passes four floats (null is tolerated).
    if let Some(&values) = unsafe { values.as_ref() } {
        clear_uav(
            this,
            cpu,
            resource,
            ClearValues::Float(values),
            count,
            rects,
        );
    }
}

pub(crate) fn clear_uav(
    this: This,
    cpu: u64,
    resource: This,
    values: ClearValues,
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::RECT;
        let Some(crate::descriptor::View::Unordered(viewed, _, desc)) =
            crate::descriptor::view(cpu)
        else {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(
                    cpu,
                    "a clear of an unordered access view not recorded here: not done"
                )
            });
            return;
        };
        let resource = if resource.is_null() {
            viewed
        } else {
            resource as usize
        };
        let rects: Vec<RECT> = if count > 0 && !rects.is_null() {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast::<RECT>(), count as usize) }.to_vec()
        } else {
            Vec::new()
        };
        external(
            this,
            Box::new(move |list| clear_uav_on_host(list, resource as This, desc, values, &rects, false)),
        );
    }
    #[cfg(not(windows))]
    let _ = (this, cpu, resource, values, count, rects);
}

/// A clear inserted between the title's own UAV writes and reads.
#[cfg(windows)]
pub(crate) fn zero_texture_uav(list: &crate::host::HostList, resource: This, desc: Option<[u32; 10]>) -> bool {
    list.flush_indirect();
    clear_uav_on_host(list, resource, desc, ClearValues::Float([0.0; 4]), &[], true)
}

#[cfg(windows)]
pub(crate) fn clear_uav_on_host(
    list: &crate::host::HostList,
    resource: This,
    desc: Option<[u32; 10]>,
    values: ClearValues,
    rects: &[windows::Win32::Foundation::RECT],
    order: bool,
) -> bool {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
        D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        D3D12_GPU_DESCRIPTOR_HANDLE,
    };
    static VIEWS: std::sync::Mutex<Option<ClearViews>> = std::sync::Mutex::new(None);
    const UNORDERED: u32 = 0x8;
    let Some(host) = crate::host::host() else {
        return false;
    };
    if crate::resource::host_resource(resource).is_none() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("a clear of a buffer's unordered access view: not done"));
        return false;
    }
    // A clear of some rectangles keeps the rest: the texture's contents first.
    if crate::external::prepare_input(list, resource).is_none() {
        return false;
    }
    let Some((texture, state)) = crate::external::host_texture(list, resource, UNORDERED) else {
        return false;
    };
    if state != UNORDERED {
        return false;
    }
    let mut views = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    if views.is_none() {
        let heap = |flags| {
            // SAFETY: a plain heap description.
            unsafe {
                host.device.CreateDescriptorHeap::<windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap>(
                    &D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: ClearViews::SLOTS,
                        Flags: flags,
                        NodeMask: 0,
                    },
                )
            }
        };
        match (
            heap(D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE),
            heap(D3D12_DESCRIPTOR_HEAP_FLAG_NONE),
        ) {
            (Ok(shader), Ok(cpu)) => {
                // SAFETY: a plain query.
                let step = unsafe {
                    host.device
                        .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                };
                *views = Some(ClearViews {
                    shader,
                    cpu,
                    step,
                    next: 0,
                });
            }
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!(error = %e, "clears of unordered access views: no heap for their views");
                return false;
            }
        }
    }
    let Some(v) = views.as_mut() else {
        return false;
    };
    let offset = (v.next % ClearViews::SLOTS) * v.step;
    v.next = v.next.wrapping_add(1);
    let desc = desc.map(|d| crate::descriptor::host::uav_desc(&d));
    let desc = desc.as_ref().map(std::ptr::from_ref);
    // SAFETY: an open list, a live texture in the unordered access state,
    // slots of our heaps no frame in flight reads.
    unsafe {
        let at = |heap: &windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap| {
            D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + offset as usize,
            }
        };
        let (shader_cpu, cpu) = (at(&v.shader), at(&v.cpu));
        host.device
            .CreateUnorderedAccessView(&texture, None, desc, shader_cpu);
        host.device
            .CreateUnorderedAccessView(&texture, None, desc, cpu);
        let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: v.shader.GetGPUDescriptorHandleForHeapStart().ptr + u64::from(offset),
        };
        if order {
            list.list.ResourceBarrier(&[crate::host::uav_barrier(&texture)]);
        }
        list.list.SetDescriptorHeaps(&[Some(v.shader.clone())]);
        match values {
            ClearValues::Uint(values) => list
                .list
                .ClearUnorderedAccessViewUint(gpu, cpu, &texture, &values, rects),
            ClearValues::Float(values) => list
                .list
                .ClearUnorderedAccessViewFloat(gpu, cpu, &texture, &values, rects),
        }
        if order {
            list.list.ResourceBarrier(&[crate::host::uav_barrier(&texture)]);
        }
    }
    crate::external::output_written(resource);
    true
}

/// `CopyMemoryToMemoryX(destination, source, size, flags)`: GPU addresses
/// are title memory, copied at submission like buffer copies (if mapped).
pub(crate) extern "system" fn copy_memory(this: This, dst: u64, src: u64, len: u64, _flags: u32) {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && dst != 0
        && src != 0
    {
        let len = len as usize;
        if list.place_copy(dst as usize, src as usize, len) {
            with_state(this, |_, state| state.copied());
            return;
        }
        list.defer(move || {
            if crate::texture::committed(src as *const u8, len)
                && crate::texture::committed(dst as *const u8, len)
            {
                // SAFETY: both ranges are committed title memory.
                unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, len) };
            }
        });
    }
    #[cfg(not(windows))]
    let _ = (this, dst, src, len);
}

/// `DriverHintX(feature, value)`: no hints for the host.
pub(crate) extern "system" fn driver_hint(_: This, _feature: u64, _value: u64) -> u64 {
    0
}
