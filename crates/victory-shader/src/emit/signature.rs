use super::*;

/// [`emit_program_plain`]; a program that comes out depending on the host's waves is
/// translated once more with the per-lane branches that close or leave its loops taken by
/// each host wave together ([`structure::structure_wide_host`]), and that translation is the
/// one given if it needs no wider waves and the host has waves that wide ([`too_wide`]).
/// One that still asks for 64 lanes on a host of 32 is no better than the first, and the
/// first keeps the blocks its lowering named ([`lower::take_needs`]), around which
/// [`widen`] takes the per-lane branches wave-wide. Taken with the retry, `widen` saw none
/// and stopped at waves of 64: [`emit_once`] went on to its approximate forms, and the
/// program was refused ("no wave32 lowering for this wave64 program") unless it also
/// translates with no loop branches taken together ([`emit`]'s second try).
/// `02384a60fda6f2d0` (`CS_DefragHeap_ComputeRelocations`) did not (main at 8fc2254).
///
/// Why: the lowering turns the console's wave loops into loops each lane leaves on its own,
/// and takes the code behind a loop as code the whole wave runs together. On NVIDIA the lanes
/// that left a loop early run on as a wave of their own, so a ballot, a first-lane read or an
/// exchange between the halves of a console wave behind the loop saw a part of the wave.
/// Seen in `water_shading:CS_TransmissionVolumetrics_GenerateTiles` (the game, build 1.0.2.1, capture
/// water2): the tiles with local lights never counted themselves in (the lanes without one
/// arrived later and wrote "no lane" over their ballot), their list stayed empty and those
/// tiles of the water kept no light: dark rectangles beside lit objects.
pub(crate) fn emit_program(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<(HostShader, Option<u32>), ShaderError> {
    let first = emit_program_plain(c, native, p, st, io, res);
    let Ok((_, Some(wave))) = &first else {
        return first;
    };
    if !loops_wave(native) || !st.host_wide.is_empty() {
        return first;
    }
    let loops = lower::loop_branches(p, st);
    if loops.is_empty() {
        return first;
    }
    let needs = lower::take_needs();
    let again = structure::structure_wide_host(p, &st.wide, &loops).and_then(|st| {
        let res = resource::track(p, &native.layout, native.stage, Some(&st))?;
        emit_program_plain(c, native, p, &st, io, &res)
    });
    let why = std::env::var_os("VICTORY_WAVE_WHY").is_some();
    match again {
        Ok((shader, Some(w))) if w <= *wave && !too_wide(Some(w)) => {
            if why {
                eprintln!("WAVE-LOOPS {} loop branches taken by each host wave together", loops.len());
            }
            lower::take_needs();
            Ok((shader, Some(w)))
        }
        other => {
            if why {
                let what = match &other {
                    Ok((_, w)) => format!("wave {w:?}"),
                    Err(e) => e.to_string(),
                };
                eprintln!("WAVE-LOOPS not taken ({} loop branches): {what}", loops.len());
            }
            lower::set_needs(needs);
            first
        }
    }
}

pub(crate) fn emit_program_plain(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<(HostShader, Option<u32>), ShaderError> {
    let sig = |fourcc| -> Result<Vec<container::SigElement>, ShaderError> {
        match c.part(fourcc) {
            Some(part) => signature(part.data),
            None => Ok(Vec::new()),
        }
    };
    let pixel = native.stage == HwStage::Ps;
    let mut inputs = sig(FourCC::ISG1)?;
    let mut outputs = sig(FourCC::OSG1)?;
    // Interpolation as DXC declares it by default; pixel inputs that are
    // read get the mode their barycentrics say.
    let interpolated = if pixel { &mut inputs } else { &mut outputs };
    for e in interpolated {
        e.interp = match (e.kind, e.comp) {
            (3, _) => 4,
            // Constant, as DXC declares it (the AMD compiler crashed on a
            // front face without a mode).
            (13, _) => 1,
            // Until a read says which mode (`lower`).
            (28, _) => 2,
            (0 | 6 | 7, 9) => 2,
            (0, _) => 1,
            _ => 0,
        };
    }
    // (DexNom/VIctory 5f4c3df4.) Mesh outputs too: the title's mesh
    // programs pack a constant float beside an integer as its vertex ones do.
    if matches!(native.stage, HwStage::Vs | HwStage::Ms)
        && let Some(psv) = c.part(FourCC::PSV0)
    {
        vertex_output_interpolation(psv.data, &mut outputs)?;
    }
    // Pixel inputs start from the title's modes too: a read sets the mode
    // its barycentrics say (`lower`), so this decides only the inputs the
    // program never reads, which DXC packs beside constant ones (a float
    // beside an integer or the front face).
    if pixel && let Some(psv) = c.part(FourCC::PSV0) {
        signature_interpolation(psv.data, &mut inputs, true)?;
    }
    // With a conservative depth output (SV_DepthLessEqual, GreaterEqual) DXIL
    // wants the position centroid (or per sample), as DXC declares it then.
    if pixel && outputs.iter().any(|e| matches!(e.kind, 18 | 19)) {
        for e in inputs.iter_mut().filter(|e| e.kind == 3) {
            e.interp = 5;
        }
    }
    // Per-primitive outputs are constant. The console never exports a
    // primitive id or cull flag a mesh shader writes (it culls with the
    // primitive export), so those rows are left out.
    let mut prims = sig(FourCC::PSG1)?;
    prims.retain(|e| !matches!(e.kind, 10 | 30));
    for e in &mut prims {
        e.interp = 1;
    }
    let mesh_stride = match &native.io {
        crate::native::StageIo::Ms(ms) => mesh_stride(c, ms, native.wave64),
        _ => 0,
    };
    // (as `lower` decides it, counted for a program that translates)
    let early = match &native.io {
        crate::native::StageIo::Ps { db_shader_control, .. } => {
            early_depth_of(*db_shader_control, &outputs, early_depth())
        }
        _ => EarlyDepth::NotAsked,
    };
    let l = lower::lower_container(&lower::Parts {
        native,
        p,
        st,
        io,
        res,
        inputs,
        outputs,
        prims,
        mesh_stride,
    }, c.digest)?;
    let counted = match early {
        EarlyDepth::NotAsked => None,
        EarlyDepth::Given => Some(0),
        EarlyDepth::Off => Some(1),
        EarlyDepth::Exports => Some(2),
    };
    if let Some(n) = counted {
        EARLY_DEPTH_COUNTS[n].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let wave_size = l.wave_size;
    let shader = HostShader {
        stage: native.stage,
        dxil: l.dxil,
        user_data: l.user_data,
        static_samplers: l
            .samplers
            .iter()
            .enumerate()
            .map(|(n, &w)| {
                let mut s = StaticSampler::from_words(w);
                if l.cmp_samplers >> n & 1 != 0 {
                    s.filter |= 0x80;
                }
                s
            })
            .collect(),
        samplers: l.samplers,
        root_cbvs: l.root_cbvs,
        root_srvs: l.root_srvs,
        root_uavs: l.root_uavs,
        root_indexed_views: res.root_indexed_views.clone(),
        ray_queries: RayQueries { tlas_srvs: l.tlas_srvs, ..l.ray_queries },
    };
    Ok((shader, wave_size))
}

/// Stride multiplying `SV_GroupID.x` in a console mesh shader's `v5` input:
/// `max(threads, vertices, primitives)` (the code divides by that). The HLSL
/// thread count is `NumThreadsX * NumThreadsY * NumThreadsZ` in `PSV0` from
/// runtime info version 2 on.
// shortcut: older containers fall back to the group's lane count, right when
// the HLSL group fills its waves (the title's do).
pub(crate) fn mesh_stride(c: &Container, ms: &crate::native::MeshIo, wave64: bool) -> u32 {
    let lanes = ms.threads.next_multiple_of(if wave64 { 64 } else { 32 });
    let threads = c
        .part(FourCC::PSV0)
        .map(|p| p.data)
        .filter(|d| crate::dxbc::u32_at(d, 0).is_ok_and(|n| n >= 48))
        .and_then(|d| {
            let x = crate::dxbc::u32_at(d, 4 + 36).ok()?;
            let y = crate::dxbc::u32_at(d, 4 + 40).ok()?;
            let z = crate::dxbc::u32_at(d, 4 + 44).ok()?;
            x.checked_mul(y)?.checked_mul(z).filter(|&n| n > 0)
        })
        .unwrap_or(lanes);
    threads.max(ms.max_vertices).max(ms.max_primitives)
}

/// The title's vertex output interpolation lives in PSV0. A float packed
/// beside an integer can be explicitly constant, as can a float on its own.
/// OSG1 supplies the physical rows and columns used to match both tables.
pub(crate) fn vertex_output_interpolation(
    data: &[u8],
    outputs: &mut [container::SigElement],
) -> Result<(), ShaderError> {
    signature_interpolation(data, outputs, false)
}

/// The interpolation PSV0 gives the vertex or mesh outputs (`input`
/// false) or the pixel inputs (true, arbitrary ones only) of the title's
/// program, matched to `elements` by row, columns and kind.
pub(crate) fn signature_interpolation(
    mut data: &[u8],
    elements: &mut [container::SigElement],
    input: bool,
) -> Result<(), ShaderError> {
    const TRUNCATED: ShaderError =
        ShaderError::Malformed("truncated vertex pipeline validation data");
    fn take<'a>(data: &mut &'a [u8], len: usize) -> Result<&'a [u8], ShaderError> {
        let (head, tail) = data.split_at_checked(len).ok_or(TRUNCATED)?;
        *data = tail;
        Ok(head)
    }
    fn size(data: &mut &[u8]) -> Result<usize, ShaderError> {
        Ok(u32::from_le_bytes(take(data, 4)?.try_into().unwrap()) as usize)
    }
    let info_size = size(&mut data)?;
    let info = take(&mut data, info_size)?;
    // PSVRuntimeInfo0 has no signature. PSVRuntimeInfo1 and later share
    // these stage and signature count fields (a DXIL shader kind: 0 pixel,
    // 1 vertex, 13 mesh; a mesh program's primitive elements follow its
    // vertex outputs).
    if info.len() < 36 {
        return Ok(());
    }
    let (stage, skip, wanted) = match input {
        true => (info[24] == 0, 0, usize::from(info[28])),
        false => (matches!(info[24], 1 | 13), usize::from(info[28]), usize::from(info[29])),
    };
    if !stage || wanted == 0 {
        return Ok(());
    }
    let resources = size(&mut data)?;
    if resources != 0 {
        let stride = size(&mut data)?;
        take(&mut data, resources.checked_mul(stride).ok_or(TRUNCATED)?)?;
    }
    let strings = size(&mut data)?;
    take(&mut data, strings)?;
    let indices = size(&mut data)?;
    take(&mut data, indices.checked_mul(4).ok_or(TRUNCATED)?)?;
    let stride = size(&mut data)?;
    if stride < 16 {
        return Err(TRUNCATED);
    }
    let count = usize::from(info[28]) + usize::from(info[29]);
    let records = take(&mut data, count.checked_mul(stride).ok_or(TRUNCATED)?)?;
    for record in records.chunks_exact(stride).skip(skip).take(wanted) {
        let packed = record[10];
        if packed & 0x40 == 0 {
            continue;
        }
        if record[13] > 7 {
            return Err(ShaderError::Malformed("invalid signature interpolation"));
        }
        let first = u32::from(record[9]);
        let rows = first..first + u32::from(record[8]);
        for output in elements.iter_mut().filter(|e| {
            e.row.is_some_and(|r| rows.contains(&r))
                && e.col == ((packed >> 4) & 3)
                && e.cols == (packed & 15)
                && e.kind == record[11]
                // A pixel program's system values keep the modes chosen above.
                && (!input || e.kind == 0)
        }) {
            output.interp = record[13];
        }
    }
    Ok(())
}

/// The rows of an `ISG1`/`OSG1` part.
pub(crate) fn signature(part: &[u8]) -> Result<Vec<container::SigElement>, ShaderError> {
    use crate::dxbc::u32_at;
    let count = u32_at(part, 0)? as usize;
    let base = u32_at(part, 4)? as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let at = base + 32 * i;
        let name_at = u32_at(part, at + 4)? as usize;
        let name = part
            .get(name_at..)
            .and_then(|s| s.split(|&b| b == 0).next())
            .ok_or(ShaderError::Malformed("signature name out of bounds"))?;
        let mask = *part
            .get(at + 24)
            .ok_or(ShaderError::Malformed("truncated"))?;
        if u32_at(part, at + 28)? != 0 {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "a minimum-precision signature element",
            });
        }
        if u32_at(part, at)? != 0 {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "a signature element of another stream",
            });
        }
        let kind = match u32_at(part, at + 12)? {
            0 => 0,
            1 => 3,
            2 => 6,
            3 => 7,
            4 => 4,
            5 => 5,
            6 => 1,
            7 => 10,
            8 => 2,
            9 => 13,
            10 => 12,
            64 => 16,
            65 => 17,
            66 => 14,
            67 => 19,
            68 => 18,
            69 => 20,
            70 => 15,
            23 => 28, // barycentrics
            25 => 30, // cull primitive
            _ => {
                return Err(ShaderError::Unsupported {
                    offset: 0,
                    what: "a system value in the signature",
                });
            }
        };
        // 16-bit elements are declared 32-bit; reading or writing one
        // converts (16-bit values travel packed on the console).
        let raw = u32_at(part, at + 16)?;
        let comp = match (kind, raw) {
            // DXIL declares the front face a uint (the validator insists).
            (13, _) => 5,
            (_, 1 | 4) => 5,
            (_, 2 | 5) => 4,
            (_, 3 | 6) => 9,
            (_, c) => {
                return Err(ShaderError::Unsupported {
                    offset: 0,
                    what: match c {
                        0 => "a signature element of unknown type",
                        _ => "a 64-bit signature element",
                    },
                });
            }
        };
        let register = u32_at(part, at + 20)?;
        out.push(container::SigElement {
            name: String::from_utf8_lossy(name).into_owned(),
            index: u32_at(part, at + 8)?,
            kind,
            comp,
            interp: 0,
            row: (register != u32::MAX).then_some(register),
            col: mask.trailing_zeros().min(3) as u8,
            cols: mask.count_ones().max(1) as u8,
            usage: 0,
            half: (4..=6).contains(&raw),
        });
    }
    Ok(out)
}
