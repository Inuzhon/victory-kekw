use super::*;

impl ResourceDesc {
/// The texture of this one's levels from `base` on.
pub(super) fn levels_from(&self, base: u32) -> ResourceDesc {
    let mut d = *self;
    if base > 0 {
        d.width = (d.width >> base).max(1);
        d.height = (d.height >> base).max(1);
        d.mip_levels -= base as u16;
    }
    d
}
}


impl PlacedFootprint {
/// The bytes it spans in a buffer: every row pitched but the last.
pub(crate) fn bytes(&self) -> Option<u64> {
    let (element, block_width, block_height) = texel_block(self.format)?;
    let lines = u64::from(self.height).div_ceil(block_height) * u64::from(self.depth);
    let last = u64::from(self.width).div_ceil(block_width) * element;
    Some(u64::from(self.row_pitch) * lines.saturating_sub(1) + last)
}

/// For a read back through a host buffer: this footprint at offset 0
/// with its rows pitched as the host wants them (multiples of 256
/// bytes), then the bytes that buffer needs, the bytes of a row, the
/// rows, and the title's own pitch.
pub(crate) fn host_rows(&self) -> Option<(PlacedFootprint, [u64; 4])> {
    let (element, block_width, block_height) = texel_block(self.format)?;
    let lines = (u64::from(self.height).div_ceil(block_height) * u64::from(self.depth)).max(1);
    let row = u64::from(self.width).div_ceil(block_width) * element;
    let pitch = row.max(1).next_multiple_of(256);
    let host = PlacedFootprint {
        offset: 0,
        row_pitch: u32::try_from(pitch).ok()?,
        ..*self
    };
    Some((host, [pitch * lines, row, lines, u64::from(self.row_pitch)]))
}

/// A compact host footprint and the first byte and row layout to update
/// in the guest. Padding and texels outside the destination box stay put.
pub(crate) fn readback_region(
    &self,
    origin: [u32; 3],
    extent: [u32; 3],
) -> Option<(Self, u64, u64, ReadbackRows)> {
    let bounds = [self.width, self.height, self.depth];
    for i in 0..3 {
        if extent[i] == 0 || origin[i].checked_add(extent[i])? > bounds[i] {
            return None;
        }
    }
    let (element, block) = element(self.format)?;
    let (bytes, wide, high) = if matches!(self.format, 68 | 69) {
        (4, 2, 1)
    } else {
        (element, block, block)
    };
    let [x, y, z] = origin.map(u64::from);
    if x % wide != 0 || y % high != 0 {
        return None;
    }
    let pitch = u64::from(self.row_pitch);
    if u64::from(self.width).div_ceil(wide) * bytes > pitch {
        return None;
    }
    let slice_pitch = pitch.checked_mul(u64::from(self.height).div_ceil(high))?;
    let offset = self
        .offset
        .checked_add(z.checked_mul(slice_pitch)?)?
        .checked_add((y / high).checked_mul(pitch)?)?
        .checked_add(x / wide * bytes)?;
    let [width, height, depth] = extent;
    // Placed footprints describe whole blocks even when the source mip is
    // narrower than one. A logical 1x1 BC mip has a 4x4 host footprint.
    let compact = Self {
        width: width.checked_next_multiple_of(wide as u32)?,
        height: height.checked_next_multiple_of(high as u32)?,
        depth: 1,
        ..*self
    };
    let (mut host, [slice_bytes, row, rows, _]) = compact.host_rows()?;
    host.depth = depth;
    let size = slice_bytes.checked_mul(u64::from(depth))?;
    let span = (u64::from(depth) - 1)
        .checked_mul(slice_pitch)?
        .checked_add((rows - 1).checked_mul(pitch)?)?
        .checked_add(row)?;
    offset.checked_add(span)?;
    usize::try_from(size).ok()?;
    usize::try_from(span).ok()?;
    let shape = ReadbackRows {
        row: row.try_into().ok()?,
        rows: rows.try_into().ok()?,
        depth: depth as usize,
        pitch: pitch.try_into().ok()?,
        slice_pitch: slice_pitch.try_into().ok()?,
    };
    Some((host, size, offset, shape))
}
}


impl ReadbackRows {
pub(crate) fn guest_bytes(&self) -> usize {
    (self.depth - 1) * self.slice_pitch + (self.rows - 1) * self.pitch + self.row
}
}


impl ResourceDesc1 {
/// The plain description it starts with.
pub(super) fn plain(&self) -> ResourceDesc {
    ResourceDesc {
        dimension: self.dimension,
        alignment: self.alignment,
        width: self.width,
        height: self.height,
        depth_or_array_size: self.depth_or_array_size,
        mip_levels: self.mip_levels,
        format: self.format,
        sample_count: self.sample_count,
        sample_quality: self.sample_quality,
        layout: self.layout,
        flags: self.flags,
    }
}
}


impl Memory {
/// A committed resource's memory: from the title's allocator if the
/// runtime named one, else our own; zeroed either way.
pub(super) fn for_resource(info: AllocationInfo, heap_kind: u32) -> Result<Memory, HRESULT> {
    let Some(&(alloc, _)) = ALLOCATOR.get() else {
        return Memory::new(info);
    };
    let layout = Layout::from_size_align(info.size as usize, info.alignment as usize)
        .map_err(|_| E_INVALIDARG)?;
    let attributes = resource_attributes(info, heap_kind);
    let ptr =
        NonNull::new(alloc(layout.size(), attributes).cast::<u8>()).ok_or(E_OUTOFMEMORY)?;
    // SAFETY: the allocator handed out `size` bytes.
    unsafe { ptr.as_ptr().write_bytes(0, layout.size()) };
    Ok(Memory {
        ptr,
        layout,
        attributes: Some(attributes),
    })
}

/// `size` zeroed bytes aligned to `alignment` (a power of two).
pub(crate) fn zeroed(size: u64, alignment: u64) -> Result<Memory, HRESULT> {
    Memory::new(AllocationInfo { size, alignment })
}

pub(crate) fn address(&self) -> u64 {
    self.ptr.as_ptr() as u64
}

pub(super) fn new(info: AllocationInfo) -> Result<Memory, HRESULT> {
    let layout = usize::try_from(info.size)
        .ok()
        .zip(usize::try_from(info.alignment).ok())
        .filter(|&(size, _)| size > 0)
        .and_then(|(size, align)| Layout::from_size_align(size, align).ok())
        .ok_or(E_INVALIDARG)?;
    // SAFETY: the size is non-zero.
    let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(E_OUTOFMEMORY)?;
    // The big ones are named in the log: the memory line counts our own
    // allocations by size, and these are the title's memory given out
    // of ours (a heap it made through the device, a descriptor heap).
    if info.size >= 32 << 20 {
        tracing::info!(mb = info.size >> 20, at = ?ptr, "memory for the title from our allocator (a heap or a descriptor heap)");
    }
    Ok(Memory {
        ptr,
        layout,
        attributes: None,
    })
}
}


impl HostTexture {
pub(crate) fn flags(&self) -> u32 {
    self.flags
}

pub(super) fn new(texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource, state: u32) -> HostTexture {
    use std::sync::atomic::Ordering::Relaxed;
    let bytes = host_bytes(&texture);
    // SAFETY: a live texture.
    let flags = unsafe { texture.GetDesc() }.Flags.0 as u32;
    HOST_TEXTURES[0].fetch_add(1, Relaxed);
    HOST_TEXTURES[1].fetch_add(bytes, Relaxed);
    HostTexture {
        texture,
        state: std::sync::atomic::AtomicU32::new(state),
        rgb9e5_cast: false,
        bytes,
        filled: false,
        tiled: None,
        base: 0,
        serial: SERIAL.fetch_add(1, Relaxed) + 1,
        grown: Default::default(),
        holds: Default::default(),
        ahead: crate::texture::ahead::fresh(),
        flags,
        aliased_rt: None,
        _overflow_tiles: None,
    }
}

/// A physical-page aliased transient render target/depth/UAV texture
/// (`crate::alias_rt`): physical heap bytes are tracked in `alias_rt`, so
/// individual aliases are counted as 0 bytes in `HOST_TEXTURES[1]`.
pub(super) fn new_aliased_rt(
    texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    state: u32,
    footprint: crate::alias_rt::AliasFootprint,
    overflow: crate::alias_rt::OverflowLease,
) -> HostTexture {
    HOST_TEXTURES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: a live texture.
    let flags = unsafe { texture.GetDesc() }.Flags.0 as u32;
    HostTexture {
        texture,
        state: std::sync::atomic::AtomicU32::new(state),
        rgb9e5_cast: false,
        bytes: 0,
        filled: false,
        tiled: None,
        base: 0,
        serial: SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
        grown: Default::default(),
        holds: Default::default(),
        ahead: crate::texture::ahead::fresh(),
        flags,
        aliased_rt: Some(footprint),
        _overflow_tiles: Some(overflow),
    }
}

/// A texture made without memory of its own (`crate::tiles`): counted
/// as a host texture of no bytes.
pub(super) fn new_tiled(
    texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    state: u32,
    tiled: crate::tiles::Tiled,
) -> HostTexture {
    HOST_TEXTURES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: a live texture.
    let flags = unsafe { texture.GetDesc() }.Flags.0 as u32;
    HostTexture {
        texture,
        state: std::sync::atomic::AtomicU32::new(state),
        rgb9e5_cast: false,
        bytes: 0,
        filled: false,
        tiled: Some(tiled),
        base: 0,
        serial: SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
        grown: Default::default(),
        holds: Default::default(),
        ahead: crate::texture::ahead::fresh(),
        flags,
        aliased_rt: None,
        _overflow_tiles: None,
    }
}
}


impl OnDemand {
pub(crate) fn tiled(&self) -> Option<&crate::tiles::Tiled> {
    self.0.tiled.as_ref()
}

/// [`crate::tiles::Tiled::uploaded`]; `memory`: where the texture's
/// title memory starts (its slots are made again if the first level
/// they may show changed).
/// Held levels get tiles only while the card has room ([`room`]).
/// Returns whether a level is still without its tiles: the caller
/// records the upload again later.
pub(crate) fn uploaded(&self, held: u32, memory: u64) -> bool {
    let Some(tiled) = &self.0.tiled else {
        return false;
    };
    let (changed, waiting) = tiled.uploaded(&self.0.texture, held, room(crate::host::host().and_then(|h| h.video_memory())));
    if changed {
        crate::descriptor::host::levels_changed(memory);
    }
    if waiting {
        crate::tiles::STATS[9].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    waiting
}

/// [`crate::tiles::Tiled::card_wrote`]; `memory` as above.
pub(crate) fn card_wrote(&self, levels: u32, memory: u64) {
    if let Some(tiled) = &self.0.tiled
        && tiled.card_wrote(&self.0.texture, levels)
    {
        crate::descriptor::host::levels_changed(memory);
    }
}
}


impl Resource {
#[cfg(windows)]
pub(super) fn take_unmapped_host(&self, made: &mut Option<Made>) -> Option<Made> {
    let Backing::Address(address) = self.backing else { return None };
    let size = usize::try_from(layout_footprint(&self.desc, &texture_layout(&self.desc)?)?.size).ok()?;
    take_if_unmapped(address as usize, size, made)
}

pub(super) fn data(&self) -> *mut u8 {
    match self.backing {
        Backing::Committed(ref memory) => memory.ptr.as_ptr(),
        // SAFETY: placement checked the range lies inside the heap.
        Backing::Placed { heap, offset } => unsafe {
            (*heap.cast::<Heap>())
                .memory
                .ptr
                .as_ptr()
                .add(offset as usize)
        },
        Backing::Address(at) => at,
    }
}
}
