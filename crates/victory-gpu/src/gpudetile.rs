//! Texture detiling on the card (`VICTORY_GPU_DETILE`).
//!
//! Without it a title texture's memory is detiled on the PC into its
//! staging buffer (`crate::texture`, `Staging::detile`): every changed
//! texture is walked element run by element run on the submitting thread
//! and on the threads that detile ahead. With it the staging buffer holds
//! the texture's memory as the title laid it out (one plain copy on the
//! PC), and a shader detiles it on the card into a buffer laid out as the
//! host texture's subresources, from which the list copies as before.
//!
//! What the PC still does per texture: asks the write watch and guards,
//! reads and hashes the memory (change detection is as it was), and copies
//! it into the staging buffer whole. What moves to the card: the address
//! arithmetic of [`victory_formats::texture::Layout::detile`], element by
//! element, for every mode that function handles (linear and the modes
//! without pipe or bank XOR, thin and thick); the shader takes the
//! layout's pattern tables, so no mode has code of its own.
//!
//! Where it runs: in the list's prelude (`HostList::prelude`), the list
//! that runs just before the list at submission, so nothing the title's
//! list has bound is disturbed. It reads the staging buffer as the card
//! finds it when the prelude runs, which is what the PC wrote by then:
//! the same moment the copy of the CPU path read it.
//!
//! Exact: the shader moves the same bytes to the same places (a unit test
//! compares it with the CPU detile byte for byte on the software adapter);
//! levels on demand that are not the title's are zeros, by a mask the PC
//! writes beside the bytes at each detiling.

use std::sync::OnceLock;

use victory_formats::texture::Layout;
use windows::Win32::Graphics::Direct3D12::*;

/// `VICTORY_GPU_DETILE`: 0 (unset) off; 1 on; `alt` twenty seconds with,
/// twenty without, in turn, each change said in the log. Asked when a
/// texture's staging is made: a texture keeps the way it was made with.
pub(crate) fn on() -> bool {
    /// 0 off, 1 on, 2 in turn.
    static MODE: OnceLock<u8> = OnceLock::new();
    match *MODE.get_or_init(|| match std::env::var("VICTORY_GPU_DETILE").as_deref() {
        Ok("1") => 1,
        Ok("alt") => 2,
        _ => 0,
    }) {
        0 => false,
        1 => true,
        _ => {
            static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
            let on = (EPOCH.get_or_init(std::time::Instant::now).elapsed().as_secs() / 20) % 2 == 1;
            static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);
            if LAST.swap(u8::from(on), std::sync::atomic::Ordering::Relaxed) != u8::from(on) {
                tracing::info!(
                    "title textures made from now on are detiled {} (VICTORY_GPU_DETILE=alt)",
                    if on { "ON THE CARD" } else { "on the PC, as usual" }
                );
            }
            on
        }
    }
}

/// The root constants of one dispatch (see [`SOURCE`]'s cbuffer).
pub(crate) const CONSTANTS: usize = 22;

/// The shader. One thread writes a whole element of 4, 8 or 16 bytes,
/// or packs the 4 or 2 smaller elements that fit in one word.
/// Root SRV: the staging buffer
/// (the tiled bytes, then the mask of held levels, then the pattern
/// tables); root UAV: the linear buffer.
pub(crate) const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=22, b0), SRV(t0), UAV(u0)"
cbuffer P : register(b0) {
    uint flags;       // bit 0: linear
    uint n;           // element bytes: 1, 2, 4, 8, 16
    uint width;       // elements
    uint height;
    uint depth;
    uint first;       // the array slice
    uint slab;        // depth slices a slice of the layout holds
    uint slice_size;
    uint mip_offset;
    uint pitch;       // the mip's padded width in elements
    uint bw;
    uint bh;
    uint log2;        // log2 of the block's bytes
    uint tx;          // the mip's place in the tail block
    uint ty;
    uint tables;      // byte offset of the x table (y, then z, follow)
    uint dst;         // byte offset of the subresource in the linear buffer
    uint row_pitch;
    uint depth_pitch;
    uint columns;     // threads that write a row
    uint mask_at;     // byte offset of the held levels' mask
    uint mip;
};
ByteAddressBuffer src : register(t0);
RWByteAddressBuffer out_buf : register(u0);

uint element(uint x, uint y, uint z) {
    uint s = (first + z) / slab;
    uint inner = (first + z) % slab;
    uint base = s * slice_size + mip_offset;
    if ((flags & 1u) != 0u) {
        return base + (y * pitch + x) * n;
    }
    x += tx;
    y += ty;
    uint row = ((y / bh) * (pitch / bw)) << log2;
    uint col = (x / bw) << log2;
    uint py = src.Load(tables + 4u * (bw + (y % bh)));
    uint pz = src.Load(tables + 4u * (bw + bh + inner));
    uint px = src.Load(tables + 4u * (x % bw));
    return base + row + col + (py | pz) + px;
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= columns || id.y >= height || id.z >= depth) return;
    uint at = dst + id.z * depth_pitch + id.y * row_pitch + id.x * max(n, 4u);
    uint held = src.Load(mask_at);
    bool present = mip >= 32u || ((held >> mip) & 1u) != 0u;
    // Wide elements are contiguous. Work out their tiled address once.
    if (n == 16u) {
        uint4 v = 0u;
        if (present) v = src.Load4(element(id.x, id.y, id.z));
        out_buf.Store4(at, v);
        return;
    }
    if (n == 8u) {
        uint2 v = 0u;
        if (present) v = src.Load2(element(id.x, id.y, id.z));
        out_buf.Store2(at, v);
        return;
    }
    uint v = 0u;
    if (present) {
        if (n == 4u) {
            v = src.Load(element(id.x, id.y, id.z));
        } else {
            uint per = n == 1u ? 4u : 2u;
            uint keep = n == 1u ? 0xffu : 0xffffu;
            [unroll]
            for (uint k = 0u; k < 4u; k++) {
                uint x = id.x * per + k;
                if (k < per && x < width) {
                    uint a = element(x, id.y, id.z);
                    uint w = src.Load(a & ~3u);
                    v |= ((w >> ((a & 3u) * 8u)) & keep) << (k * n * 8u);
                }
            }
        }
    }
    out_buf.Store(at, v);
}
"#;

/// The shader's root signature and pipeline.
pub(crate) struct Detiler {
    pub(crate) root: ID3D12RootSignature,
    pub(crate) pso: ID3D12PipelineState,
}

// SAFETY: immutable D3D12 objects, which are free-threaded.
unsafe impl Send for Detiler {}
// SAFETY: as above.
unsafe impl Sync for Detiler {}

/// Compiles [`SOURCE`] (`cs_5_1`, the root signature inside it) on `device`.
pub(crate) fn make(device: &ID3D12Device) -> windows::core::Result<Detiler> {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; the out
    // pointers are ours.
    let compiled = unsafe {
        D3DCompile(
            SOURCE.as_ptr().cast(),
            SOURCE.len(),
            windows::core::s!("texture detile"),
            None,
            None,
            windows::core::s!("main"),
            windows::core::s!("cs_5_1"),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = compiled {
        if let Some(errors) = errors {
            // SAFETY: the blob's own bytes.
            let text = unsafe { std::slice::from_raw_parts(errors.GetBufferPointer().cast::<u8>(), errors.GetBufferSize()) };
            tracing::warn!("the texture detile shader: {}", String::from_utf8_lossy(text));
        }
        return Err(e);
    }
    let code = code.ok_or_else(windows::core::Error::empty)?;
    // SAFETY: the blob's own bytes; the root signature is inside the shader.
    unsafe {
        let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
        let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
        let pso: ID3D12PipelineState = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: bytes.as_ptr().cast(),
                BytecodeLength: bytes.len(),
            },
            ..Default::default()
        })?;
        Ok(Detiler { root, pso })
    }
}

/// The host's detiler, made at the first ask; `None` (said once) if the
/// shader could not be made: textures are then detiled on the PC.
pub(crate) fn detiler() -> Option<&'static Detiler> {
    static MADE: OnceLock<Option<Detiler>> = OnceLock::new();
    MADE.get_or_init(|| {
        let host = crate::host::host()?;
        match make(&host.device) {
            Ok(d) => {
                tracing::info!("title textures are detiled on the card (VICTORY_GPU_DETILE)");
                Some(d)
            }
            Err(e) => {
                tracing::warn!(error = %e, "VICTORY_GPU_DETILE: the detile shader could not be made; textures are detiled on the PC");
                None
            }
        }
    })
    .as_ref()
}

/// Where things lie in a texture's staging buffer on the card's way: the
/// tiled bytes at 0, the held levels' mask, the pattern tables, and the
/// buffer's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Raw {
    pub(crate) mask_at: u64,
    pub(crate) tables_at: u64,
    pub(crate) bytes: u64,
}

pub(crate) fn raw_layout(layout: &Layout) -> Raw {
    let mask_at = layout.size.next_multiple_of(16);
    let tables_at = mask_at + 16;
    let words: usize = layout.pattern_tables().iter().map(|t| t.len()).sum();
    Raw {
        mask_at,
        tables_at,
        bytes: tables_at + 4 * words as u64,
    }
}

/// Writes the pattern tables of `layout` and an all-held mask into the
/// staging buffer's mapping `data` ([`raw_layout`]'s places).
///
/// # Safety
/// `data` is the mapping of a buffer of at least `raw.bytes` bytes that
/// nothing else writes now.
pub(crate) unsafe fn write_tables(layout: &Layout, raw: &Raw, data: *mut u8) {
    let mut at = raw.tables_at as usize;
    // SAFETY: inside the buffer, by the caller's word.
    unsafe {
        write_mask(raw, data, u32::MAX);
        for table in layout.pattern_tables() {
            for &v in table {
                data.add(at).cast::<u32>().write_unaligned(v);
                at += 4;
            }
        }
    }
}

/// Writes the held levels' mask (a bit a level; levels past 31 are held).
///
/// # Safety
/// As [`write_tables`].
pub(crate) unsafe fn write_mask(raw: &Raw, data: *mut u8, held: u32) {
    // SAFETY: inside the buffer, by the caller's word.
    unsafe { data.add(raw.mask_at as usize).cast::<u32>().write_unaligned(held) };
}

/// One subresource's dispatch: its constants and its groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Job {
    pub(crate) constants: [u32; CONSTANTS],
    pub(crate) groups: [u32; 3],
}

/// The dispatches that detile every subresource of `layout` into a buffer
/// laid out as `footprints` (and `rows`), subresource `i` being mip
/// `i % mips` of slice `i / mips`; `None` if one cannot be detiled this
/// way (the texture is then detiled on the PC).
pub(crate) fn jobs(
    layout: &Layout,
    footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
    rows: &[u32],
    mips: u32,
    raw: &Raw,
) -> Option<Vec<Job>> {
    let tables_at = u32::try_from(raw.tables_at).ok()?;
    let mask_at = u32::try_from(raw.mask_at).ok()?;
    let mut out = Vec::with_capacity(footprints.len());
    for (i, (footprint, &row_count)) in footprints.iter().zip(rows).enumerate() {
        let (mip, slice) = (i as u32 % mips, i as u32 / mips);
        let p = layout.detile_params(mip, slice)?;
        let f = footprint.Footprint;
        let bytes = u64::from(p.width) * u64::from(p.element_bytes);
        let depth_pitch = u64::from(f.RowPitch) * u64::from(row_count);
        let end = footprint.Offset + depth_pitch * u64::from(f.Depth);
        if bytes > u64::from(f.RowPitch)
            || p.height > row_count
            || p.depth > f.Depth
            || end > u64::from(u32::MAX)
            || p.height > 65535
            || p.depth > 65535
        {
            return None;
        }
        let columns = if p.element_bytes >= 4 { p.width } else { bytes.div_ceil(4) as u32 };
        out.push(Job {
            constants: [
                u32::from(p.linear),
                p.element_bytes,
                p.width,
                p.height,
                p.depth,
                p.first,
                p.slab,
                p.slice_size,
                p.mip_offset,
                p.pitch,
                p.block_w,
                p.block_h,
                p.block_log2,
                p.tail_x,
                p.tail_y,
                tables_at,
                footprint.Offset as u32,
                f.RowPitch,
                depth_pitch as u32,
                columns,
                mask_at,
                mip,
            ],
            groups: [columns.div_ceil(64), p.height, p.depth],
        });
    }
    Some(out)
}

/// Records the detiling of `raw` (a staging buffer on the card's way, in
/// an upload heap) into `linear` (a buffer shaders may write, in the
/// common state): `linear` goes to unordered access, the dispatches run,
/// and it goes back to the common state, from which the copies into the
/// texture take it (a buffer is promoted to the copy source state by the
/// copy itself). Leaves the list's compute root signature and pipeline
/// set to the detiler's.
pub(crate) fn record(list: &ID3D12GraphicsCommandList, d: &Detiler, raw: &ID3D12Resource, linear: &ID3D12Resource, jobs: &[Job]) {
    use crate::host::transition;
    // SAFETY: an open list; live buffers the caller keeps until the list
    // has run; the detiler's own root signature.
    unsafe {
        crate::barstat::rb(list, &[transition(linear, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
        list.SetComputeRootSignature(&d.root);
        list.SetPipelineState(&d.pso);
        list.SetComputeRootShaderResourceView(1, raw.GetGPUVirtualAddress());
        list.SetComputeRootUnorderedAccessView(2, linear.GetGPUVirtualAddress());
        for job in jobs {
            list.SetComputeRoot32BitConstants(0, CONSTANTS as u32, job.constants.as_ptr().cast(), 0);
            list.Dispatch(job.groups[0], job.groups[1], job.groups[2]);
        }
        crate::barstat::rb(list, &[transition(linear, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON)]);
    }
}

/// Since the last frame-rate line: textures detiled on the card, their
/// dispatches, the bytes the PC copied into staging buffers whole for
/// them, and the microseconds that copying took; textures whose staging
/// was made for the card's way, and those that could not take it.
pub(crate) static STATS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

#[cfg(test)]
mod tests;
