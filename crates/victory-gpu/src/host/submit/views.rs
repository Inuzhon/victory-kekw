use super::*;

impl Host {
/// Ticks a second of the queue's timestamps; 0 if it has none
/// (`crate::cardmeter`).
pub(crate) fn timestamp_frequency(&self) -> u64 {
    // SAFETY: a plain query.
    unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(0)
}

#[cfg(feature = "tracy")]
pub(crate) fn calibrated_gpu_tick(&self) -> Option<u64> {
    let (mut gpu, mut cpu) = (0, 0);
    // SAFETY: both timestamp out parameters are live for the query.
    unsafe { self.queue.GetClockCalibration(&mut gpu, &mut cpu) }.ok()?;
    Some(gpu)
}

/// Moves the debug layer's messages into our log; returns the first
/// error among them.
pub(crate) fn log_messages(&self) -> Option<String> {
    let Some(queue) = &self.messages else {
        return None;
    };
    let mut first_error = None;
    // SAFETY: each message is read into a buffer of the size the queue
    // reports, then the queue is emptied.
    unsafe {
        for i in 0..queue.GetNumStoredMessages() {
            let mut size = 0;
            if queue.GetMessage(i, None, &mut size).is_err() || size == 0 {
                continue;
            }
            let mut buffer = vec![0u64; size.div_ceil(8)];
            let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
            if queue.GetMessage(i, Some(message), &mut size).is_ok() {
                let m = &*message;
                let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                let text = String::from_utf8_lossy(text);
                let text = text.trim_end_matches('\0');
                tracing::warn!(id = m.ID.0, severity = m.Severity.0, "D3D12: {text}");
                if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 && first_error.is_none() {
                    first_error = Some(text.to_owned());
                }
            }
        }
        queue.ClearStoredMessages();
    }
    first_error
}

/// A host render target view of `resource`, valid until it is recorded.
pub(crate) fn rtv(
    &self,
    resource: Option<&ID3D12Resource>,
    desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    let slot = self.next_rtv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
    if let (Some(r), Some(d)) = (resource, desc) {
        // SAFETY: a live resource.
        let own = unsafe { r.GetDesc() }.Format.0 as u32;
        crate::resource::note_cast("render target", own, d.Format.0 as u32);
    }
    // SAFETY: a slot of our heap and a live resource, or none with a
    // description (a typed null view).
    unsafe {
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.rtv_start + (slot * self.rtv_size) as usize,
        };
        self.device
            .CreateRenderTargetView(resource, desc.map(|d| d as *const _), handle);
        handle
    }
}

/// A host depth view of `resource`, valid until it is recorded.
pub(crate) fn dsv(
    &self,
    resource: &ID3D12Resource,
    desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>,
) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    let slot = self.next_dsv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
    // SAFETY: a slot of our heap and a live resource.
    unsafe {
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.dsv_start + (slot * self.dsv_size) as usize,
        };
        self.device
            .CreateDepthStencilView(resource, desc.map(|d| d as *const _), handle);
        handle
    }
}

/// 1-descriptor shader-visible CBV/SRV/UAV fallback heap for directly-indexed root signatures.
pub(crate) fn fallback_view_heap(&self) -> Option<&ID3D12DescriptorHeap> {
    self.fallback_view
        .get_or_init(|| {
            // SAFETY: plain 1-descriptor shader-visible heap + null SRV initialization.
            unsafe {
                let heap: ID3D12DescriptorHeap = self
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .ok()?;
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV::default(),
                    },
                };
                self.device.CreateShaderResourceView(
                    None,
                    Some(&desc),
                    heap.GetCPUDescriptorHandleForHeapStart(),
                );
                Some(heap)
            }
        })
        .as_ref()
}

/// 1-descriptor shader-visible Sampler fallback heap for directly-indexed root signatures.
pub(crate) fn fallback_sampler_heap(&self) -> Option<&ID3D12DescriptorHeap> {
    self.fallback_sampler
        .get_or_init(|| {
            // SAFETY: plain 1-descriptor shader-visible sampler heap initialization.
            unsafe {
                let heap: ID3D12DescriptorHeap = self
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .ok()?;
                let desc = D3D12_SAMPLER_DESC {
                    Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                };
                self.device
                    .CreateSampler(&desc, heap.GetCPUDescriptorHandleForHeapStart());
                Some(heap)
            }
        })
        .as_ref()
}
}
