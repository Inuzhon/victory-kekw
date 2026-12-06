//! What a draw has bound, and what its shaders read: for the draws whose
//! shaders fetch their own vertices, where the classic path has nothing to
//! read. The first step towards reading that geometry.

use anyhow::{Context, Result, bail};
use victory_shader::native::{NativeProgram, ResourceType, RootType, UsedResource};
use victory_shader::{Container, FourCC, native_programs};

use crate::capture::{Capture, Slot, Va, slot};
use crate::draws::{Bind, Draw};
use crate::names::Names;

/// A descriptor range of a root signature's table.
#[derive(Clone, Debug)]
pub struct RootRange {
    pub kind: u32,
    pub count: u32,
    pub register: u32,
    pub space: u32,
    pub offset: u32,
}

/// A parameter of a root signature.
#[derive(Clone, Debug)]
pub struct RootParam {
    /// 0 a table, 1 constants, 2 a CBV, 3 an SRV, 4 a UAV.
    pub kind: u32,
    pub visibility: u32,
    pub ranges: Vec<RootRange>,
    pub register: u32,
    pub space: u32,
    pub values: u32,
}

/// The parts of the container the title keeps a root signature in (`DXBC`,
/// as its shader containers): each part's FourCC and size.
pub fn container_parts(blob: &[u8]) -> Option<Vec<(String, usize)>> {
    let u32_at = |o: usize| blob.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
    if blob.get(..4)? != b"DXBC" {
        return None;
    }
    let count = u32_at(0x1c)? as usize;
    let mut out = Vec::with_capacity(count.min(64));
    for i in 0..count.min(256) {
        let at = u32_at(0x20 + 4 * i)? as usize;
        let fourcc = blob.get(at..at + 4)?;
        let size = u32_at(at + 4)? as usize;
        out.push((fourcc.iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '.' }).collect(), size));
    }
    Some(out)
}

/// The parameters of a serialised root signature.
pub fn parse_root(blob: &[u8]) -> Result<Vec<RootParam>> {
    let u32_at = |o: usize| -> Result<u32> {
        blob.get(o..o + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .with_context(|| "the root signature ends too early")
    };
    let version = u32_at(0)?;
    if version != 1 && version != 2 {
        bail!("not a serialised root signature (its version word is {version})");
    }
    let count = u32_at(4)? as usize;
    let mut at = u32_at(8)? as usize;
    // Each parameter is 20 bytes whatever its kind; a range is 20 bytes, or
    // 24 with the flags of version 1.1.
    let range_size = if version == 2 { 24 } else { 20 };
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let kind = u32_at(at)?;
        let visibility = u32_at(at + 4)?;
        let mut param = RootParam { kind, visibility, ranges: Vec::new(), register: 0, space: 0, values: 0 };
        match kind {
            0 => {
                let ranges = u32_at(at + 8)? as usize;
                let first = u32_at(at + 12)? as usize;
                for i in 0..ranges {
                    let o = first + i * range_size;
                    param.ranges.push(RootRange {
                        kind: u32_at(o)?,
                        count: u32_at(o + 4)?,
                        register: u32_at(o + 8)?,
                        space: u32_at(o + 12)?,
                        offset: u32_at(o + 16)?,
                    });
                }
            }
            1 => {
                param.register = u32_at(at + 8)?;
                param.space = u32_at(at + 12)?;
                param.values = u32_at(at + 16)?;
            }
            2..=4 => {
                param.register = u32_at(at + 8)?;
                param.space = u32_at(at + 12)?;
            }
            other => bail!("a root parameter of kind {other}"),
        }
        out.push(param);
        at += 20;
    }
    Ok(out)
}

/// A view as text, as the engine's replay reads a capture's slots: a buffer's
/// format in word 0, its dimension in word 1 (1: a buffer), the first element
/// in word 4, the count in word 6, the stride in word 8 and the flags in
/// word 9; a texture's size in words 4 to 7.
pub fn view_text(capture: &Capture, s: &Slot) -> String {
    let res = |id: u32| match capture.resource(id) {
        None => format!("#{id}"),
        Some(r) if r.is_buffer() => format!("#{id} '{}' {} bytes", r.name, r.desc.width),
        Some(r) => format!("#{id} '{}' {}x{}x{} f{}", r.name, r.desc.width, r.desc.height, r.desc.depth, r.desc.format),
    };
    let kind = ["empty", "cbv", "srv", "uav", "sampler", "rtv", "dsv"].get(s.kind as usize).copied().unwrap_or("?");
    match s.kind {
        slot::EMPTY => "never written".into(),
        slot::CBV => format!("cbv {} +{:#x} size {:#x}", res(s.res), s.address(), s.word(2)),
        slot::SAMPLER => format!(
            "sampler filter {:#x} address {} {} {} bias {} compare {} lod {}..{}",
            s.word(0),
            s.word(1),
            s.word(2),
            s.word(3),
            s.word(4),
            s.word(5),
            s.word(6),
            s.word(7)
        ),
        _ if s.described == 0 => format!("{kind} of all: {}", res(s.res)),
        slot::SRV | slot::UAV if s.word(1) == 1 => format!(
            "{kind} f{} first {} count {} stride {} flags {}: {}",
            s.word(0),
            s.word(4),
            s.word(6),
            s.word(8),
            s.word(9),
            res(s.res)
        ),
        _ => format!("{kind} f{} dim {} [{} {} {} {}]: {}", s.word(0), s.word(1), s.word(4), s.word(5), s.word(6), s.word(7), res(s.res)),
    }
}

fn va_text(capture: &Capture, kind: u8, va: Va) -> String {
    let what = match kind {
        slot::CBV => "cbv",
        slot::SRV => "srv",
        slot::UAV => "uav",
        _ => "view",
    };
    match va {
        Va::Null => format!("{what} null"),
        Va::At { res, offset } => match capture.resource(res) {
            Some(r) => format!("{what} #{} '{}' +{offset:#x} ({} bytes)", res, r.name, r.desc.width),
            None => format!("{what} #{res} +{offset:#x}"),
        },
        Va::Unknown { address } => format!("{what} at {address:#x}, in no buffer of the capture"),
    }
}

/// Where a descriptor the program reads lies: the view of it, when the draw
/// bound what it needs.
pub fn resolve_used(capture: &Capture, draw: &Draw, program: &NativeProgram, u: &UsedResource) -> String {
    let graphics = !draw.state.compute;
    let bound = draw.state.binds.get(&(graphics, u.slot as u32));
    match u.root {
        RootType::Table if matches!(bound, Some(Bind::Constants(_))) => {
            // The host passes this parameter's descriptors by heap address
            // (dynamic resources) in its constants: a descriptor is 32 bytes.
            // Which of them a register is takes the engine's own reading.
            let Some(Bind::Constants(values)) = bound else { unreachable!() };
            let base = values.iter().find(|v| **v & 31 == 0 && (**v >> 5) >= 64).map(|v| v >> 5);
            match base {
                Some(slot) => format!(
                    "parameter {}: descriptors by heap address, from slot {slot} of heap {} (`victory replay --flow` lists them)",
                    u.slot, draw.state.heap
                ),
                None => format!("parameter {} is bound as constants", u.slot),
            }
        }
        RootType::Table => {
            let Some(Bind::Table { heap, slot }) = bound else {
                return format!("parameter {} is not bound as a table", u.slot);
            };
            // The range of the table the register is in, and its place in it.
            // Ranges of different kinds can start at the same register number,
            // so the one whose view is of the kind the shader reads is taken.
            let wanted = match u.kind {
                ResourceType::Srv => slot::SRV,
                ResourceType::Cbv => slot::CBV,
                ResourceType::Uav => slot::UAV,
                ResourceType::Sampler => slot::SAMPLER,
                ResourceType::Other(_) => 0,
            };
            let mut best: Option<(u32, u32, Slot)> = None;
            for range in program
                .layout
                .iter()
                .filter(|p| matches!(p.root, RootType::Table) && p.slot == u.slot && p.base_register <= u.lower_bound)
            {
                let at = slot + range.table_offset_dwords / 4 + (u.lower_bound - range.base_register);
                let view = capture.slot_at(*heap, at, draw.submit);
                let keep = match &best {
                    None => true,
                    Some((_, was, was_view)) => {
                        let fits = view.kind == wanted;
                        let fitted = was_view.kind == wanted;
                        (fits && !fitted) || (fits == fitted && range.base_register > *was)
                    }
                };
                if keep {
                    best = Some((at, range.base_register, view));
                }
            }
            match best {
                Some((at, _, view)) => format!("parameter {}: heap {heap} slot {at}: {}", u.slot, view_text(capture, &view)),
                None => format!("parameter {}: no range of its table holds register {}", u.slot, u.lower_bound),
            }
        }
        RootType::Descriptor => match bound {
            Some(Bind::View { kind, va }) => format!("parameter {}: {}", u.slot, va_text(capture, *kind, *va)),
            _ => format!("parameter {} is not bound as a view", u.slot),
        },
        RootType::Constants => match bound {
            Some(Bind::Constants(values)) => format!("parameter {}: {} dwords: {:?}", u.slot, values.len(), values),
            _ => format!("parameter {} is not bound as constants", u.slot),
        },
        other => format!("parameter {}: {other:?}", u.slot),
    }
}

/// The title's own listing of the code blobs of a pipeline, by the hash the
/// runtime names each by. A capture holds the translated code, so the
/// container comes from the shader index.
fn container_of(names: &Names, hash16: &str) -> Result<Vec<u8>> {
    let row = names.get(hash16).with_context(|| format!("shader {hash16} is not in the shader index"))?;
    row.container()
}

/// Everything known of a draw's bindings, as text.
pub fn report(capture: &Capture, draw: &Draw, names: &Names) -> Result<String> {
    let mut out = String::new();
    out.push_str(&format!("draw {}  {}  pipeline {}", draw.at(), draw.kind().name(), draw.state.pso));
    if let Some(p) = capture.pipeline(draw.state.pso) {
        out.push_str(&format!("  {:?}", p.name));
    }
    out.push('\n');
    let shaders = crate::draws::shader_hashes(capture, capture.pipeline(draw.state.pso).context("the pipeline is not in the capture")?);
    out.push_str("shaders\n");
    for (stage, hash) in &shaders {
        out.push_str(&format!("  {stage} {hash}  {}\n", names.label(hash)));
    }

    out.push_str(&format!("root signature {}\n", draw.state.root));
    match capture.root(draw.state.root) {
        Some(blob) if container_parts(blob).is_some() => {
            let parts: Vec<String> = container_parts(blob).unwrap_or_default().iter().map(|(name, size)| format!("{name} {size} B")).collect();
            out.push_str(&format!("  the title's container: {}; its parameters are told by the shaders below\n", parts.join(", ")));
        }
        Some(blob) => match parse_root(blob) {
            Ok(params) => {
            for (i, p) in params.iter().enumerate() {
                let visibility = ["all", "vertex", "hull", "domain", "geometry", "pixel", "amplification", "mesh"][(p.visibility as usize).min(7)];
                match p.kind {
                    0 => {
                        let ranges: Vec<String> = p
                            .ranges
                            .iter()
                            .map(|r| {
                                let what = ["srv", "sampler", "cbv", "uav"][r.kind as usize];
                                let space = if r.space == 0 { String::new() } else { format!(" space {}", r.space) };
                                format!("{what} {}{}.. ({} at {}{space})", ["t", "s", "b", "u"][r.kind as usize], r.register, r.count, r.offset)
                            })
                            .collect();
                        out.push_str(&format!("  [{i}] table ({visibility}): {}\n", ranges.join(", ")));
                    }
                    1 => out.push_str(&format!("  [{i}] constants ({visibility}): b{} space {}: {} dwords\n", p.register, p.space, p.values)),
                    k => out.push_str(&format!(
                        "  [{i}] root {} ({visibility}): {} register {} space {}\n",
                        ["?", "?", "cbv", "srv", "uav"][k as usize],
                        ["?", "?", "b", "t", "u"][k as usize],
                        p.register,
                        p.space
                    )),
                }
            }
        }
            Err(e) => out.push_str(&format!("  unreadable: {e}\n")),
        },
        None => out.push_str("  not in the capture\n"),
    }

    out.push_str("bound\n");
    for ((graphics, param), bind) in &draw.state.binds {
        let side = if *graphics { "graphics" } else { "compute" };
        match bind {
            Bind::Constants(values) => out.push_str(&format!("  [{param}] {side} constants: {values:x?}\n")),
            Bind::View { kind, va } => out.push_str(&format!("  [{param}] {side} root {}\n", va_text(capture, *kind, *va))),
            Bind::Table { heap, slot } => {
                out.push_str(&format!("  [{param}] {side} table: heap {heap} from slot {slot}\n"));
                let mut shown = 0;
                let mut at = *slot;
                while shown < 24 {
                    let view = capture.slot_at(*heap, at, draw.submit);
                    if view.kind == slot::EMPTY {
                        break;
                    }
                    out.push_str(&format!("    slot {at}: {}\n", view_text(capture, &view)));
                    shown += 1;
                    at += 1;
                }
                if shown == 24 {
                    out.push_str("    ...\n");
                }
            }
        }
    }
    if !draw.state.vertex_buffers.is_empty() {
        out.push_str("vertex buffers\n");
        for (i, (va, size, stride)) in &draw.state.vertex_buffers {
            out.push_str(&format!("  slot {i}: {} size {size} stride {stride}\n", va_text(capture, slot::SRV, *va)));
        }
    }
    if let Some((va, size, format)) = draw.state.index_buffer {
        out.push_str(&format!("index buffer: {} size {size} format {format}\n", va_text(capture, slot::SRV, va)));
    }
    out.push_str(&format!("targets: {}\n", draw.state.targets.iter().map(|s| view_text(capture, s)).collect::<Vec<_>>().join("; ")));
    if let Some(d) = &draw.state.depth {
        out.push_str(&format!("depth: {}\n", view_text(capture, d)));
    }

    out.push_str("what the shaders read\n");
    for (stage, hash) in &shaders {
        let bytes = match container_of(names, hash) {
            Ok(bytes) => bytes,
            Err(e) => {
                out.push_str(&format!("  {stage} {hash}: {e:#}\n"));
                continue;
            }
        };
        let container = Container::parse(&bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
        let part = container.part(FourCC::DXIL).or(container.part(FourCC::ACCC));
        let programs = match part.map(|p| native_programs(p.data)) {
            Some(Ok(list)) => list,
            Some(Err(e)) => {
                out.push_str(&format!("  {stage} {hash}: native programs unreadable: {e}\n"));
                continue;
            }
            None => Vec::new(),
        };
        for program in &programs {
            out.push_str(&format!("  {stage} {hash}: {:?} program, {} bytes\n", program.stage, program.code.len()));
            for u in &program.used {
                out.push_str(&format!(
                    "    {:?} {:?} register {}: {}\n",
                    u.kind,
                    u.root,
                    u.lower_bound,
                    resolve_used(capture, draw, program, u)
                ));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A root signature of one constants parameter and one table of two
    /// ranges, as `D3D12SerializeRootSignature` writes version 1.
    fn root() -> Vec<u8> {
        let mut b = Vec::new();
        let put = |b: &mut Vec<u8>, v: u32| b.extend_from_slice(&v.to_le_bytes());
        put(&mut b, 1); // version
        put(&mut b, 2); // parameters
        put(&mut b, 20); // where they start
        put(&mut b, 0); // static samplers
        put(&mut b, 0);
        // [0] constants: b0, space 0, 4 dwords.
        put(&mut b, 1);
        put(&mut b, 0);
        put(&mut b, 0);
        put(&mut b, 0);
        put(&mut b, 4);
        // [1] table: two ranges at 60. Every parameter is 20 bytes whatever
        // its kind, so the table's two words are followed by four unused ones.
        put(&mut b, 0);
        put(&mut b, 0);
        put(&mut b, 2);
        put(&mut b, 60);
        put(&mut b, 0);
        // range 0: 8 CBVs from b0 at 0; range 1: 16 SRVs from t0 at 8.
        put(&mut b, 2);
        put(&mut b, 8);
        put(&mut b, 0);
        put(&mut b, 0);
        put(&mut b, 0);
        put(&mut b, 0);
        put(&mut b, 16);
        put(&mut b, 0);
        put(&mut b, 0);
        put(&mut b, 8);
        b
    }

    #[test]
    fn a_root_signature_reads_back_as_its_parameters() {
        let params = parse_root(&root()).unwrap();
        assert_eq!(params.len(), 2);
        assert_eq!((params[0].kind, params[0].register, params[0].values), (1, 0, 4));
        assert_eq!(params[1].kind, 0);
        assert_eq!(params[1].ranges.len(), 2);
        assert_eq!((params[1].ranges[0].kind, params[1].ranges[0].count, params[1].ranges[0].offset), (2, 8, 0));
        assert_eq!((params[1].ranges[1].kind, params[1].ranges[1].count, params[1].ranges[1].offset), (0, 16, 8));
        assert!(parse_root(&[9, 0, 0, 0]).is_err());
        assert!(parse_root(&root()[..30]).is_err());
    }

    #[test]
    fn a_containers_parts_are_listed_and_it_is_not_a_serialised_signature() {
        // A DXBC container of one part "RTS0" of 8 bytes.
        let mut b = Vec::new();
        b.extend_from_slice(b"DXBC");
        b.extend_from_slice(&[0; 16]);
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&52u32.to_le_bytes()); // total size
        b.extend_from_slice(&1u32.to_le_bytes()); // one part
        b.extend_from_slice(&36u32.to_le_bytes()); // where it starts: after the table of offsets
        b.extend_from_slice(b"RTS0");
        b.extend_from_slice(&8u32.to_le_bytes());
        b.extend_from_slice(&[0; 8]);
        assert_eq!(container_parts(&b), Some(vec![("RTS0".to_owned(), 8)]));
        // The title keeps its root signatures this way; they do not parse as
        // the host's serialised form, whose first word is a version.
        assert!(parse_root(&b).is_err());
        assert_eq!(container_parts(&root()), None);
    }
}
