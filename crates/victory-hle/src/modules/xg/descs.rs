use super::*;

/// `D3D12_RESOURCE_DESC`, whose layout field carries `0x100 | swizzle
/// mode` on the console (1 row major, 0 "pick one").
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ResourceDesc {
    pub dimension: u32,
    pub alignment: u64,
    pub width: u64,
    pub height: u32,
    pub depth_or_array: u16,
    pub mips: u16,
    pub format: u32,
    pub samples: u32,
    pub quality: u32,
    pub layout: u32,
    pub flags: u32,
}
const _: () = assert!(size_of::<ResourceDesc>() == 0x38);

pub(crate) const SWIZZLED: u32 = 0x100;
pub(crate) const TEXTURE_1D: u32 = 2;
pub(crate) const TEXTURE_2D: u32 = 3;
pub(crate) const TEXTURE_3D: u32 = 4;
/// `XG_SWIZZLE_MODE_INVALID`.
pub(crate) const NO_MODE: u32 = 0xffff_ffff;

pub(crate) fn dimension(kind: u32) -> Option<Dimension> {
    match kind {
        TEXTURE_1D => Some(Dimension::Tex1d),
        TEXTURE_2D => Some(Dimension::Tex2d),
        TEXTURE_3D => Some(Dimension::Tex3d),
        _ => None,
    }
}

/// `XGSuggestSwizzleMode(desc, flags, out layout)`; the title passes flags
/// 0 and puts the result in the description's layout field.
///
/// A layout field holding a swizzle mode (`0x100 | mode`) is
/// ignored, and `64KB_UNDEFINED_SWIZZLE` marks a reserved (tiled) resource,
/// which gets the mode the device and computers give such textures
/// ([`layout_swizzle`]); otherwise the library's pick for the dimension and
/// flags. The answer is in layout encoding.
///
/// shortcut: the flags (optimize for performance, the default, or for
/// memory footprint) are not looked at: what the driver picks for a small
/// footprint is not documented.
pub extern "system" fn XGSuggestSwizzleMode(
    desc: *const ResourceDesc,
    flags: u32,
    out: *mut u32,
) -> HRESULT {
    // SAFETY: the title passes a description and room for the layout
    // (either may be null).
    let (Some(desc), Some(out)) = (unsafe { (desc.as_ref(), out.as_mut()) }) else {
        return E_INVALIDARG;
    };
    let Some(dim) = dimension(desc.dimension) else {
        return E_INVALIDARG;
    };
    let layout = match desc.layout {
        l @ (texture::LAYOUT_64KB_UNDEFINED | texture::LAYOUT_64KB_STANDARD) => l,
        _ => 0,
    };
    if flags != 0 {
        tracing::debug!(flags, "swizzle mode suggestion flags not looked at");
    }
    match layout_swizzle(dim, layout, desc.flags) {
        Some(mode) => {
            *out = SWIZZLED | mode.0;
            tracing::debug!(
                width = desc.width,
                height = desc.height,
                depth_or_array = desc.depth_or_array,
                mips = desc.mips,
                format = desc.format,
                dimension = desc.dimension,
                flags = format_args!("{:#x}", desc.flags),
                asked = format_args!("{flags:#x}"),
                layout = format_args!("{:#x}", *out),
                "suggested swizzle mode"
            );
            S_OK
        }
        None => {
            tracing::warn!(?desc, "no 64 KiB tiled mode for this description");
            E_NOTIMPL
        }
    }
}

#[repr(C)]
pub struct Computer {
    pub(crate) vtable: &'static Vtable,
    pub(crate) refs: AtomicU32,
    pub(crate) desc: ResourceDesc,
    pub(crate) mips: u32,
    pub(crate) texture: Texture,
    /// Made for a tiled (reserved) resource: `64KB_UNDEFINED_SWIZZLE`, or a
    /// D3D11-style description with `XG_RESOURCE_MISC_TILED`.
    pub(crate) tiled: bool,
}

pub(crate) type This = *mut Computer;

pub(crate) fn computer<'a>(this: This) -> &'a Computer {
    // SAFETY: called from computer methods only.
    unsafe { &*this }
}

pub extern "system" fn XGCreateTextureComputer(
    desc: *const ResourceDesc,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description and room for a pointer.
    let (Some(&desc), false) = (unsafe { desc.as_ref() }, out.is_null()) else {
        return E_INVALIDARG;
    };
    let tiled = desc.layout == texture::LAYOUT_64KB_UNDEFINED;
    create(desc, tiled, out)
}

/// A computer for `desc`, through `out` (non-null).
pub(crate) fn create(desc: ResourceDesc, tiled: bool, out: *mut This) -> HRESULT {
    let _lock = Exclusive::hold();
    initialize();
    let Some(texture) = texture(&desc) else {
        tracing::warn!(?desc, "no texture layout");
        return E_INVALIDARG;
    };
    tracing::debug!(
        width = desc.width,
        height = desc.height,
        format = desc.format,
        layout = format_args!("{:#x}", desc.layout),
        size = texture.size,
        "texture computer"
    );
    let mips = texture.planes[0].layout.mips.len() as u32;
    let computer = Box::new(Computer {
        vtable: &VTABLE,
        refs: AtomicU32::new(1),
        desc,
        mips,
        texture,
        tiled,
    });
    // SAFETY: the caller checked it is non-null.
    unsafe { out.write(Box::into_raw(computer)) };
    S_OK
}

pub(crate) fn texture(desc: &ResourceDesc) -> Option<Texture> {
    let dimension = dimension(desc.dimension)?;
    let swizzle = layout_swizzle(dimension, desc.layout, desc.flags)?;
    if !mode_allowed(desc, dimension, swizzle) {
        return None;
    }
    let mut texture = Texture::new(&TextureDesc {
        dimension,
        width: u32::try_from(desc.width).ok()?,
        height: desc.height,
        depth_or_array: u32::from(desc.depth_or_array),
        mips: u32::from(desc.mips),
        format: desc.format,
        samples: desc.samples.max(1),
        swizzle,
    })
    .ok()?;
    // Offsets are from the texture's start, which the title places on a
    // block boundary.
    for plane in &mut texture.planes {
        plane.layout.configure_xor(crate::console::current().pipes());
    }
    // The layout struct has room for 15 mips.
    (texture.planes[0].layout.mips.len() <= MIPS).then_some(texture)
}

pub(crate) const MIPS: usize = 15;

/// The swizzle modes GFX10 refuses for a description: a 2D depth or
/// stencil surface only takes the Z-order mode, the Z-order mode takes
/// neither elements wider than 64 bits nor block-compressed formats, and
/// there is no 4 KiB render mode.
pub(crate) fn mode_allowed(desc: &ResourceDesc, dimension: Dimension, swizzle: Swizzle) -> bool {
    let depth = desc.flags & texture::ALLOW_DEPTH_STENCIL != 0 && dimension == Dimension::Tex2d;
    let wide =
        victory_formats::texture::format(desc.format).is_some_and(|f| f.bytes > 8 || f.block != 1);
    let z = swizzle == Swizzle::SW_64KB_Z_X;
    swizzle != Swizzle::SW_4KB_R_X && (!depth || z) && !(z && wide)
}

/// One mip in the layout the title reads (offsets 0x00, 0x08, 0x10 and
/// 0x1c are read by the title; the rest follow the library's
/// older public shape).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct MipOut {
    pub size: u64,
    pub offset: u64,
    pub slice_size: u64,
    pub pitch_texels: u32,
    pub pitch_bytes: u32,
    pub alignment: u32,
    /// Width, height in elements, depth or array size.
    pub padded: [u32; 3],
    pub elements: [u32; 2],
    pub texels: [u32; 2],
    pub depth_or_array: u32,
    pub samples: u32,
    pub swizzle: u32,
    pub bank_rotation: [u64; 2],
    pub slice_depth: u32,
    pub in_tail: u32,
    /// Where a tail mip starts in elements: x bits 0-10, y 11-21.
    pub tail_position: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PlaneOut {
    /// 1 data, 7 depth, 8 stencil (metadata planes are not made).
    pub usage: u32,
    pub size: u64,
    pub slice_size: u64,
    pub offset: u64,
    pub alignment: u64,
    pub element_bytes: u32,
    pub standard_mips: u32,
    pub tail_mips: u32,
    pub mips: [MipOut; MIPS],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct LayoutOut {
    pub size: u64,
    pub alignment: u64,
    pub mips: u32,
    pub planes: u32,
    pub plane: [PlaneOut; 4],
    pub dimension: u32,
}
const _: () = assert!(size_of::<MipOut>() == 0x70);
const _: () = assert!(size_of::<PlaneOut>() == 0x6c8);
const _: () = assert!(size_of::<LayoutOut>() == 0x1b40);

pub(crate) fn mip_out(desc: &ResourceDesc, l: &Layout, i: usize) -> MipOut {
    let m = &l.mips[i];
    let bpe = u64::from(l.desc.element_bytes);
    let block = l.desc.block;
    let three_d = desc.dimension == TEXTURE_3D;
    let array = u32::from(desc.depth_or_array).max(1);
    let mut out = MipOut {
        pitch_texels: m.pitch * block,
        pitch_bytes: m.pitch * l.desc.element_bytes,
        padded: [m.pitch, m.rows, if three_d { m.depth_pitch } else { array }],
        elements: [m.width, m.height],
        texels: [((desc.width >> i) as u32).max(1), (desc.height >> i).max(1)],
        depth_or_array: if three_d { m.depth } else { array },
        samples: l.desc.samples,
        slice_depth: l.block[2],
        // Tail mips too: the tail sits inside one block of the surface's
        // own mode, and `Layout::offset` addresses it with that pattern.
        swizzle: l.desc.swizzle.0,
        ..MipOut::default()
    };
    let slice = u64::from(m.pitch) * u64::from(m.rows) * bpe;
    let depth = u64::from(if three_d { m.depth_pitch } else { 1 });
    match m.tail {
        None => {
            out.offset = m.offset;
            out.slice_size = slice * u64::from(l.desc.samples);
            out.size = out.slice_size * depth;
            out.alignment = l.alignment as u32;
        }
        Some(t) => {
            out.in_tail = 1;
            out.alignment = 256;
            if l.thick {
                // A 3D tail mip is placed by position, not by offset.
                out.slice_size = l.alignment / u64::from(l.block[2]);
                out.tail_position = t.x | t.y << 11;
            } else {
                out.offset = u64::from(t.offset);
                out.slice_size = slice;
            }
            out.size = out.slice_size * depth;
        }
    }
    out
}

pub(crate) extern "system" fn add_ref(this: This) -> u32 {
    computer(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}

pub(crate) extern "system" fn release(this: This) -> u32 {
    let left = computer(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: made by `Box::into_raw` in `XGCreateTextureComputer`; the
        // last reference is gone.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

pub(crate) extern "system" fn layout(this: This, out: *mut LayoutOut) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let c = computer(this);
    // SAFETY: the title passes room for the layout; every field is plain
    // data, so zeroes are a valid start.
    let out = unsafe {
        out.write_bytes(0, 1);
        &mut *out
    };
    out.size = c.texture.size;
    out.alignment = c.texture.alignment;
    out.mips = c.mips;
    out.planes = c.texture.planes.len() as u32;
    out.dimension = c.desc.dimension;
    // The library calls a depth plane "depth" only beside stencil or
    // without mips.
    let depth =
        c.desc.flags & texture::ALLOW_DEPTH_STENCIL != 0 && (c.texture.planes.len() > 1 || c.mips == 1);
    for (plane, p) in out.plane.iter_mut().zip(&c.texture.planes) {
        let l = &p.layout;
        plane.usage = match (p.stencil, depth) {
            (true, _) => 8,
            (false, true) => 7,
            (false, false) => 1,
        };
        plane.size = l.size;
        plane.slice_size = l.slice_size;
        plane.offset = p.offset;
        plane.alignment = l.alignment;
        plane.element_bytes = l.desc.element_bytes;
        plane.standard_mips = l.first_tail_mip;
        plane.tail_mips = c.mips - l.first_tail_mip;
        for (i, mip) in plane.mips.iter_mut().take(l.mips.len()).enumerate() {
            *mip = mip_out(&c.desc, l, i);
        }
    }
    S_OK
}

/// The plane, its mip and array slice for a subresource index, and the
/// tiled bytes and the linear bytes the copy touches.
pub(crate) struct CopyArgs<'a> {
    pub(crate) layout: &'a Layout,
    pub(crate) mip: u32,
    pub(crate) slice: u32,
    pub(crate) tiled: usize,
    pub(crate) linear: usize,
}

pub(crate) fn copy_args(
    c: &Computer,
    plane: u32,
    subresource: u32,
    row: u32,
    depth: u32,
) -> Option<CopyArgs<'_>> {
    let p = c.texture.planes.get(plane as usize)?;
    let l = &p.layout;
    let (mip, slice) = (subresource % c.mips, subresource / c.mips);
    let m = l.mips.get(mip as usize)?;
    let bytes = m.width as usize * l.desc.element_bytes as usize;
    let depths = l.subresource_depth(mip) as usize;
    let linear = (depths - 1) * depth as usize + (m.height as usize - 1) * row as usize + bytes;
    Some(CopyArgs {
        layout: l,
        mip,
        slice,
        tiled: (p.offset + l.size) as usize,
        linear,
    })
}

pub(crate) fn result(r: Result<(), Error>) -> HRESULT {
    match r {
        Ok(()) => S_OK,
        Err(Error::Unsupported) => E_NOTIMPL,
        Err(_) => E_INVALIDARG,
    }
}

/// `(tiled base, plane, subresource, linear, row pitch, depth pitch)`.
pub(crate) extern "system" fn copy_into(
    this: This,
    tiled: *mut u8,
    plane: u32,
    subresource: u32,
    linear: *const u8,
    row: u32,
    depth: u32,
) -> HRESULT {
    let c = computer(this);
    let Some(a) = copy_args(c, plane, subresource, row, depth) else {
        return E_INVALIDARG;
    };
    if tiled.is_null() || linear.is_null() {
        return E_INVALIDARG;
    }
    let offset = c.texture.planes[plane as usize].offset as usize;
    // SAFETY: the title's memory holds the whole texture and its rows.
    let (tiled, linear) = unsafe {
        (
            std::slice::from_raw_parts_mut(tiled.add(offset), a.tiled - offset),
            std::slice::from_raw_parts(linear, a.linear),
        )
    };
    let r = a
        .layout
        .tile(tiled, a.mip, a.slice, linear, row as usize, depth as usize);
    if r.is_err() {
        tracing::warn!(?r, desc = ?c.desc, subresource, "copy into a texture failed");
    }
    result(r)
}

/// `(linear, plane, subresource, sample, tiled base, row pitch, depth
/// pitch)`. The sample is not needed: a multisampled layout is not
/// addressable here, so its copies are refused (E_NOTIMPL) rather than
/// given sample 0.
#[allow(clippy::too_many_arguments)]
pub(crate) extern "system" fn copy_from(
    this: This,
    linear: *mut u8,
    plane: u32,
    subresource: u32,
    _sample: u32,
    tiled: *const u8,
    row: u32,
    depth: u32,
) -> HRESULT {
    let c = computer(this);
    let Some(a) = copy_args(c, plane, subresource, row, depth) else {
        return E_INVALIDARG;
    };
    if tiled.is_null() || linear.is_null() {
        return E_INVALIDARG;
    }
    let offset = c.texture.planes[plane as usize].offset as usize;
    // SAFETY: the title's memory holds the whole texture and its rows.
    let (tiled, linear) = unsafe {
        (
            std::slice::from_raw_parts(tiled.add(offset), a.tiled - offset),
            std::slice::from_raw_parts_mut(linear, a.linear),
        )
    };
    let r = a
        .layout
        .detile(tiled, a.mip, a.slice, linear, row as usize, depth as usize);
    if r.is_err() {
        tracing::warn!(?r, desc = ?c.desc, subresource, "copy out of a texture failed");
    }
    result(r)
}
