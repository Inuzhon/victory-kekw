
/// One subresource's detiling as a shader does it ([`Layout::detile_params`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetileParams {
    pub linear: bool,
    pub element_bytes: u32,
    /// The subresource in elements.
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// The array slice (0 for 3D).
    pub first: u32,
    /// Depth slices a slice of the layout holds (thick 3D: the block's
    /// depth; else 1).
    pub slab: u32,
    pub slice_size: u32,
    pub mip_offset: u32,
    /// The mip's padded width in elements.
    pub pitch: u32,
    pub block_w: u32,
    pub block_h: u32,
    pub block_log2: u32,
    pub tail_x: u32,
    pub tail_y: u32,
}

impl DetileParams {
    /// The tiled byte offset of element (`x`, `y`, `z`) of the subresource,
    /// by the arithmetic the shader does, with the tables of
    /// [`Layout::pattern_tables`].
    pub fn address(&self, tables: [&[u32]; 3], x: u32, y: u32, z: u32) -> u64 {
        let z = self.first + z;
        let (slice, inner) = (z / self.slab, z % self.slab);
        let base = u64::from(slice) * u64::from(self.slice_size) + u64::from(self.mip_offset);
        let n = u64::from(self.element_bytes);
        if self.linear {
            return base + (u64::from(y) * u64::from(self.pitch) + u64::from(x)) * n;
        }
        let (x, y) = (x + self.tail_x, y + self.tail_y);
        let row = (u64::from(y / self.block_h) * u64::from(self.pitch / self.block_w)) << self.block_log2;
        let column = u64::from(x / self.block_w) << self.block_log2;
        base + row
            + column
            + u64::from(tables[1][(y % self.block_h) as usize] | tables[2][inner as usize])
            + u64::from(tables[0][(x % self.block_w) as usize])
    }
}

/// [`copy_run`] of a length known when compiling.
#[inline(always)]
pub(crate) fn copy_fixed<const N: usize, const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    tiled: usize,
    linear: usize,
) {
    let (from, to) = if DETILE {
        (tiled, linear)
    } else {
        (linear, tiled)
    };
    let chunk: [u8; N] = src[from..from + N].try_into().unwrap();
    dst[to..to + N].copy_from_slice(&chunk);
}

pub(crate) fn copy_run<const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    tiled: usize,
    linear: usize,
    len: usize,
) {
    let (from, to) = if DETILE {
        (tiled, linear)
    } else {
        (linear, tiled)
    };
    dst[to..][..len].copy_from_slice(&src[from..][..len]);
}

/// A row of equal runs is contiguous in linear memory. Treat it as a
/// slice of arrays so only the tiled chunk needs a bounds check per copy.
/// Use the byte ranges for irregular runs and the last run of each row.
pub(crate) fn copy_runs<const N: usize, const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    runs: &[(usize, usize, usize)],
    tiled_row: usize,
    linear_row: usize,
) {
    if N == 0 {
        for &(tiled, linear, len) in runs {
            copy_run::<DETILE>(src, dst, tiled_row + tiled, linear_row + linear, len);
        }
    } else if DETILE {
        let tiled = src.as_chunks::<N>().0;
        let linear = dst[linear_row..][..runs.len() * N].as_chunks_mut::<N>().0;
        for (out, &(offset, ..)) in linear.iter_mut().zip(runs) {
            *out = tiled[(tiled_row + offset) / N];
        }
    } else {
        let tiled = dst.as_chunks_mut::<N>().0;
        let linear = src[linear_row..][..runs.len() * N].as_chunks::<N>().0;
        for (input, &(offset, ..)) in linear.iter().zip(runs) {
            tiled[(tiled_row + offset) / N] = *input;
        }
    }
}
