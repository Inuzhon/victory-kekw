use super::*;

/// The stage's container, if it has one.
pub(crate) fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    if code.code.is_null() || code.size == 0 {
        return None;
    }
    // SAFETY: the title passes `size` bytes of shader code.
    Some(shader(stage, unsafe {
        std::slice::from_raw_parts(code.code, code.size)
    }))
}

pub(crate) fn hand_out(
    shaders: Vec<Arc<Shader>>,
    #[cfg(windows)] graphics: Option<Box<host::GraphicsState>>,
    #[cfg(windows)] trace: Option<loose_trace::Created>,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline state");
    #[cfg(windows)]
    let host = make::adopt(make::Pending::new(shaders.clone(), graphics));
    #[cfg(windows)]
    known::note(host.key(), &shaders, host.graphics.as_deref());
    #[cfg(windows)]
    make::early(&host);
    #[cfg(windows)]
    let builder = of_builder(&shaders);
    #[cfg(windows)]
    if builder {
        // Another stage: the group is looked at again at its next dispatch.
        let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
        b.pipelines.push(host.clone());
        b.whole = false;
    }
    let pipeline = Box::new(Pipeline {
        object: Object::new(&FUNCTIONS),
        packet: [0; 8],
        #[cfg(windows)]
        host,
        #[cfg(windows)]
        masked: OnceLock::new(),
        #[cfg(windows)]
        builder,
        shaders,
        bound: std::sync::atomic::AtomicBool::new(false),
        #[cfg(windows)]
        trace_creation: trace.as_ref().map_or(0, loose_trace::Created::seq),
    });
    #[cfg(windows)]
    let pointer = std::ptr::from_ref(&*pipeline) as usize;
    let result = object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out);
    #[cfg(windows)]
    if let Some(trace) = trace {
        trace.record(if result == crate::object::S_OK { pointer } else { 0 }, result);
    }
    result
}

/// Device method.
pub(crate) extern "system" fn create_graphics(
    _: This,
    desc: *const GraphicsHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders: Vec<_> = stages.filter_map(|(s, c)| copy(s, c)).collect();
    #[cfg(windows)]
    let trace = loose_trace::begin(loose_trace::Operation::Graphics)
        .map(|event| loose_trace::Created::new(event, desc.root as usize, &shaders));
    hand_out(
        shaders,
        #[cfg(windows)]
        None,
        #[cfg(windows)]
        trace,
        iid,
        out,
    )
}

/// Device method.
pub(crate) extern "system" fn create_compute(
    _: This,
    desc: *const ComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    compute(desc, iid, out, false)
}

pub(crate) fn compute(desc: *const ComputeHead, iid: *const Iid, out: *mut This, _extended: bool) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let shaders: Vec<_> = copy("compute", &desc.stage).into_iter().collect();
    #[cfg(windows)]
    let trace = if _extended {
        loose_trace::begin(loose_trace::Operation::ComputeX)
            .map(|event| loose_trace::Created::new(event, desc.root as usize, &shaders))
    } else {
        None
    };
    hand_out(
        shaders,
        #[cfg(windows)]
        None,
        #[cfg(windows)]
        trace,
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: the extensions (console shader settings) are ignored, as is
/// the rest of the description.
pub(crate) extern "system" fn create_compute_x(
    _: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    compute(desc, iid, out, true)
}

/// The largest part of a console pipeline that is believed (the biggest seen
/// is 127 KiB of code).
#[allow(dead_code)]
pub(crate) const MAX_LOOSE_PART: usize = 16 << 20;

/// A container holding one `ACCC` part: an `FSPX` of `entries` (kind, data), as
/// the console compiler stores a compute program that another compiler made
/// (`victory_shader::native::fspx_program` reads it back).
#[allow(dead_code)]
pub(crate) fn fspx_container(entries: &[(u32, &[u8])]) -> Vec<u8> {
    let mut fspx = b"FSPX".to_vec();
    fspx.extend(1u32.to_le_bytes());
    fspx.extend((entries.len() as u32).to_le_bytes());
    fspx.extend(0u32.to_le_bytes());
    let mut at = 0x10 + 16 * entries.len();
    for (kind, data) in entries {
        for word in [*kind, at as u32, data.len() as u32, 0] {
            fspx.extend(word.to_le_bytes());
        }
        at += data.len();
    }
    for (_, data) in entries {
        fspx.extend_from_slice(data);
    }
    let size = fspx.len() as u32;
    fspx[12..16].copy_from_slice(&size.to_le_bytes());
    // The container: header, one part offset, the part.
    let total = 0x20 + 4 + 8 + fspx.len();
    let mut out = b"DXBC".to_vec();
    out.extend([0u8; 16]);
    out.extend(1u16.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out.extend((total as u32).to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.extend(0x24u32.to_le_bytes());
    out.extend(b"ACCC");
    out.extend(size.to_le_bytes());
    out.extend(fspx);
    out
}

/// The container of a description of device method 0x218: the root signature
/// and (address, size) pairs of a compute pipeline's registers (0x1c bytes),
/// hash (0x14), GFX10 code and program metadata, then its registers again.
/// `None` when a part is missing or implausible.
///
/// # Safety
/// Every pair names bytes of the title that are mapped.
#[allow(dead_code)]
pub(crate) unsafe fn loose_compute(desc: &[u64; 11]) -> Option<Vec<u8>> {
    let part = |at: usize| -> Option<&[u8]> {
        let (address, size) = (desc[at], desc[at + 1] as usize);
        // SAFETY: the caller's.
        (address != 0 && (1..=MAX_LOOSE_PART).contains(&size))
            .then(|| unsafe { std::slice::from_raw_parts(address as *const u8, size) })
    };
    Some(fspx_container(&[(0, part(1)?), (1, part(3)?), (6, part(5)?), (7, part(7)?)]))
}

/// Device method 0x218 `(this, description, iid, out)`: a compute pipeline
/// whose console parts come loose, not in a container. They are put into one
/// and the pipeline goes on as any other.
#[allow(dead_code)]
pub(crate) extern "system" fn create_loose_compute(
    _: This,
    desc: *const [u64; 11],
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // Off unless `VICTORY_LOOSE_COMPUTE=1`. Answering `E_NOTIMPL` is not going without the
    // pipeline: the title then makes it from a container through method 0x1f0
    // ([`create_compute_x`]), and those containers translate far better than the loose
    // parts do (a play session: 765 compute programs translated with the fallback, 225
    // with this, and 3 % of the draws dropped for want of a host pipeline against 29 %).
    // A 0x218 that succeeds makes the title skip the fallback.
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_LOOSE_COMPUTE").is_some_and(|v| v == "1")) {
        return E_NOTIMPL;
    }
    // SAFETY: the title passes a description (null is tolerated); its pairs
    // name its own mapped bytes.
    let container = unsafe { desc.as_ref().and_then(|desc| loose_compute(desc)) };
    let Some(container) = container else {
        return E_INVALIDARG;
    };
    hand_out(
        vec![shader("compute", &container)],
        #[cfg(windows)]
        None,
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// One stage of a deserialize description: the native code and its
/// metadata, each a pointer and a byte count.
#[repr(C)]
pub(crate) struct DeserializedStage {
    pub(crate) code: *const u8,
    pub(crate) code_size: usize,
    pub(crate) metadata: *const u8,
    pub(crate) metadata_size: usize,
}

/// What device method 0x218 (`DeserializeComputePipelineStateX`) takes: the
/// root signature, the pipeline's register packet and metadata, then the
/// compute stage.
#[repr(C)]
pub(crate) struct DeserializeCompute {
    pub(crate) root: This,
    pub(crate) packet: *const u8,
    pub(crate) packet_size: usize,
    pub(crate) metadata: *const u8,
    pub(crate) metadata_size: usize,
    pub(crate) cs: DeserializedStage,
}

/// The kinds of an `FSPX` blob's entries that a compute pipeline has: the
/// register packet, the pipeline metadata, the code and its metadata.
pub(crate) const FSPX_KINDS: [u32; 4] = [0, 1, 6, 7];

/// The parts of a pipeline the console serialized, put back the way its
/// compiler stores them in a shader container: an `FSPX` blob (the four
/// parts, kinds [`FSPX_KINDS`], each 16-byte aligned) as the data of an
/// `ACCC` part, alone in a `DXBC` container. The translator reads that as
/// it reads the FidelityFX shaders that come as such containers
/// (`victory_shader::native::fspx_program`). The container's digest is the
/// blob's BLAKE3, cut to 16 bytes: no console compiler computed it.
pub(crate) fn fspx_container_parts(parts: [&[u8]; 4]) -> Vec<u8> {
    const HEADER: usize = 16;
    let align = |n: usize| n.next_multiple_of(16);
    let mut blob = vec![0u8; align(HEADER + 16 * parts.len())];
    let mut entries = Vec::with_capacity(parts.len());
    for (kind, part) in FSPX_KINDS.into_iter().zip(parts) {
        entries.push((kind, blob.len(), part.len()));
        blob.extend_from_slice(part);
        blob.resize(align(blob.len()), 0);
    }
    let total = blob.len();
    blob[0..4].copy_from_slice(b"FSPX");
    blob[4..8].copy_from_slice(&1u32.to_le_bytes());
    blob[8..12].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    blob[12..16].copy_from_slice(&(total as u32).to_le_bytes());
    for (i, (kind, offset, size)) in entries.into_iter().enumerate() {
        let at = HEADER + 16 * i;
        blob[at..at + 4].copy_from_slice(&kind.to_le_bytes());
        blob[at + 4..at + 8].copy_from_slice(&(offset as u32).to_le_bytes());
        blob[at + 8..at + 12].copy_from_slice(&(size as u32).to_le_bytes());
    }
    // DXBC: magic, digest, version 1.0, total size, one part at 0x24.
    const PART: usize = 0x24;
    let size = PART + 8 + blob.len();
    let mut container = Vec::with_capacity(size);
    container.extend_from_slice(b"DXBC");
    container.extend_from_slice(&blake3::hash(&blob).as_bytes()[..16]);
    container.extend_from_slice(&1u16.to_le_bytes());
    container.extend_from_slice(&0u16.to_le_bytes());
    container.extend_from_slice(&(size as u32).to_le_bytes());
    container.extend_from_slice(&1u32.to_le_bytes());
    container.extend_from_slice(&(PART as u32).to_le_bytes());
    container.extend_from_slice(b"ACCC");
    container.extend_from_slice(&(blob.len() as u32).to_le_bytes());
    container.extend_from_slice(&blob);
    container
}

/// Whether compute pipelines the console serialized are loaded
/// (`VICTORY_DESERIALIZE_COMPUTE=1`). Off by default: refused, the title
/// builds those pipelines itself, from shaders that translate. Loaded, many
/// of its own compute pipelines (not only FidelityFX's) came from console
/// code the translator does not take, and their dispatches were dropped:
/// the scene stayed grey behind the interface (2026-11-28).
pub(crate) fn deserialize_compute_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DESERIALIZE_COMPUTE").is_some_and(|v| v == "1"))
}

/// Device method 0x218 `DeserializeComputePipelineStateX(desc, iid, out)`:
/// a compute pipeline from the parts `SerializeComputePipelineStateX` gave
/// on a console. The title's FidelityFX upscaler loads its pipelines this
/// way, from the same `FSPX` parts its shader containers carry, so they
/// become such a container ([`fspx_container`]) and a pipeline like any
/// other. Like [`create_compute`], the root signature is the one the list
/// binds. Only with [`deserialize_compute_on`]; otherwise refused as an
/// unloaded pipeline is ([`crate::device::unknown_pipeline`]).
pub(crate) extern "system" fn deserialize_compute(
    this: This,
    desc: *const DeserializeCompute,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null() };
    }
    if !deserialize_compute_on() {
        return crate::device::unknown_pipeline::<0x218>(this, desc.cast(), iid, out);
    }
    load_compute(desc, iid, out)
}

/// [`deserialize_compute`]'s loading. A description with a part missing,
/// or whose program does not read, fails as a bad argument with `out` null.
pub(crate) fn load_compute(desc: *const DeserializeCompute, iid: *const Iid, out: *mut This) -> HRESULT {
    if !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null() };
    }
    // SAFETY: the title passes a description (null is tolerated).
    let Some(d) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let part = |at: *const u8, size: usize| -> Option<&[u8]> {
        // SAFETY: the title passes `size` bytes at each part.
        (!at.is_null() && size > 0).then(|| unsafe { std::slice::from_raw_parts(at, size) })
    };
    let parts = [
        part(d.packet, d.packet_size),
        part(d.metadata, d.metadata_size),
        part(d.cs.code, d.cs.code_size),
        part(d.cs.metadata, d.cs.metadata_size),
    ];
    let [
        Some(packet),
        Some(metadata),
        Some(code),
        Some(code_metadata),
    ] = parts
    else {
        tracing::warn!("DeserializeComputePipelineStateX: a part is missing");
        return E_INVALIDARG;
    };
    let container = fspx_container_parts([packet, metadata, code, code_metadata]);
    if let Err(e) = victory_shader::native::fspx_program(&container[0x2c..]) {
        tracing::warn!(%e, "DeserializeComputePipelineStateX: the program does not read");
        return E_INVALIDARG;
    }
    hand_out(
        vec![shader("compute", &container)],
        #[cfg(windows)]
        None,
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}
