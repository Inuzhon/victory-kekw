use super::*;

/// Whether host pipelines with identical root-signature descriptions on the
/// same device share one `ID3D12RootSignature` and serialized blob
/// (`VICTORY_ROOT_CACHE=0`: serialize and create a fresh root signature per
/// pipeline, as before).
pub(crate) fn root_cache_on() -> bool {
    crate::toggled!("VICTORY_ROOT_CACHE")
}

/// Builds a lossless, self-delimiting key over `device`, `flags`, `params`,
/// and `samplers` (`None` if a table parameter carries a null range pointer
/// with a non-zero range count or an unknown parameter type).
pub(crate) fn root_sig_key(
    device: &ID3D12Device,
    flags: D3D12_ROOT_SIGNATURE_FLAGS,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
) -> Option<RootSigKeyBuf> {
    use windows::core::Interface;
    let mut key = RootSigKeyBuf::new();
    let raw = device.as_raw() as usize as u64;
    key.extend([
        raw as u32,
        (raw >> 32) as u32,
        flags.0 as u32,
        params.len() as u32,
    ]);
    for p in params {
        key.extend([p.ParameterType.0 as u32, p.ShaderVisibility.0 as u32]);
        match p.ParameterType {
            D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => {
                // SAFETY: `ParameterType` selects `Constants`.
                let c = unsafe { p.Anonymous.Constants };
                key.extend([c.ShaderRegister, c.RegisterSpace, c.Num32BitValues]);
            }
            D3D12_ROOT_PARAMETER_TYPE_CBV
            | D3D12_ROOT_PARAMETER_TYPE_SRV
            | D3D12_ROOT_PARAMETER_TYPE_UAV => {
                // SAFETY: `ParameterType` selects `Descriptor`.
                let d = unsafe { p.Anonymous.Descriptor };
                key.extend([d.ShaderRegister, d.RegisterSpace, d.Flags.0 as u32]);
            }
            D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => {
                // SAFETY: `ParameterType` selects `DescriptorTable`.
                let t = unsafe { p.Anonymous.DescriptorTable };
                if t.NumDescriptorRanges > 0 && t.pDescriptorRanges.is_null() {
                    return None;
                }
                key.push(t.NumDescriptorRanges);
                if t.NumDescriptorRanges > 0 {
                    // SAFETY: caller supplies `NumDescriptorRanges` live ranges.
                    let ranges = unsafe {
                        std::slice::from_raw_parts(t.pDescriptorRanges, t.NumDescriptorRanges as usize)
                    };
                    for r in ranges {
                        key.extend([
                            r.RangeType.0 as u32,
                            r.NumDescriptors,
                            r.BaseShaderRegister,
                            r.RegisterSpace,
                            r.Flags.0 as u32,
                            r.OffsetInDescriptorsFromTableStart,
                        ]);
                    }
                }
            }
            _ => return None,
        }
    }
    key.push(samplers.len() as u32);
    for s in samplers {
        key.extend([
            s.Filter.0 as u32,
            s.AddressU.0 as u32,
            s.AddressV.0 as u32,
            s.AddressW.0 as u32,
            s.MipLODBias.to_bits(),
            s.MaxAnisotropy,
            s.ComparisonFunc.0 as u32,
            s.BorderColor.0 as u32,
            s.MinLOD.to_bits(),
            s.MaxLOD.to_bits(),
            s.ShaderRegister,
            s.RegisterSpace,
            s.ShaderVisibility.0 as u32,
        ]);
    }
    Some(key)
}

pub(crate) fn root_signature(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    compute: bool,
) -> windows::core::Result<(ID3D12RootSignature, Arc<[u8]>)> {
    root_signature_in(device, params, samplers, compute, root_cache_on(), &ROOT_SIGNATURES)
}

pub(crate) fn root_signature_in(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    compute: bool,
    cached: bool,
    cache: &std::sync::RwLock<Option<RootSigMap>>,
) -> windows::core::Result<(ID3D12RootSignature, Arc<[u8]>)> {
    let input = if compute {
        D3D12_ROOT_SIGNATURE_FLAG_NONE
    } else {
        D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT
    };
    let flags = input
        | D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
    let key = cached.then(|| root_sig_key(device, flags, params, samplers)).flatten();
    if let Some(key) = &key
        && let Some(entry) = cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|m| m.get(key.as_slice()))
    {
        return Ok((entry.root.clone(), entry.blob.clone()));
    }
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: windows::Win32::Graphics::Direct3D12::D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: samplers.len() as u32,
                pStaticSamplers: samplers.as_ptr(),
                Flags: flags,
            },
        },
    };
    // SAFETY: the description points at live arrays; the blob is read in
    // full before it is released.
    let (root, blob) = unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut error: Option<ID3DBlob> = None;
        if let Err(e) = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) {
            if let Some(error) = error {
                let text = std::slice::from_raw_parts(
                    error.GetBufferPointer().cast::<u8>(),
                    error.GetBufferSize(),
                );
                tracing::warn!("root signature: {}", String::from_utf8_lossy(text));
            }
            return Err(e);
        }
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        let made: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
        (made, Arc::<[u8]>::from(bytes))
    };
    if let Some(key) = key {
        let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .get_or_insert_with(std::collections::HashMap::new)
            .entry(key.into_boxed_slice())
            .or_insert_with(|| CachedRootSig {
                _device: device.clone(),
                root,
                blob,
            });
        return Ok((entry.root.clone(), entry.blob.clone()));
    }
    Ok((root, blob))
}
