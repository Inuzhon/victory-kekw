use super::*;

/// The bytes the host allocates for `texture`.
#[cfg(windows)]
pub(crate) fn host_bytes(texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource) -> u64 {
    let Some(host) = crate::host::host() else {
        return 0;
    };
    // SAFETY: plain queries on a live resource and device.
    unsafe {
        let desc = texture.GetDesc();
        host.device.GetResourceAllocationInfo(0, &[desc]).SizeInBytes
    }
}

/// How many textures placed in title memory have a resource of ours
/// (never released), for the memory line.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn placed_textures() -> u64 {
    PLACED_TEXTURES.lock().unwrap_or_else(|e| e.into_inner()).len() as u64
}

/// Moves the host texture to `wanted` (a host texture state); the host
/// resource and the state it leaves, if that is a change.
#[cfg(windows)]
pub(crate) fn host_transition(this: This, wanted: u32) -> Option<(*mut c_void, u32)> {
    use windows::core::Interface;
    let (host, _) = hosted(this, true)?;
    let before = host
        .state
        .swap(wanted, std::sync::atomic::Ordering::Relaxed);
    (before != wanted).then(|| (host.texture.as_raw(), before))
}

/// The host GPU's copy of a title resource, if it has one: made now if
/// this is the texture's first use ([`Hosted`]). Asking is a use; what must
/// not count as one asks `host_made`.
#[cfg(windows)]
pub(crate) fn host_resource<'a>(
    this: This,
) -> Option<&'a windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    host_resource_for_upload(this).ok().flatten()
}

/// As `host_resource`, preserving temporary memory failure for a queued upload.
#[cfg(windows)]
pub(crate) fn host_resource_for_upload<'a>(
    this: This,
) -> Result<Option<&'a windows::Win32::Graphics::Direct3D12::ID3D12Resource>, TextureDeferred> {
    if this.is_null() {
        return Ok(None);
    }
    let Some((host, _)) = hosted_with(this, true, try_host_texture)? else {
        return Ok(None);
    };
    // SAFETY: the resource holds the host copy until the title releases it
    // (lists and slots that name the texture hold it past that), or until
    // `let_go_idle` takes it: only from a texture the title fills, that no
    // list and no slot holds and that nothing asked for in seconds (the
    // asking just made is noted under the same lock).
    Ok(Some(unsafe { &*std::ptr::from_ref(&host.texture) }))
}

/// Whether `this` is a valid title resource created by this runtime.
#[cfg(windows)]
pub(crate) fn is_resource(this: This) -> bool {
    let mut table = [0; size_of::<usize>()];
    crate::host::read_into(this.cast(), &mut table)
        && usize::from_ne_bytes(table) == RESOURCE_FUNCTIONS.0.as_ptr() as usize
}

/// A title texture's host copy, shared, for a list to hold.
#[cfg(windows)]
pub(crate) fn host_copy(this: This) -> Option<std::sync::Arc<HostTexture>> {
    if this.is_null() {
        return None;
    }
    hosted(this, true).map(|made| made.0)
}

/// A title texture's host copy if it is made; not made here.
#[cfg(windows)]
pub(crate) fn made_copy(this: This) -> Option<std::sync::Arc<HostTexture>> {
    if this.is_null() {
        return None;
    }
    hosted(this, false).map(|made| made.0)
}

/// A host texture like the title's: same description, in GPU memory,
/// without the console's layout and flags.
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn host_texture(
    desc: &ResourceDesc,
    state: u32,
    clear: *const c_void,
) -> Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    host_texture_as(desc, state, clear, false)
}

/// [`host_texture`]; `reserved`: without memory of its own, to be given
/// tiles level by level (`crate::tiles`).
#[cfg(windows)]
pub(crate) fn host_texture_as(
    desc: &ResourceDesc,
    state: u32,
    clear: *const c_void,
    reserved: bool,
) -> Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    try_host_texture(desc, state, clear, reserved, None)
        .inspect_err(crate::residency::allocation_error)
        .ok()
        .flatten()
        .map(|made| made.texture)
}

#[cfg(windows)]
pub(crate) fn rgb9e5_zero_copy() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_ALIAS_ZERO_COPY") && crate::toggled!("VICTORY_ALIAS_COPY"))
}

#[cfg(windows)]
pub(crate) fn is_rgb9e5_uint_target(desc: &ResourceDesc) -> bool {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT;
    pc_format(desc.format) == DXGI_FORMAT_R32_UINT.0 as u32
        && desc.flags & 4 != 0
        && desc.flags & (2 | 8) == 0
        && desc.sample_count <= 1
}

/// Declare both formats when allocating the uint target. A driver that
/// cannot do the cast leaves the original copy path available. Based on
/// ReVIctory be69a40 (GPL-3.0).
#[cfg(windows)]
pub(crate) fn create_rgb9e5_target(
    host: &crate::host::Host,
    desc: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC,
    heap: &windows::Win32::Graphics::Direct3D12::D3D12_HEAP_PROPERTIES,
) -> Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R9G9B9E5_SHAREDEXP, DXGI_FORMAT_R32_UINT};
    use windows::core::Interface;

    static DEVICE: std::sync::OnceLock<Option<ID3D12Device10>> = std::sync::OnceLock::new();
    let device = DEVICE.get_or_init(|| {
        let mut support = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: the feature query writes the supplied Options12 structure.
        let checked = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut support).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        let device = if checked.is_ok()
            && support.EnhancedBarriersSupported.as_bool()
            && support.RelaxedFormatCastingSupported.as_bool()
        {
            host.device.cast::<ID3D12Device10>().ok()
        } else {
            None
        };
        tracing::info!(supported = device.is_some(), "RGB9E5 zero-copy format casting");
        device
    }).as_ref()?;

    let desc = D3D12_RESOURCE_DESC1 {
        Dimension: desc.Dimension,
        Alignment: desc.Alignment,
        Width: desc.Width,
        Height: desc.Height,
        DepthOrArraySize: desc.DepthOrArraySize,
        MipLevels: desc.MipLevels,
        Format: desc.Format,
        SampleDesc: desc.SampleDesc,
        Layout: desc.Layout,
        Flags: desc.Flags,
        ..Default::default()
    };
    let formats = [DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R9G9B9E5_SHAREDEXP];
    let mut texture = None;
    // SAFETY: validated format and heap descriptions, and an owned out
    // pointer. COMMON is also the initial state recorded by the caller.
    unsafe {
        device.CreateCommittedResource3(
            heap,
            crate::host::fresh(0),
            &desc,
            D3D12_BARRIER_LAYOUT_COMMON,
            None,
            None::<&ID3D12ProtectedResourceSession>,
            Some(&formats),
            &mut texture,
        )
    }.ok()?;
    texture
}

#[cfg(windows)]
pub(crate) fn try_host_texture(
    desc: &ResourceDesc,
    state: u32,
    clear: *const c_void,
    reserved: bool,
    alias: Option<(usize, u64)>,
) -> TextureAllocation {
    use windows::Win32::Graphics::Direct3D12::*;
    const PC_FLAGS: u32 = 0xf; // render target, depth, UAV, no shader access
    if desc.dimension == BUFFER {
        return Ok(None);
    }
    let Some(host) = crate::host::host() else { return Ok(None) };
    let mut d = *desc;
    d.layout = 0;
    d.alignment = 0;
    d.flags &= PC_FLAGS;
    // PC refuses depth targets that are also unordered-access (the console
    // allows both; the title's shadow maps ask for it).
    // The host copy loses the unordered access: shaders write a colour
    // twin instead ([`Twin`]).
    const DEPTH: u32 = 2;
    const UNORDERED: u32 = 4;
    if d.flags & DEPTH != 0 {
        if d.flags & UNORDERED != 0 {
            DEPTH_UNORDERED[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        d.flags &= !UNORDERED;
    }
    d.format = pc_format(d.format);
    const TARGET: u32 = 1;
    if d.flags & (TARGET | UNORDERED) != 0 {
        d.format = target_format(d.format);
    }
    const DENY_SHADER_RESOURCE: u32 = 8;
    if d.flags & DENY_SHADER_RESOURCE == 0
        && let Some(&(_, typeless)) = DEPTH_FORMATS.iter().find(|&&(f, _)| f == d.format)
    {
        d.format = typeless;
    }
    // The host has no sRGB unordered access: such textures are typeless,
    // their unordered access views plain UNORM.
    if d.flags & UNORDERED != 0 && SRGB.iter().any(|&(srgb, _)| srgb == d.format) {
        d.format = family(d.format);
    }
    // The clear value names the format too: format, then color or depth
    // and stencil (5 words).
    let clear_value = (!clear.is_null()).then(|| {
        // SAFETY: the title passes a whole clear value.
        let mut value = unsafe { clear.cast::<[u32; 5]>().read_unaligned() };
        value[0] = pc_format(value[0]);
        if d.flags & (TARGET | UNORDERED) != 0 {
            value[0] = target_format(value[0]);
        }
        value
    });
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    // A texture the title fills, whose every subresource is uploaded before
    // anything reads it: cut from a block (what the piece held before shows
    // in no texel). A reserved texture must stay whole so `tiles` can map it.
    if !reserved
        && fills(desc)
        && d.sample_count <= 1
        && clear_value.is_none()
        && texture_layout(desc).is_some_and(|t| !t.planes[0].layout.desc.swizzle.xor())
        // SAFETY: the description has the host layout, as below.
        && let Some(t) = unsafe {
            crate::pool::texture(
                &host.device,
                (&raw const d).cast(),
                D3D12_RESOURCE_STATES(crate::host::legal_for(d.flags, crate::host::texture_state(state)) as i32),
            )
        }
    {
        crate::host::name(&t, || {
            format!("texture {}x{} f{} flags {:#x} (in a block)", d.width, d.height, d.format, d.flags)
        });
        return Ok(Some(TextureMade { texture: t, aliased_rt: None, rgb9e5_cast: false }));
    }
    // Physical-page transient RT/DS/UAV aliasing (`crate::alias_rt`): mirror
    // the title's XMemMapPhysicalPages aliasing onto shared Tier-2 heap tiles.
    if !reserved
        && !fills(desc)
        && let Some((addr, xbox_bytes)) = alias
    {
        let initial_state = D3D12_RESOURCE_STATES(
            crate::host::legal_for(d.flags, crate::host::texture_state(state)) as i32,
        );
        // SAFETY: `d` has PC layout matching `D3D12_RESOURCE_DESC`; `clear_value` matches `D3D12_CLEAR_VALUE`.
        let d3d_desc = unsafe { &*(&raw const d).cast::<D3D12_RESOURCE_DESC>() };
        let d3d_clear = clear_value
            .as_ref()
            .map(|v| unsafe { &*std::ptr::from_ref(v).cast::<D3D12_CLEAR_VALUE>() });
        if let Some((t, fp, overflow)) =
            crate::alias_rt::try_create(host, d3d_desc, initial_state, d3d_clear, addr, xbox_bytes)
        {
            crate::host::name(&t, || {
                format!("aliased RT {}x{} f{} flags {:#x}", d.width, d.height, d.format, d.flags)
            });
            return Ok(Some(TextureMade {
                texture: t,
                aliased_rt: Some((fp, overflow)),
                rgb9e5_cast: false,
            }));
        }
    }
    let mut texture: Option<ID3D12Resource> = None;
    let rgb9e5_cast = !reserved
        && alias.is_some()
        && rgb9e5_zero_copy()
        && is_rgb9e5_uint_target(&d)
        && clear_value.is_none()
        // SAFETY: the host description has the same layout as the D3D12
        // descriptor used by the normal committed allocation below.
        && {
            let desc = unsafe { &*(&raw const d).cast::<D3D12_RESOURCE_DESC>() };
            texture = create_rgb9e5_target(host, desc, &heap);
            texture.is_some()
        };
    let made = if reserved {
        // The card's own layout of 64 KiB tiles, which a reserved texture
        // must have.
        d.layout = D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE.0 as u32;
        // SAFETY: as below; a texture the title fills has no clear value.
        unsafe {
            host.device.CreateReservedResource(
                (&raw const d).cast(),
                D3D12_RESOURCE_STATES(
                    crate::host::legal_for(d.flags, crate::host::texture_state(state)) as i32,
                ),
                None,
                &mut texture,
            )
        }
    } else if rgb9e5_cast {
        Ok(())
    } else {
        // Never without zeros: unordered access (`VICTORY_NOT_ZEROED`).
        let level = if fills(desc) {
            1
        } else if desc.flags & UNORDERED == 0 {
            2
        } else {
            0
        };
        // SAFETY: the description has the host layout (checked size, same
        // fields); the out pointer is ours.
        unsafe {
            host.device.CreateCommittedResource(
                &heap,
                crate::host::fresh(level),
                (&raw const d).cast(),
                D3D12_RESOURCE_STATES(
                    crate::host::legal_for(d.flags, crate::host::texture_state(state)) as i32,
                ),
                // The same layout: format, then color or depth and stencil.
                clear_value.as_ref().map(|v| std::ptr::from_ref(v).cast()),
                &mut texture,
            )
        }
    };
    if let Err(e) = made {
        tracing::warn!(error = %e, desc = ?d, reserved, "no host texture");
        return Err(e);
    }
    if !reserved
        && let Some(t) = &texture
        && let Err(e) = crate::host::resident_soon(&host.device, t, true)
    {
        tracing::warn!(error = %e, desc = ?d, "a host texture is not resident");
        return Err(e);
    }
    if let Some(t) = &texture {
        crate::host::name(t, || {
            format!("texture {}x{} f{} flags {:#x}", d.width, d.height, d.format, d.flags)
        });
        if !reserved && d.flags & (TARGET | DEPTH | UNORDERED) != 0 {
            crate::host::hot(&host.device, t);
        }
    }
    Ok(texture.map(|texture| TextureMade { texture, aliased_rt: None, rgb9e5_cast }))
}

/// The host copy of title texture `this` if it is made and was made
/// without memory of its own (`crate::tiles`); it is not made here.
#[cfg(windows)]
pub(crate) fn host_tiled(this: This) -> Option<OnDemand> {
    if this.is_null() || !crate::tiles::wanted() {
        return None;
    }
    hosted(this, false).map(|(host, _)| host).filter(|host| host.tiled.is_some()).map(OnDemand)
}

/// The first level a view of title texture `this` may show, if its host
/// copy is made level by level and some level is held and has memory
/// (`crate::tiles::Tiled::first_shown`).
#[cfg(windows)]
pub(crate) fn first_shown(this: This) -> Option<u32> {
    host_tiled(this)?.tiled()?.first_shown()
}
