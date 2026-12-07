use super::*;

pub(crate) fn stream_pipeline<S>(
    device: &ID3D12Device,
    stream: &mut S,
    name: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::Interface;
    let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: size_of::<S>(),
        pPipelineStateSubobjectStream: std::ptr::from_mut(stream).cast(),
    };
    let device = device.cast::<ID3D12Device2>()?;
    super::super::library::pipeline(
        name,
        // SAFETY: the stream holds whole subobjects pointing at live data.
        |library, name| unsafe { library.LoadPipeline(name, &desc) },
        // SAFETY: as above.
        || unsafe { device.CreatePipelineState(&desc) },
    )
}

/// A graphics pipeline enabling the depth bounds test: `D3D12_GRAPHICS_PIPELINE_STATE_DESC`
/// has no field for `DepthBoundsTestEnable`, so it is created and loaded as a
/// pipeline-state stream with `DEPTH_STENCIL1`.
pub(crate) fn graphics_depth_bounds_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    depth: D3D12_DEPTH_STENCIL_DESC1,
    name: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::Interface;
    #[repr(C)]
    struct Stream {
        root: Sub<*mut std::ffi::c_void>,
        vs: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D3D12_DEPTH_STENCIL_DESC1>,
        input: Sub<D3D12_INPUT_LAYOUT_DESC>,
        strip_cut: Sub<D3D12_INDEX_BUFFER_STRIP_CUT_VALUE>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
    }
    #[repr(C)]
    struct StreamGs {
        base: Stream,
        gs: Sub<D3D12_SHADER_BYTECODE>,
    }
    let targets = D3D12_RT_FORMAT_ARRAY {
        RTFormats: d.RTVFormats,
        NumRenderTargets: d.NumRenderTargets,
    };
    let base = Stream {
        root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
        vs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, d.VS),
        ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, d.PS),
        blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, d.BlendState),
        mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, d.SampleMask),
        raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, d.RasterizerState),
        depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, depth),
        input: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT, d.InputLayout),
        strip_cut: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE, d.IBStripCutValue),
        topology: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY, d.PrimitiveTopologyType),
        targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
        dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, d.DSVFormat),
        samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, d.SampleDesc),
    };
    if d.GS.pShaderBytecode.is_null() {
        let mut stream = base;
        stream_pipeline(device, &mut stream, name)
    } else {
        let mut stream = StreamGs {
            base,
            gs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS, d.GS),
        };
        stream_pipeline(device, &mut stream, name)
    }
}

/// A mesh pipeline from the title's graphics state: the pipeline-state
/// stream form (no input layout).
///
/// The stream names a triangle topology, which D3D12 does not need for a
/// mesh shader: without it the pipeline library refuses to load a stored
/// pipeline with the very stream it was made from (`E_INVALIDARG`; debug
/// layer message 972, "does not match the one used to create the PSO"), so
/// every mesh pipeline was compiled again, and its store then refused (970,
/// "already exists"). The translation makes triangle mesh shaders only
/// (`mesh_prologue` refuses others), and the debug layer wants the two to
/// agree (1323).
pub(crate) fn mesh_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    [amplification, ms, ps]: [D3D12_SHADER_BYTECODE; 3],
    g: &GraphicsState,
    depth_bounds: bool,
    name: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::Interface;
    #[repr(C)]
    struct Stream<D> {
        root: Sub<*mut std::ffi::c_void>,
        amplification: Sub<D3D12_SHADER_BYTECODE>,
        ms: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
    }
    let build = |depth: Sub<_>| {
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            amplification: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS, amplification),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, g.sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, g.rasterizer),
            depth,
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name)
    };
    if depth_bounds {
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            amplification: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS, amplification),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, g.sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, g.rasterizer),
            depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, g.depth1()),
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name)
    } else {
        build(Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL, g.depth))
    }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn early_skin_depth_always_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        if !crate::switch::on("VICTORY_DIAG_EARLY_SKIN_DEPTH_ALWAYS") || !crate::capture::dlss::third_draw_enabled() {
            return false;
        }
        if std::env::var_os("VICTORY_DIAG_EARLY_NORMAL_SHADER").is_some() {
            tracing::warn!("early skin depth probe requires the original shaders; shader replacement is configured");
            return false;
        }
        true
    })
}

/// A GPU-only marker for the exact linked shaders. Both stages must match
/// their full reference bytes when the probe carries a mesh replacement.
#[cfg(feature = "diagnostics")]
pub(crate) fn early_skin_normal_probe(
    mesh_code: &D3D12_SHADER_BYTECODE, pixel_code: &D3D12_SHADER_BYTECODE,
) -> Option<(Option<&'static [u8]>, &'static [u8])> {
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    struct Pair {
        baseline: Vec<u8>,
        marked: Vec<u8>,
    }

    struct Probe {
        directory: PathBuf,
        mesh: Option<Pair>,
        pixel: Pair,
    }

    pub(crate) fn read_blob(path: &Path) -> std::io::Result<Vec<u8>> {
        const LIMIT: u64 = 1024 * 1024;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT || !bytes.starts_with(b"DXBC") {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "expected a bounded DXIL container"));
        }
        Ok(bytes)
    }

    pub(crate) fn read_pair(directory: &Path, baseline: &str, marked: &str) -> std::io::Result<Pair> {
        Ok(Pair {
            baseline: read_blob(&directory.join(baseline))?,
            marked: read_blob(&directory.join(marked))?,
        })
    }

    pub(crate) fn exact(stage: &str, code: &D3D12_SHADER_BYTECODE, pair: &Pair, directory: &Path) -> bool {
        let original = code_bytes(code);
        let hash = blake3::hash(&original);
        if original == pair.baseline {
            tracing::info!(%stage, %hash, "early skin normal probe: effective shader matches the reference");
            return true;
        }
        let path = directory.join(format!("effective-{stage}-{hash}.dxil"));
        let copied = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)
            .and_then(|mut file| file.write_all(&original));
        if let Err(error) = copied && error.kind() != std::io::ErrorKind::AlreadyExists {
            tracing::warn!(%error, %stage, %hash, "early skin normal probe: reference differs and the effective shader could not be saved");
        } else {
            tracing::info!(%stage, %hash, path = %path.display(), "early skin normal probe: reference differs; using the effective shader");
        }
        false
    }

    static PROBE: OnceLock<Option<Probe>> = OnceLock::new();
    let probe = PROBE.get_or_init(|| {
        let directory = PathBuf::from(std::env::var_os("VICTORY_DIAG_EARLY_NORMAL_SHADER")?);
        let result = (|| {
            let pixel = read_pair(&directory, "baseline.dxil", "marked.dxil")?;
            let mesh = if directory.join("baseline-ms.dxil").try_exists()? || directory.join("marked-ms.dxil").try_exists()? {
                Some(read_pair(&directory, "baseline-ms.dxil", "marked-ms.dxil")?)
            } else {
                None
            };
            Ok::<_, std::io::Error>(Probe { directory, mesh, pixel })
        })();
        result.inspect_err(|error| tracing::warn!(%error, "early skin normal probe: could not read the shader pair")).ok()
    }).as_ref()?;
    let pixel_matches = exact("pixel", pixel_code, &probe.pixel, &probe.directory);
    let mesh_matches = probe.mesh.as_ref().is_none_or(|pair| exact("mesh", mesh_code, pair, &probe.directory));
    (pixel_matches && mesh_matches).then_some((probe.mesh.as_ref().map(|pair| pair.marked.as_slice()), probe.pixel.marked.as_slice()))
}

pub(crate) fn bytecode(bytes: &[u8]) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() }
}

pub(crate) fn replacement_code(shader: &Arc<Shader>) -> Option<D3D12_SHADER_BYTECODE> {
    shader.translated()?.replacement.as_deref().map(bytecode)
}

pub(crate) fn replacement_pair(
    (first, second): (D3D12_SHADER_BYTECODE, D3D12_SHADER_BYTECODE),
    first_shader: Option<&Arc<Shader>>,
    second_shader: Option<&Arc<Shader>>,
) -> Option<(D3D12_SHADER_BYTECODE, D3D12_SHADER_BYTECODE)> {
    let first_code = first_shader.and_then(replacement_code);
    let second_code = second_shader.and_then(replacement_code);
    (first_code.is_some() || second_code.is_some()).then_some((first_code.unwrap_or(first), second_code.unwrap_or(second)))
}

pub(crate) fn with_replacements<T: Copy>(
    original: T,
    replacement: Option<T>,
    shaders: &[Arc<Shader>],
    mut make: impl FnMut(T) -> windows::core::Result<ID3D12PipelineState>,
) -> (T, windows::core::Result<ID3D12PipelineState>) {
    use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
    use windows::Win32::Graphics::Dxgi::DXGI_ERROR_UNSUPPORTED;

    if let Some(replacement) = replacement {
        let made = make(replacement);
        match &made {
            Ok(_) => tracing::info!(?shaders, "host pipeline accepted shader replacement"),
            Err(error) if !super::super::library::naming_only()
                && matches!(error.code(), E_INVALIDARG | E_FAIL | DXGI_ERROR_UNSUPPORTED) =>
            {
                tracing::warn!(?shaders, %error, "host pipeline refused shader replacement; trying the translation");
                return (original, make(original));
            }
            Err(_) => {}
        }
        return (replacement, made);
    }
    (original, make(original))
}

pub(crate) fn code_bytes(code: &D3D12_SHADER_BYTECODE) -> Vec<u8> {
    if code.pShaderBytecode.is_null() {
        return Vec::new();
    }
    // SAFETY: a translation's own bytes, alive while its shader is.
    unsafe { std::slice::from_raw_parts(code.pShaderBytecode.cast::<u8>(), code.BytecodeLength) }.to_vec()
}


#[repr(C, align(8))]
#[allow(dead_code)] // the driver reads the fields through this layout
pub(crate) struct Sub<T>(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, T);

/// Every field of `D3D12_STATIC_SAMPLER_DESC` is encoded into [`root_sig_key`].
const _: () = assert!(size_of::<D3D12_STATIC_SAMPLER_DESC>() == 13 * 4);

impl RootSigKeyBuf {
    pub(crate) fn new() -> Self {
        Self {
            inline: [0; 256],
            len: 0,
            spill: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, word: u32) {
        if self.spill.is_empty() {
            if self.len < self.inline.len() {
                self.inline[self.len] = word;
                self.len += 1;
                return;
            }
            self.spill.reserve(self.inline.len() * 2);
            self.spill.extend_from_slice(&self.inline);
        }
        self.spill.push(word);
    }

    pub(crate) fn extend<const N: usize>(&mut self, words: [u32; N]) {
        for w in words {
            self.push(w);
        }
    }

    pub(crate) fn as_slice(&self) -> &[u32] {
        if self.spill.is_empty() {
            &self.inline[..self.len]
        } else {
            &self.spill
        }
    }

    pub(crate) fn into_boxed_slice(self) -> Box<[u32]> {
        if self.spill.is_empty() {
            self.inline[..self.len].into()
        } else {
            self.spill.into_boxed_slice()
        }
    }
}

/// Stack-inline word buffer for root-signature cache lookups, avoiding heap
/// allocation on cache hits.
pub(crate) struct RootSigKeyBuf {
    pub(crate) inline: [u32; 256],
    pub(crate) len: usize,
    pub(crate) spill: Vec<u32>,
}

pub(crate) struct CachedRootSig {
    /// Retains the parent device so its COM interface pointer stays live
    /// (`refcount >= 1`) and can never be reused for a later device (`ABA`
    /// across standalone test devices).
    pub(crate) _device: ID3D12Device,
    pub(crate) root: ID3D12RootSignature,
    pub(crate) blob: Arc<[u8]>,
}
