use super::*;

impl Layout {
pub fn new(desc: &Desc) -> Result<Layout, Error> {
    let d = *desc;
    let block_log2 = d.swizzle.block_log2().ok_or(Error::Invalid)?;
    let valid = (1..=MAX_EXTENT).contains(&d.width)
        && (1..=MAX_EXTENT).contains(&d.height)
        && (1..=MAX_EXTENT).contains(&d.depth)
        && (1..=MAX_MIPS).contains(&d.mips)
        && d.element_bytes.is_power_of_two()
        && d.element_bytes <= 16
        && matches!(d.block, 1 | 4)
        && d.samples.is_power_of_two()
        && d.samples <= 8
        && (d.samples == 1
            || (d.block == 1
                && d.dimension == Dimension::Tex2d
                && d.mips == 1
                && d.swizzle != Swizzle::LINEAR))
        && (d.dimension != Dimension::Tex1d || (d.height == 1 && d.block == 1))
        && (d.dimension != Dimension::Tex3d
            || matches!(d.swizzle.0, 0 | 5 | 9 | 17 | 21 | 24..=27));
    if !valid {
        return Err(Error::Invalid);
    }
    if block_log2 == 0 {
        Ok(Layout::linear(d))
    } else {
        Ok(Layout::tiled(d, block_log2))
    }
}

/// `HwlComputeSurfaceInfoLinear`: rows aligned to 256 bytes, mips packed
/// smallest first, a 3D texture's depth slices each hold the chain.
pub(crate) fn linear(d: Desc) -> Layout {
    let bpe = u64::from(d.element_bytes);
    let align = 256 / d.element_bytes;
    let three_d = d.dimension == Dimension::Tex3d;
    let mut mips = Vec::with_capacity(d.mips as usize);
    let mut offset = 0;
    for i in (0..d.mips).rev() {
        let h = padded_dim(d.height, i, d.block);
        let pitch = padded_dim(d.width, i, d.block).next_multiple_of(align);
        mips.push(Mip {
            width: dim(d.width, i, d.block),
            height: dim(d.height, i, d.block),
            depth: if three_d { dim(d.depth, i, 1) } else { 1 },
            pitch,
            rows: h,
            depth_pitch: if three_d { d.depth } else { 1 },
            offset,
            tail: None,
        });
        offset += u64::from(pitch) * u64::from(h) * bpe;
    }
    mips.reverse();
    Layout {
        desc: d,
        block: [align, 1, 1],
        thick: false,
        slices: d.depth,
        slice_size: offset,
        size: offset * u64::from(d.depth),
        alignment: 256,
        first_tail_mip: d.mips,
        mips,
        pattern: &EMPTY_PATTERN,
        xor: None,
    }
}

pub(crate) fn tiled(d: Desc, block_log2: u32) -> Layout {
    let element_log2 = d.element_bytes.trailing_zeros();
    let bpe = u64::from(d.element_bytes);
    let block_bytes = 1u64 << block_log2;
    let thick = d.dimension == Dimension::Tex3d && (d.swizzle.standard() || d.swizzle.display());
    let block = if thick {
        // ComputeThickBlockDimension
        let amp = (block_log2 - 10) / 3;
        let rest = (block_log2 - 10) % 3;
        let b = BLOCK_1K_3D[element_log2 as usize];
        [b[0] << amp, b[1] << (amp + rest / 2), b[2] << (amp + u32::from(rest != 0))]
    } else {
        // ComputeThinBlockDimension
        let samples_log2 = d.samples.trailing_zeros();
        let elements_log2 = block_log2 - element_log2 - samples_log2;
        let wide = samples_log2 & 1 == 0 || block_log2 & 1 != 0;
        let w = (elements_log2 + u32::from(wide)) / 2;
        [1 << w, 1 << (elements_log2 - w), 1]
    };
    let slices = d.depth.next_multiple_of(block[2]);
    let three_d = d.dimension == Dimension::Tex3d;
    // Mip depths placed by a thick layout (thin ones store depth as
    // slices).
    let mip_depth = |i: u32| if thick { padded_dim(d.depth, i, 1) } else { 1 };
    let depth_of = |i: u32| if three_d { dim(d.depth, i, 1) } else { 1 };
    let (width, height) = (|i| dim(d.width, i, d.block), |i| dim(d.height, i, d.block));
    let padded = |i| (padded_dim(d.width, i, d.block), padded_dim(d.height, i, d.block));
    let mut mips = Vec::with_capacity(d.mips as usize);
    let mut first_tail_mip = d.mips;
    let mut slice_size = 0u64;
    if d.mips == 1 {
        mips.push(Mip {
            width: width(0),
            height: height(0),
            depth: depth_of(0),
            pitch: width(0).next_multiple_of(block[0]),
            rows: height(0).next_multiple_of(block[1]),
            depth_pitch: if three_d { slices } else { 1 },
            offset: 0,
            tail: None,
        });
        slice_size = u64::from(mips[0].pitch)
            * u64::from(mips[0].rows)
            * bpe
            * u64::from(d.samples);
    } else {
        // GetMipTailDim: the largest mip the tail takes.
        let mut tail_max = block;
        if thick {
            match block_log2 % 3 {
                0 => tail_max[1] >>= 1,
                1 => tail_max[0] >>= 1,
                _ => tail_max[2] >>= 1,
            }
        } else {
            tail_max[0] >>= 1;
        }
        // GetMaxNumMipsInTail; 256-byte blocks have no tail
        // (`ComputeSurfaceInfoMicroTiled`).
        let effective = if thick {
            block_log2 - (block_log2 - 8) / 3
        } else {
            block_log2
        };
        let max_in_tail = match effective {
            8 => 0,
            9..=11 => 1 + (1 << (effective - 9)),
            _ => effective - 4,
        };
        // dsMipmapHtileFix: 8- and 16-bit depth enter the tail as 32-bit.
        let mut fixed = tail_max;
        if d.swizzle.z_order() && element_log2 <= 1 {
            let b = BLOCK_256_2D[element_log2 as usize];
            fixed[0] /= b[0] / BLOCK_256_2D[2][0];
            fixed[1] /= b[1] / BLOCK_256_2D[2][1];
        }
        let mut sizes = [0u64; MAX_MIPS as usize];
        for i in 0..d.mips {
            let (w, h) = padded(i);
            if w <= fixed[0] && h <= fixed[1] && d.mips - i <= max_in_tail {
                first_tail_mip = i;
                slice_size += block_bytes / u64::from(block[2]);
                break;
            }
            let pitch = w.next_multiple_of(block[0]);
            let rows = h.next_multiple_of(block[1]);
            let depth = mip_depth(i).next_multiple_of(block[2]);
            let one = u64::from(pitch) * u64::from(rows) * bpe;
            slice_size += one;
            sizes[i as usize] = one * u64::from(block[2]);
            mips.push(Mip {
                width: width(i),
                height: height(i),
                depth: depth_of(i),
                pitch,
                rows,
                depth_pitch: if three_d { depth } else { 1 },
                offset: 0,
                tail: None,
            });
        }
        // Standard mips from the smallest up, after the tail block.
        let mut offset = if first_tail_mip < d.mips {
            block_bytes
        } else {
            0
        };
        for i in (0..first_tail_mip as usize).rev() {
            mips[i].offset = offset;
            offset += sizes[i];
        }
        let micro = if thick {
            let b = BLOCK_256_3D[element_log2 as usize];
            [b[0], b[1]]
        } else {
            BLOCK_256_2D[element_log2 as usize]
        };
        let (mut pitch, mut rows) = (tail_max[0], tail_max[1]);
        for i in first_tail_mip..d.mips {
            let m = max_in_tail - 1 - (i - first_tail_mip);
            let offset = if m > 6 { 16 << m } else { m << 8 };
            // Address bits 8.. of the offset, odd ones x, even ones y.
            let bits = |from: u32| (0..6).map(|b| ((offset >> (from + 2 * b)) & 1) << b).sum();
            let (mut x, mut y): (u32, u32) = (bits(9), bits(8));
            if block_log2 & 1 != 0 {
                std::mem::swap(&mut x, &mut y);
                if element_log2 & 1 != 0 {
                    y = (y << 1) | (x & 1);
                    x >>= 1;
                }
            }
            mips.push(Mip {
                width: width(i),
                height: height(i),
                depth: depth_of(i),
                pitch,
                rows,
                depth_pitch: if thick {
                    mip_depth(i).next_multiple_of(BLOCK_256_3D[element_log2 as usize][2])
                } else {
                    1
                },
                offset: 0,
                tail: Some(Tail {
                    offset,
                    x: x * micro[0],
                    y: y * micro[1],
                }),
            });
            pitch = (pitch >> 1).max(micro[0]);
            rows = (rows >> 1).max(micro[1]);
        }
    }
    // Thick layouts store each depth slab's chain together.
    let slab = if thick { u64::from(block[2]) } else { 1 };
    let slice_size = slice_size * slab;
    let slices = slices / block[2];
    let addressable = !d.swizzle.xor() && d.samples == 1;
    let pattern = if addressable {
        let kind = if thick {
            2
        } else {
            usize::from(d.swizzle.display())
        };
        shared_pattern(kind, element_log2, block_log2)
    } else {
        &EMPTY_PATTERN
    };
    Layout {
        desc: d,
        block,
        thick,
        slices,
        slice_size,
        size: slice_size * u64::from(slices),
        alignment: block_bytes,
        first_tail_mip,
        mips,
        pattern,
        xor: None,
    }
}

/// Enables addressing for an XOR mode (`_X`, `_T`) with the console's
/// pipe configuration. The addresses are those of a texture whose
/// title memory starts on a block boundary (no pipe and bank XOR from
/// the address). Other layouts are left as they are.
pub fn configure_xor(&mut self, config: PipeConfig) {
    let d = &self.desc;
    if !d.swizzle.xor() || d.samples != 1 {
        return;
    }
    let Some(family) = xor_family(d.swizzle, self.thick) else {
        return;
    };
    let console = match config {
        PipeConfig::Pipes8Packers4 => 0,
        PipeConfig::Pipes32Packers8 => 1,
    };
    let element_log2 = d.element_bytes.trailing_zeros() as usize;
    self.xor = Some(&XOR_PATTERNS[console][family][element_log2]);
}

/// Whether [`Layout::offset`] and the copies work for this layout:
/// linear, the modes without pipe or bank XOR, and the XOR modes once
/// [`Layout::configure_xor`] has named the console; single-sampled.
///
/// `SW_4KB_R_X` stays unaddressed: GFX10 has no pattern for it.
///
/// shortcut: no addressing for MSAA; titles use it for render targets
/// and depth, which the host renders.
pub fn addressable(&self) -> bool {
    self.desc.swizzle == Swizzle::LINEAR || !self.pattern[0].is_empty() || self.xor.is_some()
}

/// The slice and the depth inside it for `z` (an array slice or a 3D
/// depth slice).
pub(crate) fn split(&self, z: u32) -> (u32, u32) {
    if self.thick {
        (z / self.block[2], z % self.block[2])
    } else {
        (z, 0)
    }
}

/// Byte offset of element (`x`, `y`) of mip `mip` in array slice or
/// depth slice `z`. Coordinates must lie inside the mip.
pub fn offset(&self, mip: u32, x: u32, y: u32, z: u32) -> Result<u64, Error> {
    let m = self.mips.get(mip as usize).ok_or(Error::Invalid)?;
    let depth = if self.desc.dimension == Dimension::Tex3d {
        m.depth
    } else {
        self.slices
    };
    let inside = x < m.width && y < m.height && z < depth;
    if !inside || !self.addressable() {
        return Err(if inside {
            Error::Unsupported
        } else {
            Error::Invalid
        });
    }
    if let Some(pattern) = self.xor {
        return Ok(self.xor_address(pattern, m, x, y, z));
    }
    let (slice, z) = self.split(z);
    let base = u64::from(slice) * self.slice_size + m.offset;
    if self.desc.swizzle == Swizzle::LINEAR {
        let row = u64::from(y) * u64::from(m.pitch) + u64::from(x);
        return Ok(base + row * u64::from(self.desc.element_bytes));
    }
    Ok(base + self.row(m, y, z) + self.column(m, x))
}

/// `ComputeSurfaceAddrFromCoordMacroTiled` for an XOR mode: the block's
/// place, then the pattern applied to the whole coordinates (shifted
/// into the tail for a tail mip), whose bits above the block still
/// pick the pipe.
pub(crate) fn xor_address(&self, pattern: &XorPattern, m: &Mip, x: u32, y: u32, z: u32) -> u64 {
    let [bw, bh, _] = self.block;
    let log2 = self.alignment.trailing_zeros();
    let (x, y) = (x + m.tail.map_or(0, |t| t.x), y + m.tail.map_or(0, |t| t.y));
    let (slice, _) = self.split(z);
    let blocks = u64::from(y / bh) * u64::from(m.pitch / bw) + u64::from(x / bw);
    u64::from(slice) * self.slice_size
        + m.offset
        + (blocks << log2)
        + xor_offset(pattern, log2, x, y, z)
}

/// The part of an address that depends on the row (and depth in a
/// thick block).
pub(crate) fn row(&self, m: &Mip, y: u32, z: u32) -> u64 {
    let [bw, bh, _] = self.block;
    let log2 = self.alignment.trailing_zeros();
    // In the tail the pattern of the shifted position gives the mip's
    // offset inside the tail block.
    let y = y + m.tail.map_or(0, |t| t.y);
    let blocks = u64::from(y / bh) * u64::from(m.pitch / bw);
    (blocks << log2) + u64::from(self.pattern[1][(y % bh) as usize] | self.pattern[2][z as usize])
}

/// The part of an address that depends on the column.
pub(crate) fn column(&self, m: &Mip, x: u32) -> u64 {
    let bw = self.block[0];
    let x = x + m.tail.map_or(0, |t| t.x);
    (u64::from(x / bw) << self.alignment.trailing_zeros())
        + u64::from(self.pattern[0][(x % bw) as usize])
}

/// What a shader needs to detile one subresource exactly as
/// [`Layout::detile`] does (`victory-gpu`'s card detiling,
/// `VICTORY_GPU_DETILE`): the same checks, and the numbers its address
/// arithmetic takes. The pattern tables it reads are
/// [`Layout::pattern_tables`]. `None` where `detile` would fail, and for
/// layouts whose offsets do not fit 32 bits (the shader's arithmetic).
pub fn detile_params(&self, mip: u32, slice: u32) -> Option<DetileParams> {
    let m = self.mips.get(mip as usize)?;
    let first = if self.desc.dimension == Dimension::Tex3d {
        if slice != 0 {
            return None;
        }
        0
    } else {
        slice
    };
    if first >= self.slices || !self.addressable() || self.size > u64::from(u32::MAX >> 1) {
        return None;
    }
    let linear = self.desc.swizzle == Swizzle::LINEAR;
    Some(DetileParams {
        linear,
        element_bytes: self.desc.element_bytes,
        width: m.width,
        height: m.height,
        depth: m.depth,
        first,
        slab: if self.thick { self.block[2] } else { 1 },
        slice_size: self.slice_size as u32,
        mip_offset: m.offset as u32,
        pitch: m.pitch,
        block_w: self.block[0],
        block_h: self.block[1],
        block_log2: self.alignment.trailing_zeros(),
        tail_x: m.tail.map_or(0, |t| t.x),
        tail_y: m.tail.map_or(0, |t| t.y),
    })
}

/// The byte offsets inside a block of each element coordinate along x,
/// y and z (block width, height and depth entries; empty for linear).
pub fn pattern_tables(&self) -> [&[u32]; 3] {
    [&self.pattern[0], &self.pattern[1], &self.pattern[2]]
}

/// The element whose bytes hold byte `offset` of the layout: (mip, x, y,
/// z), the inverse of [`Layout::offset`] (z is the array slice or the
/// depth slice). `None` outside the layout, in padding, or where the
/// layout is not [`Layout::addressable`].
///
/// The slice comes of the slice size and the mip of the mips' ranges;
/// in a block each address bit is one coordinate's (the modes without
/// XOR), so the position in the block splits into its x, y and z
/// patterns. Tail mips, which share one block, are searched. What is
/// found is checked against [`Layout::offset`].
pub fn coordinate(&self, offset: u64) -> Option<(u32, u32, u32, u32)> {
    if offset >= self.size || !self.addressable() {
        return None;
    }
    let bpe = u64::from(self.desc.element_bytes);
    let (slice, r) = ((offset / self.slice_size) as u32, offset % self.slice_size);
    let holds = |mip: u32, x: u32, y: u32, z: u32| {
        let at = self.offset(mip, x, y, z).ok()?;
        (at <= offset && offset < at + bpe).then_some((mip, x, y, z))
    };
    let [bw, bh, bd] = self.block;
    let z_of = |z_in: u32| if self.thick { slice * bd + z_in } else { slice };
    for (i, m) in self.mips.iter().enumerate() {
        if m.tail.is_some() {
            continue;
        }
        let i = i as u32;
        if self.desc.swizzle == Swizzle::LINEAR {
            let row = u64::from(m.pitch) * bpe;
            let bytes = row * u64::from(m.rows);
            if (m.offset..m.offset + bytes).contains(&r) {
                let at = r - m.offset;
                return holds(i, ((at % row) / bpe) as u32, (at / row) as u32, slice);
            }
            continue;
        }
        let per_row = u64::from(m.pitch / bw);
        let bytes = per_row * u64::from(m.rows / bh) * self.alignment;
        if !(m.offset..m.offset + bytes).contains(&r) {
            continue;
        }
        let at = r - m.offset;
        let block = at >> self.alignment.trailing_zeros();
        let within = (at & (self.alignment - 1)) as u32 & !(self.desc.element_bytes - 1);
        let x_base = (block % per_row) as u32 * bw;
        let y_base = (block / per_row) as u32 * bh;
        if let Some(pattern) = self.xor {
            let [x, y, z] = xor_coordinate(pattern, self.block, [x_base, y_base, z_of(0)], within)?;
            return holds(i, x, y, z);
        }
        let part = |axis: usize| -> Option<u32> {
            let mask = self.pattern[axis].iter().fold(0, |m, &v| m | v);
            let bits = within & mask;
            self.pattern[axis].iter().position(|&v| v == bits).map(|p| p as u32)
        };
        let (xi, yi, zi) = (part(0)?, part(1)?, part(2).unwrap_or(0));
        return holds(i, x_base + xi, y_base + yi, z_of(zi));
    }
    // The tail: one block at the start of the slice, its mips searched.
    if r >= self.alignment {
        return None;
    }
    let depth = if self.thick { bd } else { 1 };
    for i in self.first_tail_mip..self.mips.len() as u32 {
        let m = &self.mips[i as usize];
        for z_in in 0..depth.min(m.depth.max(1)) {
            for y in 0..m.height {
                for x in 0..m.width {
                    if let Some(found) = holds(i, x, y, z_of(z_in)) {
                        return Some(found);
                    }
                }
            }
        }
    }
    None
}
}
