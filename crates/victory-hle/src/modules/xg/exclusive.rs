use super::*;

/// The library's critical section (`XGEnableExclusiveLocking`): off by
/// default; when on, creation functions hold it, and `XGEnterExclusiveLock`
/// takes it (recursively, as a critical section) for the caller.
pub(crate) struct Exclusive {
    pub(crate) owner: Mutex<(Option<ThreadId>, u32)>,
    pub(crate) free: Condvar,
}

pub(crate) static LOCKING: AtomicBool = AtomicBool::new(false);
pub(crate) static EXCLUSIVE: Exclusive = Exclusive {
    owner: Mutex::new((None, 0)),
    free: Condvar::new(),
};

impl Exclusive {
    pub(crate) fn enter(&self) {
        let me = std::thread::current().id();
        let mut owner = self.owner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match owner.0 {
                None => {
                    *owner = (Some(me), 1);
                    return;
                }
                Some(o) if o == me => {
                    owner.1 += 1;
                    return;
                }
                Some(_) => owner = self.free.wait(owner).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }

    pub(crate) fn leave(&self) {
        let me = std::thread::current().id();
        let mut owner = self.owner.lock().unwrap_or_else(|e| e.into_inner());
        if owner.0 == Some(me) {
            owner.1 -= 1;
            if owner.1 == 0 {
                owner.0 = None;
                self.free.notify_one();
            }
        }
    }

    /// Held until the guard drops, if locking is on.
    pub(crate) fn hold() -> Option<ExclusiveGuard> {
        LOCKING.load(Ordering::Acquire).then(|| {
            EXCLUSIVE.enter();
            ExclusiveGuard
        })
    }
}

pub(crate) struct ExclusiveGuard;
impl Drop for ExclusiveGuard {
    fn drop(&mut self) {
        EXCLUSIVE.leave();
    }
}

/// `XGEnableExclusiveLocking(enabled)`.
pub extern "system" fn XGEnableExclusiveLocking(enabled: i32) {
    LOCKING.store(enabled != 0, Ordering::Release);
}

/// `XGEnterExclusiveLock()`: FALSE and nothing done while locking is off.
pub extern "system" fn XGEnterExclusiveLock() -> i32 {
    if !LOCKING.load(Ordering::Acquire) {
        return 0;
    }
    EXCLUSIVE.enter();
    1
}

/// `XGLeaveExclusiveLock()`: nothing while locking is off.
pub extern "system" fn XGLeaveExclusiveLock() {
    if LOCKING.load(Ordering::Acquire) {
        EXCLUSIVE.leave();
    }
}

// D3D11-style descriptions (`XG_TEXTURE1D_DESC` and the others).

pub(crate) const BIND_RENDER_TARGET: u32 = 0x20;
pub(crate) const BIND_DEPTH_STENCIL: u32 = 0x40;
pub(crate) const BIND_UNORDERED_ACCESS: u32 = 0x80;
/// `XG_RESOURCE_MISC_TILED`.
pub(crate) const MISC_TILED: u32 = 0x0800_0000;
/// `XG12_RESOURCE_MISC_ALLOW_UNORDERED_ACCESS`.
pub(crate) const ALLOW_UNORDERED_ACCESS: u32 = 4;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Texture1dDesc {
    pub width: u32,
    pub mips: u32,
    pub array: u32,
    pub format: u32,
    pub usage: u32,
    pub bind: u32,
    pub cpu_access: u32,
    pub misc: u32,
    pub swizzle: u32,
    pub pitch: u32,
}

/// Past the methods we know: a newer title's.
pub(crate) extern "system" fn beyond<const SLOT: usize>(_: This) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "texture computer method not implemented"
    );
    E_NOTIMPL
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Texture2dDesc {
    pub width: u32,
    pub height: u32,
    pub mips: u32,
    pub array: u32,
    pub format: u32,
    pub samples: u32,
    pub quality: u32,
    pub usage: u32,
    pub bind: u32,
    pub cpu_access: u32,
    pub misc: u32,
    pub swizzle: u32,
    pub pitch: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Texture3dDesc {
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub mips: u32,
    pub format: u32,
    pub usage: u32,
    pub bind: u32,
    pub cpu_access: u32,
    pub misc: u32,
    pub swizzle: u32,
    pub pitch: u32,
}

/// The parts of a D3D11-style description the layout depends on.
pub(crate) struct Classic {
    pub(crate) dimension: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth_or_array: u32,
    pub(crate) mips: u32,
    pub(crate) format: u32,
    pub(crate) samples: u32,
    pub(crate) quality: u32,
    pub(crate) bind: u32,
    pub(crate) misc: u32,
    pub(crate) swizzle: u32,
    pub(crate) pitch: u32,
}

impl From<&Texture1dDesc> for Classic {
    fn from(d: &Texture1dDesc) -> Classic {
        Classic {
            dimension: TEXTURE_1D,
            width: d.width,
            height: 1,
            depth_or_array: d.array,
            mips: d.mips,
            format: d.format,
            samples: 1,
            quality: 0,
            bind: d.bind,
            misc: d.misc,
            swizzle: d.swizzle,
            pitch: d.pitch,
        }
    }
}

impl From<&Texture2dDesc> for Classic {
    fn from(d: &Texture2dDesc) -> Classic {
        Classic {
            dimension: TEXTURE_2D,
            width: d.width,
            height: d.height,
            depth_or_array: d.array,
            mips: d.mips,
            format: d.format,
            samples: d.samples,
            quality: d.quality,
            bind: d.bind,
            misc: d.misc,
            swizzle: d.swizzle,
            pitch: d.pitch,
        }
    }
}

impl From<&Texture3dDesc> for Classic {
    fn from(d: &Texture3dDesc) -> Classic {
        Classic {
            dimension: TEXTURE_3D,
            width: d.width,
            height: d.height,
            depth_or_array: d.depth,
            mips: d.mips,
            format: d.format,
            samples: 1,
            quality: 0,
            bind: d.bind,
            misc: d.misc,
            swizzle: d.swizzle,
            pitch: d.pitch,
        }
    }
}

impl Classic {
    /// The D3D12-style description of the same texture in the swizzle mode
    /// it names, and whether it is tiled; `None` if it does not fit one
    /// (no mode, sizes past the D3D12 fields).
    pub(crate) fn resource(&self) -> Option<(ResourceDesc, bool)> {
        if self.swizzle == NO_MODE || self.swizzle > 0xff {
            return None;
        }
        let mut flags = 0;
        if self.bind & BIND_RENDER_TARGET != 0 {
            flags |= texture::ALLOW_RENDER_TARGET;
        }
        if self.bind & BIND_DEPTH_STENCIL != 0 {
            flags |= texture::ALLOW_DEPTH_STENCIL;
        }
        if self.bind & BIND_UNORDERED_ACCESS != 0 {
            flags |= ALLOW_UNORDERED_ACCESS;
        }
        Some((
            ResourceDesc {
                dimension: self.dimension,
                alignment: 0,
                width: u64::from(self.width),
                height: self.height,
                depth_or_array: u16::try_from(self.depth_or_array.max(1)).ok()?,
                mips: u16::try_from(self.mips).ok()?,
                format: self.format,
                samples: self.samples.max(1),
                quality: self.quality,
                layout: SWIZZLED | self.swizzle,
                flags,
            },
            self.misc & MISC_TILED != 0,
        ))
    }
}

/// A computer for a D3D11-style description. A `Pitch` other than 0 or the
/// layout's own row pitch (in texels) cannot be laid out here: refused.
pub(crate) fn create_classic(desc: Option<Classic>, out: *mut This) -> HRESULT {
    let (Some(desc), false) = (desc, out.is_null()) else {
        return E_INVALIDARG;
    };
    let Some((resource, tiled)) = desc.resource() else {
        tracing::warn!(swizzle = desc.swizzle, "XG description without a usable swizzle mode");
        return E_INVALIDARG;
    };
    let hr = create(resource, tiled, out);
    if hr != S_OK || desc.pitch == 0 {
        return hr;
    }
    // SAFETY: made just now through the caller's pointer.
    let made = unsafe { out.read() };
    let l = &computer(made).texture.planes[0].layout;
    let own = l.mips[0].pitch * l.desc.block;
    if desc.pitch != own {
        tracing::warn!(asked = desc.pitch, own, "XG: a row pitch of the caller's is not laid out here");
        release(made);
        // SAFETY: the caller's out pointer.
        unsafe { out.write(std::ptr::null_mut()) };
        return E_NOTIMPL;
    }
    S_OK
}

pub extern "system" fn XGCreateTexture1DComputer(desc: *const Texture1dDesc, out: *mut This) -> HRESULT {
    // SAFETY: the title passes a description (null tolerated).
    create_classic(unsafe { desc.as_ref() }.map(Classic::from), out)
}

pub extern "system" fn XGCreateTexture2DComputer(desc: *const Texture2dDesc, out: *mut This) -> HRESULT {
    // SAFETY: as above.
    create_classic(unsafe { desc.as_ref() }.map(Classic::from), out)
}

pub extern "system" fn XGCreateTexture3DComputer(desc: *const Texture3dDesc, out: *mut This) -> HRESULT {
    // SAFETY: as above.
    create_classic(unsafe { desc.as_ref() }.map(Classic::from), out)
}

/// `XGComputeTexture*Layout`: a computer's `GetResourceLayout`.
pub(crate) fn compute_layout(desc: Option<Classic>, out: *mut LayoutOut) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let mut c = std::ptr::null_mut();
    let hr = create_classic(desc, &mut c);
    if hr != S_OK {
        return hr;
    }
    let hr = layout(c, out);
    release(c);
    hr
}

pub extern "system" fn XGComputeTexture1DLayout(desc: *const Texture1dDesc, out: *mut LayoutOut) -> HRESULT {
    // SAFETY: the title passes a description (null tolerated).
    compute_layout(unsafe { desc.as_ref() }.map(Classic::from), out)
}

pub extern "system" fn XGComputeTexture2DLayout(desc: *const Texture2dDesc, out: *mut LayoutOut) -> HRESULT {
    // SAFETY: as above.
    compute_layout(unsafe { desc.as_ref() }.map(Classic::from), out)
}

pub extern "system" fn XGComputeTexture3DLayout(desc: *const Texture3dDesc, out: *mut LayoutOut) -> HRESULT {
    // SAFETY: as above.
    compute_layout(unsafe { desc.as_ref() }.map(Classic::from), out)
}

/// `XGComputeOptimalSwizzleMode(dimension, format, width, height, depth or
/// array, samples, bind flags, misc flags)`, deprecated for
/// `XGSuggestSwizzleMode`: the same pick ([`layout_swizzle`]), the 64 KiB
/// tiled mode for `XG_RESOURCE_MISC_TILED`. `XG_SWIZZLE_MODE_INVALID` where
/// there is none (a dimension that is not a texture, a tiled depth buffer).
#[allow(clippy::too_many_arguments)]
pub extern "system" fn XGComputeOptimalSwizzleMode(
    kind: u32,
    _format: u32,
    _width: u32,
    _height: u32,
    _depth_or_array: u32,
    _samples: u32,
    bind: u32,
    misc: u32,
) -> u32 {
    let Some(dim) = dimension(kind) else {
        return NO_MODE;
    };
    let mut flags = 0;
    if bind & BIND_RENDER_TARGET != 0 {
        flags |= texture::ALLOW_RENDER_TARGET;
    }
    if bind & BIND_DEPTH_STENCIL != 0 {
        flags |= texture::ALLOW_DEPTH_STENCIL;
    }
    let layout = if misc & MISC_TILED != 0 { texture::LAYOUT_64KB_UNDEFINED } else { 0 };
    layout_swizzle(dim, layout, flags).map_or(NO_MODE, |s| s.0)
}

/// `XG_BUFFER_DESC` (D3D11's buffer description).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BufferDesc {
    pub byte_width: u32,
    pub usage: u32,
    pub bind: u32,
    pub cpu_access: u32,
    pub misc: u32,
    pub stride: u32,
}

/// `XGComputeBufferLayout(description, layout out)`: one plane of one
/// mip, sized and aligned as the device places a buffer (64 KiB; see
/// `victory_gpu::resource::footprint`), so the two agree.
pub extern "system" fn XGComputeBufferLayout(desc: *const BufferDesc, out: *mut LayoutOut) -> HRESULT {
    const KIB_64: u64 = 64 << 10;
    const BUFFER: u32 = 1;
    // SAFETY: the title passes a description (null tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if out.is_null() || desc.byte_width == 0 {
        return E_INVALIDARG;
    }
    let size = u64::from(desc.byte_width).next_multiple_of(KIB_64);
    // SAFETY: plain integers; every field is written or zero.
    let mut layout: LayoutOut = unsafe { std::mem::zeroed() };
    (layout.size, layout.alignment, layout.mips, layout.planes, layout.dimension) = (size, KIB_64, 1, 1, BUFFER);
    let plane = &mut layout.plane[0];
    (plane.usage, plane.size, plane.slice_size, plane.alignment, plane.element_bytes, plane.standard_mips) =
        (1, size, size, KIB_64, 1, 1);
    plane.mips[0] = MipOut {
        size,
        slice_size: size,
        pitch_texels: desc.byte_width,
        pitch_bytes: desc.byte_width,
        alignment: KIB_64 as u32,
        padded: [desc.byte_width, 1, 1],
        elements: [desc.byte_width, 1],
        texels: [desc.byte_width, 1],
        depth_or_array: 1,
        samples: 1,
        swizzle: Swizzle::LINEAR.0,
        ..MipOut::default()
    };
    // SAFETY: the title's layout out parameter.
    unsafe { out.write(layout) };
    S_OK
}

/// The depth formats (XG's numbers are DXGI's): with stencil, 32- and
/// 24-bit (typed and typeless), 32-bit float and 16-bit.
pub(crate) fn is_depth_format(format: u32) -> bool {
    matches!(format, 19 | 20 | 39 | 40 | 44 | 45 | 53 | 55)
}

/// `XGComputeOptimalDepthStencilSwizzleMode(format, width, height, depth or
/// array, samples, compressed, tiled, texture compatible, mode out)`,
/// deprecated for `XGSuggestSwizzleMode`: the depth mode it picks
/// (`SW_64KB_Z_X`), none for a tiled depth buffer, as
/// [`XGComputeOptimalSwizzleMode`] answers.
#[allow(clippy::too_many_arguments)]
pub extern "system" fn XGComputeOptimalDepthStencilSwizzleMode(
    _format: u32,
    _width: u32,
    _height: u32,
    _depth_or_array: u32,
    _samples: u32,
    _compressed: i32,
    tiled: i32,
    _texture_compatible: i32,
    out: *mut u32,
) {
    if out.is_null() {
        return;
    }
    let misc = if tiled != 0 { MISC_TILED } else { 0 };
    let mode = XGComputeOptimalSwizzleMode(TEXTURE_2D, 0, 0, 0, 0, 0, BIND_DEPTH_STENCIL, misc);
    // SAFETY: the title's out parameter.
    unsafe { out.write(mode) };
}

/// `XGValidateDepthStencilSwizzleMode(format, samples, mode)`: S_OK for a
/// depth format in the depth mode the layouts here have (`SW_64KB_Z_X`),
/// at 1, 2, 4 or 8 samples; E_INVALIDARG otherwise.
pub extern "system" fn XGValidateDepthStencilSwizzleMode(format: u32, samples: u32, mode: u32) -> HRESULT {
    let ok = is_depth_format(format) && matches!(samples, 1 | 2 | 4 | 8) && mode == Swizzle::SW_64KB_Z_X.0;
    if ok { S_OK } else { E_INVALIDARG }
}

/// `XGValidateDescriptor(dwords, descriptor, flags)`: a descriptor of the
/// console's sizes (4 dwords for a buffer or sampler, 8 for a texture).
// shortcut: the descriptor's fields are not checked.
pub extern "system" fn XGValidateDescriptor(dwords: u32, descriptor: *const u32, _flags: u32) -> HRESULT {
    if descriptor.is_null() || !matches!(dwords, 4 | 8) {
        return E_INVALIDARG;
    }
    S_OK
}

/// `XGComputeTileShape(dimension, format, bytes per element, samples,
/// texels out, elements out)`: the shape of one 64 KiB tile, as the tiled
/// layout ([`layout_swizzle`]: `SW_64KB_S`) blocks it; 1D tiles are 64 KiB
/// of elements in a row. With `XG_FORMAT_UNKNOWN` the element size is the
/// caller's (1, 2, 4, 8 or 16) and the texel shape zeros. Samples: 1, or 1,
/// 2, 4 or 8 for 2D.
pub extern "system" fn XGComputeTileShape(
    kind: u32,
    format: u32,
    bytes_per_element: u32,
    samples: u32,
    texels: *mut [u32; 3],
    elements: *mut [u32; 3],
) -> HRESULT {
    let Some(dim) = dimension(kind) else {
        return E_INVALIDARG;
    };
    let samples_ok = match dim {
        Dimension::Tex2d => matches!(samples, 1 | 2 | 4 | 8),
        _ => samples == 1,
    };
    if !samples_ok {
        return E_INVALIDARG;
    }
    let (element_bytes, block) = if format == 0 {
        if !matches!(bytes_per_element, 1 | 2 | 4 | 8 | 16) {
            return E_INVALIDARG;
        }
        (bytes_per_element, 1)
    } else {
        match texture::format(format) {
            Some(f) if !f.stencil => (f.bytes, f.block),
            _ => return E_INVALIDARG,
        }
    };
    let shape = if dim == Dimension::Tex1d {
        [(TILE as u32) / element_bytes, 1, 1]
    } else {
        let layout = Layout::new(&texture::Desc {
            dimension: dim,
            width: 1024 * block,
            height: 1024 * block,
            depth: if dim == Dimension::Tex3d { 256 } else { 1 },
            mips: 1,
            element_bytes,
            block,
            samples,
            swizzle: Swizzle::SW_64KB_S,
        });
        match layout {
            Ok(l) => l.block,
            Err(e) => {
                tracing::warn!(?e, kind, format, samples, "no tile shape");
                return E_INVALIDARG;
            }
        }
    };
    // SAFETY: each output is null or room for three values.
    unsafe {
        if let Some(e) = elements.as_mut() {
            *e = shape;
        }
        if let Some(t) = texels.as_mut() {
            *t = if format == 0 {
                [0; 3]
            } else {
                [shape[0] * block, shape[1] * block, shape[2]]
            };
        }
    }
    S_OK
}
