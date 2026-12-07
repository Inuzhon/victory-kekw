use super::*;

/// Feature query 2: the highest of the requested feature levels we support.
#[repr(C)]
pub(crate) struct FeatureLevels {
    pub(crate) count: u32,
    pub(crate) requested: *const u32,
    pub(crate) highest: u32,
}

/// Feature query 0, what an RDNA 2 GPU reports. The console's layout has
/// one field more than PC's (index 11).
pub(crate) const OPTIONS: [u32; 16] = [
    1,  // double-precision shader operations
    1,  // output-merger logic operations
    2,  // minimum precision: 16-bit
    3,  // tiled resources tier
    3,  // resource binding tier
    1,  // stencil reference from pixel shaders
    1,  // typed UAV loads of more formats
    1,  // rasterizer-ordered views
    3,  // conservative rasterization tier
    40, // GPU address bits per resource
    0,  // 64 KiB standard swizzle
    0,  // console-only field
    0,  // cross-node sharing tier
    0,  // cross-adapter row-major textures
    1,  // viewport and render target index from any stage
    2,  // resource heap tier
];

pub(crate) extern "system" fn check_feature_support(
    _: This,
    feature: u32,
    data: *mut c_void,
    size: u32,
) -> HRESULT {
    const OPTIONS_QUERY: u32 = 0;
    const ARCHITECTURE: u32 = 1;
    const FEATURE_LEVELS: u32 = 2;
    const FORMAT_SUPPORT: u32 = 3;
    const MULTISAMPLE: u32 = 4;
    let expected = match feature {
        OPTIONS_QUERY => size_of_val(&OPTIONS),
        ARCHITECTURE => 16,
        FEATURE_LEVELS => size_of::<FeatureLevels>(),
        FORMAT_SUPPORT => 12,
        MULTISAMPLE => 16,
        _ => return more_features(feature, data, size),
    };
    if data.is_null() || size as usize != expected {
        return E_INVALIDARG;
    }
    match feature {
        OPTIONS_QUERY => {
            // SAFETY: checked size and non-null.
            unsafe { data.cast::<[u32; 16]>().write_unaligned(OPTIONS) };
            S_OK
        }
        ARCHITECTURE => {
            // SAFETY: checked size and non-null.
            let a = unsafe { &mut *data.cast::<[u32; 4]>() };
            if a[0] != 0 {
                return E_INVALIDARG; // one node only
            }
            // Not tile-based; unified, cache-coherent memory.
            a[1..].copy_from_slice(&[0, 1, 1]);
            S_OK
        }
        FORMAT_SUPPORT => {
            // SAFETY: checked size and non-null.
            let q = unsafe { &mut *data.cast::<[u32; 3]>() };
            let hr = format_support(q, host_format_support);
            log_format_query(q, hr);
            hr
        }
        MULTISAMPLE => {
            // SAFETY: checked size and non-null.
            let q = unsafe { &mut *data.cast::<[u32; 4]>() };
            // Format, sample count, flags in; one quality level out for the
            // counts the hardware has.
            q[3] = u32::from(matches!(q[1], 1 | 2 | 4 | 8));
            S_OK
        }
        _ => feature_levels(data),
    }
}

/// The queries past the first five, as the console answers them (the
/// console's layouts; values of the consoles' RDNA 2 GPUs, and what is
/// always so on Xbox). Each data block is 32-bit words: what the title
/// fills in is read, the rest written.
pub(crate) fn more_features(feature: u32, data: *mut c_void, size: u32) -> HRESULT {
    let words = |n: usize| -> Option<&mut [u32]> {
        // SAFETY: the title's `size` bytes at `data`, checked to be `n` words.
        (!data.is_null() && size as usize == n * 4).then(|| unsafe { std::slice::from_raw_parts_mut(data.cast::<u32>(), n) })
    };
    let answer = |n: usize, f: &dyn Fn(&mut [u32]) -> HRESULT| match words(n) {
        Some(w) => f(w),
        None => E_INVALIDARG,
    };
    let fixed = |values: &'static [u32]| {
        answer(values.len(), &|w| {
            w.copy_from_slice(values);
            S_OK
        })
    };
    match feature {
        // FORMAT_INFO: format in, plane count out (a byte; the word's other
        // three bytes are padding).
        5 => answer(2, &|w| match planes(w[0]) {
            Some(n) => {
                w[1] = n;
                S_OK
            }
            None => E_INVALIDARG,
        }),
        // GPU_VIRTUAL_ADDRESS_SUPPORT: bits per resource (as OPTIONS says)
        // and per process.
        6 => fixed(&[40, 44]),
        // SHADER_MODEL: the highest asked for, up to 6.7.
        7 => answer(1, &|w| {
            if w[0] < 0x51 {
                return E_INVALIDARG;
            }
            w[0] = w[0].min(0x67);
            S_OK
        }),
        // OPTIONS1: wave ops, 32 to 64 lanes, lanes in all (64 per compute
        // unit: 52 on Series X, 20 on Series S), expanded compute states,
        // 64-bit integers.
        8 => answer(6, &|w| {
            let units = match crate::console::current() {
                crate::console::Console::SeriesX => 52,
                crate::console::Console::SeriesS => 20,
            };
            w.copy_from_slice(&[1, 32, 64, units * 64, 1, 1]);
            S_OK
        }),
        // ROOT_SIGNATURE: the highest asked for, up to 1.1.
        12 => answer(1, &|w| {
            if w[0] == 0 {
                return E_INVALIDARG;
            }
            w[0] = w[0].min(2);
            S_OK
        }),
        // ARCHITECTURE1: one node; not tile-based, cache-coherent unified
        // memory, an isolated MMU.
        16 => answer(5, &|w| {
            if w[0] != 0 {
                return E_INVALIDARG;
            }
            w[1..].copy_from_slice(&[0, 1, 1, 1]);
            S_OK
        }),
        // OPTIONS2: depth bounds test, programmable sample positions tier 2.
        18 => fixed(&[1, 2]),
        // SHADER_CACHE: single pipelines and libraries.
        19 => fixed(&[0x1 | 0x2]),
        // COMMAND_QUEUE_PRIORITY: normal and high on every type, not global
        // realtime.
        20 => answer(3, &|w| {
            w[2] = u32::from(matches!(w[1], 0 | 100));
            S_OK
        }),
        // OPTIONS3: copy-queue timestamps, casting fully typed formats,
        // immediate buffer writes on direct, compute and copy lists, view
        // instancing tier 1, barycentrics.
        21 => fixed(&[1, 1, 0x1 | 0x4 | 0x8, 1, 1]),
        // EXISTING_HEAPS: not on the console.
        22 => fixed(&[0]),
        // OPTIONS4: 64 KiB-aligned MSAA textures, no shared resource tier,
        // native 16-bit shader operations.
        23 => fixed(&[1, 0, 1]),
        // OPTIONS5: SRV-only tiled resource tier 3, render passes tier 0,
        // ray tracing tier 1.1.
        27 => fixed(&[1, 0, 11]),
        // OPTIONS6, as the console has it: no additional shading
        // rates, per-primitive rates with viewport indexing, variable rate
        // shading tier 2, 8x8 shading rate tiles, no background processing.
        30 => fixed(&[0, 1, 2, 8, 0]),
        // OPTIONS7: mesh shaders tier 1, sampler feedback tier 1.0.
        32 => fixed(&[10, 100]),
        _ => {
            tracing::warn!(feature, size, "device feature query not implemented");
            E_NOTIMPL
        }
    }
}

/// `E_FAIL`: what D3D12 answers a format query for a format the device does
/// not support, with both support words zero.
pub(crate) const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;

/// What the host device answers for a format: `None` without a host
/// device, `Some(None)` for a format it does not support.
pub(crate) type HostFormatSupport = fn(u32) -> Option<Option<(u32, u32)>>;

/// Formats the console has that PC's DXGI has not, or has as another
/// format (191 is PC's A4B4G4R4_UNORM): R10G10B10_7E3_A2_FLOAT,
/// R10G10B10_6E4_A2_FLOAT, R10G10B10_SNORM_A2_UNORM, R4G4_UNORM,
/// R24G8_UNORM. The host cannot be asked about them. (The 16-bit depth
/// with stencil ones are asked as their 24-bit stand-ins.)
pub(crate) const CONSOLE_ONLY_FORMATS: [u32; 5] = [116, 117, 189, 190, 191];

/// `D3D12_FEATURE_DATA_FORMAT_SUPPORT` (format in, `Support1`, `Support2`
/// out), from the host device. A format the host does not support fails
/// as D3D12 does. Where the host renders to a stand-in for the format
/// (`resource::target_format`), the stand-in's render target and unordered
/// access uses count too: those are what we give the title. Without a
/// host device, and for formats the host cannot be asked about, every use
/// is claimed, as before (shortcut: which uses the console's GPU has
/// for each format is not known).
pub(crate) fn format_support(q: &mut [u32; 3], host: HostFormatSupport) -> HRESULT {
    let format = q[0];
    let claim_all = |q: &mut [u32; 3]| {
        q[1] = 0x7fff_ffff;
        q[2] = 0xffff;
        S_OK
    };
    if CONSOLE_ONLY_FORMATS.contains(&format) {
        return claim_all(q);
    }
    let Some(found) = host(resource::pc_format(format)) else {
        return claim_all(q);
    };
    let Some((mut one, mut two)) = found else {
        q[1] = 0;
        q[2] = 0;
        return E_FAIL;
    };
    let stand_in = resource::target_format(format);
    if stand_in != format
        && let Some(Some((s1, s2))) = host(stand_in)
    {
        // RENDER_TARGET, BLENDABLE, MULTISAMPLE_RESOLVE and _RENDERTARGET,
        // TYPED_UNORDERED_ACCESS_VIEW; UAV typed load and store.
        one |= s1 & (0x4000 | 0x8000 | 0x4_0000 | 0x20_0000 | 0x200_0000);
        two |= s2 & (0x40 | 0x80);
    }
    q[1] = one;
    q[2] = two;
    S_OK
}

#[cfg(windows)]
pub(crate) fn host_format_support(format: u32) -> Option<Option<(u32, u32)>> {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_FEATURE_DATA_FORMAT_SUPPORT, D3D12_FEATURE_FORMAT_SUPPORT,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
    let host = crate::host::host()?;
    let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
        Format: DXGI_FORMAT(format as i32),
        ..Default::default()
    };
    // SAFETY: a plain query into our own structure.
    let asked = unsafe {
        host.device.CheckFeatureSupport(
            D3D12_FEATURE_FORMAT_SUPPORT,
            (&raw mut support).cast(),
            size_of_val(&support) as u32,
        )
    };
    let words = (support.Support1.0 as u32, support.Support2.0 as u32);
    Some(asked.ok().map(|()| words))
}

#[cfg(not(windows))]
pub(crate) fn host_format_support(_: u32) -> Option<Option<(u32, u32)>> {
    None
}

/// Each format the title asks about, once (the first 64), with the answer.
pub(crate) fn log_format_query(q: &[u32; 3], hr: HRESULT) {
    static SEEN: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < 64 && !seen.contains(&q[0]) {
        seen.push(q[0]);
        tracing::info!(
            format = q[0],
            support1 = format_args!("{:#x}", q[1]),
            support2 = format_args!("{:#x}", q[2]),
            hr = format_args!("{:#x}", hr),
            "format support asked"
        );
    }
}

/// `D3D12_FEATURE_DATA_FORMAT_INFO`'s plane count: two for depth with
/// stencil and the two-plane video formats, one for any other format.
pub(crate) fn planes(format: u32) -> Option<u32> {
    match format {
        0 => None,
        // R32G8X24_TYPELESS, D32_FLOAT_S8X24_UINT, R32_FLOAT_X8X24_TYPELESS,
        // X32_TYPELESS_G8X24_UINT, R24G8_TYPELESS, D24_UNORM_S8_UINT,
        // R24_UNORM_X8_TYPELESS, X24_TYPELESS_G8_UINT; NV12, P010, P016,
        // 420_OPAQUE, NV11, P208.
        19..=22 | 44..=47 | 103..=106 | 110 | 130 => Some(2),
        f if f < 0x1_0000 => Some(1),
        _ => None,
    }
}

pub(crate) fn feature_levels(data: *mut c_void) -> HRESULT {
    // SAFETY: the caller checked size and non-null.
    let query = unsafe { &mut *data.cast::<FeatureLevels>() };
    if query.requested.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes `count` levels.
    let requested = unsafe { std::slice::from_raw_parts(query.requested, query.count as usize) };
    match requested
        .iter()
        .copied()
        .filter(|&l| l <= HIGHEST_FEATURE_LEVEL)
        .max()
    {
        Some(level) => {
            query.highest = level;
            S_OK
        }
        None => UNSUPPORTED,
    }
}
