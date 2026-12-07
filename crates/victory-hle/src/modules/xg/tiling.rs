use super::*;

#[repr(C)]
pub struct PackedMips {
    pub standard: u8,
    pub packed: u8,
    pub tiles: u32,
    pub start: u32,
}

#[repr(C)]
pub struct SubresourceTiling {
    pub width: u32,
    pub height: u16,
    pub depth: u16,
    pub start: u32,
}

pub(crate) const TILE: u64 = 64 << 10;

/// `(total tiles, packed mips, tile shape in texels, in: room / out:
/// count, first, subresource tilings)`, in 64 KiB tiles of plane 0, for 2D
/// 64 KiB modes only (others fail, as on the console). The mip tail is the
/// packed part, tile 0 of each slice; tilings list the standard mips of
/// every slice in turn. With a tail the console's library lists two slices
/// at most and zeroes all but the first; so do we (the title reads slice 0
/// only).
pub(crate) extern "system" fn tiling(
    this: This,
    tiles: *mut u32,
    packed: *mut PackedMips,
    shape: *mut [u32; 3],
    count: *mut u32,
    first: u32,
    out: *mut SubresourceTiling,
) -> HRESULT {
    let c = computer(this);
    let l = &c.texture.planes[0].layout;
    if l.alignment != TILE {
        return E_FAIL;
    }
    if l.thick {
        return E_NOTIMPL;
    }
    let standard = l.first_tail_mip;
    let tail = standard < c.mips;
    let tail_tiles = match standard {
        0 => l.slice_size / TILE,
        s if s < c.mips => l.mips[s as usize - 1].offset / TILE,
        _ => 0,
    };
    let block = l.desc.block;
    // SAFETY: each output is null or room for its value; `out` has room
    // for `*count` entries.
    unsafe {
        if let Some(t) = tiles.as_mut() {
            *t = (l.size / TILE) as u32;
        }
        if let Some(p) = packed.as_mut() {
            *p = PackedMips {
                standard: standard as u8,
                packed: (c.mips - standard) as u8,
                tiles: tail_tiles as u32,
                start: 0,
            };
        }
        if let Some(s) = shape.as_mut() {
            *s = [l.block[0] * block, l.block[1] * block, l.block[2]];
        }
        if let Some(n) = count.as_mut() {
            let slices = if tail { l.slices.min(2) } else { l.slices };
            let wanted = (standard * slices).saturating_sub(first).min(*n);
            for i in 0..wanted {
                let (slice, mip) = ((first + i) / standard, (first + i) % standard);
                let m = &l.mips[mip as usize];
                let entry = if tail && slice > 0 {
                    SubresourceTiling {
                        width: 0,
                        height: 0,
                        depth: 0,
                        start: 0,
                    }
                } else {
                    SubresourceTiling {
                        width: m.pitch / l.block[0],
                        height: (m.rows / l.block[1]) as u16,
                        depth: 1,
                        start: ((u64::from(slice) * l.slice_size + m.offset) / TILE) as u32,
                    }
                };
                out.add(i as usize).write(entry);
            }
            *n = wanted;
        }
    }
    S_OK
}

/// Slot 0x30 `(plane, mip, x, y, z or slice, sample, bit position)`: an
/// element's byte offset from the texture's start. The title reads
/// texels of a 128x4 `4KB_S` texture on the CPU through it (title+0x5151c90);
/// an error returned as an offset made it read wild memory. 0 if outside.
pub(crate) extern "system" fn element_offset(
    this: This,
    plane: u32,
    mip: u32,
    x: u64,
    y: u32,
    z: u32,
    _sample: u32,
    bit: *mut u32,
) -> u64 {
    if !bit.is_null() {
        // SAFETY: the caller passes room for the bit position or null.
        unsafe { bit.write(0) };
    }
    let Some(p) = computer(this).texture.planes.get(plane as usize) else {
        return 0;
    };
    let x = u32::try_from(x).unwrap_or(u32::MAX);
    match p.layout.offset(mip, x, y, z) {
        Ok(at) => p.offset + at,
        Err(e) => {
            tracing::warn!(?e, mip, x, y, z, "texel outside its texture");
            0
        }
    }
}

/// `GetTexelCoordinate(offset, plane, mip, x, y, z or slice, sample)`, each
/// out parameter optional: the element whose bytes hold `offset` (from the
/// texture's start), the inverse of [`element_offset`]. E_INVALIDARG
/// outside the texture or in padding, E_NOTIMPL in a layout that is not
/// addressed here (XOR modes, MSAA), as the copies answer.
#[allow(clippy::too_many_arguments)]
pub(crate) extern "system" fn texel_coordinate(
    this: This,
    offset: u64,
    plane: *mut u32,
    mip: *mut u32,
    x: *mut u64,
    y: *mut u32,
    z: *mut u32,
    sample: *mut u32,
) -> HRESULT {
    let planes = &computer(this).texture.planes;
    let Some((index, p)) = planes
        .iter()
        .enumerate()
        .find(|(_, p)| (p.offset..p.offset + p.layout.size).contains(&offset))
    else {
        return E_INVALIDARG;
    };
    if !p.layout.addressable() {
        return E_NOTIMPL;
    }
    let Some((m, ex, ey, ez)) = p.layout.coordinate(offset - p.offset) else {
        return E_INVALIDARG;
    };
    // SAFETY: each is the title's out parameter or null.
    unsafe {
        for (out, value) in [(plane, index as u32), (mip, m), (y, ey), (z, ez), (sample, 0)] {
            if !out.is_null() {
                out.write(value);
            }
        }
        if !x.is_null() {
            x.write(u64::from(ex));
        }
    }
    S_OK
}

/// `GetTextureViewDescriptor(plane, descriptor out)`: refused with
/// E_INVALIDARG, the answer for a plane that has no hardware view, and the
/// eight dwords zeroed. A view here is made through the device
/// (`CreateShaderResourceView`), whose heaps hold records of their own: a
/// hardware descriptor the title wrote into one would not be read as one,
/// so none is made up.
pub(crate) extern "system" fn view_descriptor(this: This, plane: u32, out: *mut [u32; 8]) -> HRESULT {
    if !out.is_null() {
        // SAFETY: the title's descriptor out parameter.
        unsafe { out.write([0; 8]) };
    }
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::warn!(
            desc = ?computer(this).desc,
            plane,
            "XG: a texture view descriptor was asked for; refused (views are made through the device here)"
        );
    });
    E_INVALIDARG
}

/// `XG_SWIZZLE_PATTERN_INFO`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwizzlePatternInfo {
    /// The driver's own equation number: addrlib's "none" for linear,
    /// else the swizzle mode (the driver's numbering is not known here).
    pub equation: u32,
    /// The swizzle block in elements.
    pub block: [u32; 3],
}

/// `GetSwizzlePatternInfo(plane, info out)`: the plane's block in
/// elements (linear: its pitch alignment, 1, 1; thin layouts one slice).
pub(crate) extern "system" fn swizzle_pattern(this: This, plane: u32, out: *mut SwizzlePatternInfo) -> HRESULT {
    const NO_EQUATION: u32 = u32::MAX;
    let Some(p) = computer(this).texture.planes.get(plane as usize) else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    let l = &p.layout;
    let swizzle = l.desc.swizzle;
    let info = SwizzlePatternInfo {
        equation: if swizzle == Swizzle::LINEAR { NO_EQUATION } else { swizzle.0 },
        block: [l.block[0], l.block[1], if l.thick { l.block[2] } else { 1 }],
    };
    // SAFETY: checked non-null; the title's out parameter.
    unsafe { out.write(info) };
    S_OK
}

/// `GetResourceSizeBytes`: as `GetResourceLayout`'s size.
pub(crate) extern "system" fn size_bytes(this: This) -> u64 {
    computer(this).texture.size
}

/// `GetResourceBaseAlignmentBytes`: as `GetResourceLayout`'s alignment.
pub(crate) extern "system" fn alignment_bytes(this: This) -> u64 {
    computer(this).texture.alignment
}

/// `GetMipLevelOffsetBytes(plane, mip)`: where the mip's first element is,
/// from the texture's start, as [`element_offset`] places it. 0 if there is
/// no such mip.
pub(crate) extern "system" fn mip_offset(this: This, plane: u32, mip: u32) -> u64 {
    let Some(p) = computer(this).texture.planes.get(plane as usize) else {
        return 0;
    };
    match p.layout.offset(mip, 0, 0, 0) {
        Ok(at) => p.offset + at,
        Err(e) => {
            tracing::warn!(?e, plane, mip, "mip outside its texture");
            0
        }
    }
}

/// `IsTiledResource`: made for a reserved resource (a D3D12-style
/// description says so with `64KB_UNDEFINED_SWIZZLE`, a D3D11-style one
/// with `XG_RESOURCE_MISC_TILED`).
pub(crate) extern "system" fn is_tiled(this: This) -> bool {
    computer(this).tiled
}

// The library's state (`XGInitializeLibrary` and below).

pub(crate) static INITIALIZED: AtomicBool = AtomicBool::new(false);

/// The implicit initialization of creation functions: whether this call
/// did it.
pub(crate) fn initialize() -> bool {
    !INITIALIZED.swap(true, Ordering::AcqRel)
}

/// `XGInitializeLibrary()`: S_OK the first time, S_FALSE when already
/// initialized. There is no global state to allocate.
pub extern "system" fn XGInitializeLibrary() -> HRESULT {
    if initialize() { S_OK } else { S_FALSE }
}

/// `XGTerminateLibrary()`: S_OK if initialized, S_FALSE if not; creation
/// functions initialize it again.
pub extern "system" fn XGTerminateLibrary() -> HRESULT {
    if INITIALIZED.swap(false, Ordering::AcqRel) { S_OK } else { S_FALSE }
}

/// `XG_HARDWARE_VERSION_XBOX_SCARLETT_LOCKHART`, the first of the Series
/// versions; the ones below it are Xbox One GPUs.
pub(crate) const SCARLETT: u32 = 4;
pub(crate) static HARDWARE_VERSION: AtomicU32 = AtomicU32::new(SCARLETT);

/// `XGSetHardwareVersion(version)`: kept, with the implicit initialization.
/// Layouts are always the Series GPU's (RDNA 2): an Xbox One version is
/// logged as not modelled.
pub extern "system" fn XGSetHardwareVersion(version: u32) {
    initialize();
    HARDWARE_VERSION.store(version, Ordering::Relaxed);
    if version < SCARLETT {
        tracing::error!(version, "XG: Xbox One layouts are not modelled; Series layouts are computed");
    }
}
