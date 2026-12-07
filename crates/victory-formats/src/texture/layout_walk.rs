use super::*;

impl Layout {
/// Depth slices a subresource of mip `mip` covers: the mip's depth for
/// 3D textures, else 1 (one array slice).
pub fn subresource_depth(&self, mip: u32) -> u32 {
    self.mips.get(mip as usize).map_or(0, |m| m.depth)
}

/// The bytes from the texture's start that mip `first` and the smaller
/// ones take: the smaller a mip, the nearer the start it lies, so a
/// title that streams textures has memory for the smaller mips only and
/// another texture right behind them. All of the layout where slices
/// follow each other (each holds its whole chain).
pub fn bytes_from(&self, first: u32) -> u64 {
    let whole = first == 0
        || self.slices != 1
        || self.thick
        || self.desc.dimension == Dimension::Tex3d
        || self.desc.samples != 1
        || first >= self.desc.mips;
    if whole {
        return self.size;
    }
    self.mips[first as usize..]
        .iter()
        .map(|m| match m.tail {
            Some(_) => self.alignment,
            None => m.offset + u64::from(m.pitch) * u64::from(m.rows) * u64::from(self.desc.element_bytes),
        })
        .max()
        .unwrap_or(self.size)
        .min(self.size)
}

/// Copies one subresource out of tiled memory (the whole texture,
/// [`Layout::size`] bytes, or the [`Layout::bytes_from`] of the mip)
/// into linear rows: mip `mip` of array slice
/// `slice` (3D: every depth slice of the mip, `slice` 0). Rows are
/// `row_pitch` bytes apart, depth slices `depth_pitch`.
pub fn detile(
    &self,
    tiled: &[u8],
    mip: u32,
    slice: u32,
    linear: &mut [u8],
    row_pitch: usize,
    depth_pitch: usize,
) -> Result<(), Error> {
    self.walk::<true>(tiled, linear, mip, slice, row_pitch, depth_pitch)
}

/// The reverse of [`Layout::detile`]: linear rows into tiled memory.
pub fn tile(
    &self,
    tiled: &mut [u8],
    mip: u32,
    slice: u32,
    linear: &[u8],
    row_pitch: usize,
    depth_pitch: usize,
) -> Result<(), Error> {
    self.walk::<false>(linear, tiled, mip, slice, row_pitch, depth_pitch)
}

/// Copies contiguous runs in one direction between the two layouts.
#[allow(clippy::too_many_arguments)]
pub(crate) fn walk<const DETILE: bool>(
    &self,
    src: &[u8],
    dst: &mut [u8],
    mip: u32,
    slice: u32,
    row_pitch: usize,
    depth_pitch: usize,
) -> Result<(), Error> {
    let m = self.mips.get(mip as usize).ok_or(Error::Invalid)?;
    let depth = m.depth;
    let first = if self.desc.dimension == Dimension::Tex3d {
        if slice != 0 {
            return Err(Error::Invalid);
        }
        0
    } else {
        slice
    };
    if first >= self.slices {
        return Err(Error::Invalid);
    }
    if !self.addressable() {
        return Err(Error::Unsupported);
    }
    let n = self.desc.element_bytes as usize;
    let bytes = m.width as usize * n;
    let slice_bytes = (m.height as usize - 1)
        .checked_mul(row_pitch)
        .and_then(|offset| offset.checked_add(bytes))
        .ok_or(Error::TooSmall)?;

    // Multiple depth slices must not overwrite each other.
    if depth > 1 && depth_pitch < slice_bytes {
        return Err(Error::TooSmall);
    }

    let need = (depth as usize - 1)
        .checked_mul(depth_pitch)
        .and_then(|offset| offset.checked_add(slice_bytes))
        .ok_or(Error::TooSmall)?;
    let (tiled_len, linear_len) = if DETILE {
        (src.len(), dst.len())
    } else {
        (dst.len(), src.len())
    };
    let tiled_need = if DETILE { self.bytes_from(mip) } else { self.size };
    if tiled_len < tiled_need as usize || linear_len < need || row_pitch < bytes {
        return Err(Error::TooSmall);
    }
    if let Some(pattern) = self.xor {
        self.walk_xor::<DETILE>(pattern, src, dst, m, first, row_pitch, depth_pitch);
        return Ok(());
    }
    let linear = self.desc.swizzle == Swizzle::LINEAR;
    // The row and depth contribute one common base to every column, so
    // the same contiguous runs repeat on every row, including mip tails.
    let mut runs = Vec::new();
    if !linear {
        let mut first_linear = 0;
        let mut first_tiled = self.column(m, 0) as usize;
        for x in 1..m.width {
            let offset = self.column(m, x) as usize;
            let at = x as usize * n;
            if offset != first_tiled + (at - first_linear) {
                runs.push((first_tiled, first_linear, at - first_linear));
                first_tiled = offset;
                first_linear = at;
            }
        }
        runs.push((first_tiled, first_linear, bytes - first_linear));
    }
    // A mip can end partway through the last run. Check the other runs
    // once so each row can copy them as fixed-size chunks.
    let (body, last) = runs.split_at(runs.len().saturating_sub(1));
    let chunk_size = body.first().map(|run| run.2).filter(|&size| {
        body.iter()
            .all(|&(offset, _, len)| len == size && offset.is_multiple_of(size))
    });
    for z in 0..depth {
        let (s, inner) = self.split(first + z);
        let base = u64::from(s) * self.slice_size + m.offset;
        for y in 0..m.height {
            let linear_row = z as usize * depth_pitch + y as usize * row_pitch;
            if linear {
                let tiled_row = base + u64::from(y) * u64::from(m.pitch) * n as u64;
                copy_run::<DETILE>(src, dst, tiled_row as usize, linear_row, bytes);
            } else {
                let tiled_row = (base + self.row(m, y, inner)) as usize;
                match chunk_size {
                    Some(8) if tiled_row.is_multiple_of(8) => {
                        copy_runs::<8, DETILE>(src, dst, body, tiled_row, linear_row)
                    }
                    Some(16) if tiled_row.is_multiple_of(16) => {
                        copy_runs::<16, DETILE>(src, dst, body, tiled_row, linear_row)
                    }
                    Some(32) if tiled_row.is_multiple_of(32) => {
                        copy_runs::<32, DETILE>(src, dst, body, tiled_row, linear_row)
                    }
                    _ => copy_runs::<0, DETILE>(src, dst, body, tiled_row, linear_row),
                }
                copy_runs::<0, DETILE>(src, dst, last, tiled_row, linear_row);
            }
        }
    }
    Ok(())
}

/// [`Layout::walk`] for an XOR mode: runs of elements whose x bits land
/// on consecutive address bits, the rest one element at a time.
#[allow(clippy::too_many_arguments)]
pub(crate) fn walk_xor<const DETILE: bool>(
    &self,
    pattern: &XorPattern,
    src: &[u8],
    dst: &mut [u8],
    m: &Mip,
    first: u32,
    row_pitch: usize,
    depth_pitch: usize,
) {
    let n = self.desc.element_bytes as usize;
    let element_log2 = n.trailing_zeros();
    let bits = self.alignment.trailing_zeros() as usize;
    // x bit i is plain when it alone gives address bit element_log2 + i
    // and appears in no other address bit.
    let plain = |i: u32| {
        let at = (element_log2 + i) as usize;
        at < bits
            && pattern[..bits].iter().enumerate().all(|(b, &[px, py, pz])| {
                let mine = (px >> i) & 1 != 0;
                if b == at {
                    mine && px == 1 << i && py == 0 && pz == 0
                } else {
                    !mine
                }
            })
    };
    let run = 1u32 << (0..16).take_while(|&i| plain(i)).count();
    let (tail_x, tail_y) = m.tail.map_or((0, 0), |t| (t.x, t.y));
    // An address bit is the parity of masked x, y and z bits, so the
    // offset is the XOR of one part per axis (`xor_offset`): y's once a
    // row, z's once a slice, x's from two 256-entry tables.
    let axis = XorAxes::new(pattern, bits as u32);
    let [bw, bh, _] = self.block;
    let log2 = bits as u32;
    let columns = u64::from(m.pitch / bw);
    // Block widths and runs are powers of two: shifts and masks, not
    // divisions, in the loop.
    debug_assert!(bw.is_power_of_two() && run.is_power_of_two());
    let bw_log2 = bw.trailing_zeros();
    for z in 0..m.depth {
        let (slice, _) = self.split(first + z);
        let slice_base = u64::from(slice) * self.slice_size + m.offset;
        let oz = axis.part(2, first + z);
        for y in 0..m.height {
            let linear_row = z as usize * depth_pitch + y as usize * row_pitch;
            let ty = y + tail_y;
            let row_base = slice_base + ((u64::from(ty / bh) * columns) << log2);
            let oyz = axis.part(1, ty) ^ oz;
            let mut x = 0;
            while x < m.width {
                let len = if (x + tail_x) & (run - 1) == 0 && x + run <= m.width {
                    run
                } else {
                    1
                };
                let tx = x + tail_x;
                let tiled = row_base + (u64::from(tx >> bw_log2) << log2) + (axis.x(tx) ^ oyz);
                let at = linear_row + x as usize * n;
                let bytes = len as usize * n;
                // Nearly every run of these modes is 16 bytes: a fixed
                // copy instead of a call sized at run time.
                if bytes == 16 {
                    copy_fixed::<16, DETILE>(src, dst, tiled as usize, at);
                } else {
                    copy_run::<DETILE>(src, dst, tiled as usize, at, bytes);
                }
                x += len;
            }
        }
    }
}
}
