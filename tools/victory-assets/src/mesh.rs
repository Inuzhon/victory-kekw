//! The geometry of a draw that binds its vertices the classic way: its input
//! layout, vertex buffers and index buffer, as numbers.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};

use crate::capture::{Capture, Cmd, Part, Va};
use crate::draws::Draw;

/// An element of the input layout, and the buffer it is read from.
#[derive(Clone, Debug)]
pub struct Element {
    pub semantic: String,
    pub index: u32,
    pub format: i32,
    pub slot: u32,
    pub offset: u32,
    pub per_instance: bool,
    /// Resource, offset in it, size bound, stride.
    pub buffer: Option<(u32, u64, u32, u32)>,
}

/// A draw's geometry, as glTF wants it, and what it was read from.
#[derive(Clone, Debug, Default)]
pub struct Geometry {
    pub positions: Vec<[f32; 3]>,
    pub normals: Option<Vec<[f32; 3]>>,
    pub tangents: Option<Vec<[f32; 4]>>,
    /// By semantic index.
    pub uvs: Vec<(u32, Vec<[f32; 2]>)>,
    pub colors: Option<Vec<[f32; 4]>>,
    pub indices: Vec<u32>,
    /// The glTF primitive mode (4: triangles).
    pub mode: u32,
    pub elements: Vec<Element>,
    /// Resource, offset in it, size bound, format.
    pub index_buffer: Option<(u32, u64, u32, i32)>,
    pub notes: Vec<String>,
}

/// `D3D12_PRIMITIVE_TOPOLOGY` as a glTF primitive mode; a strip of triangles
/// is turned into a list (4). `None`: not a mode glTF has.
fn mode(topology: i32) -> Option<u32> {
    Some(match topology {
        0 | 3 => 4,
        1 => 0,
        2 => 1,
        4 => 4,
        5 => 3,
        6 => 6,
        _ => return None,
    })
}

/// The name of a `DXGI_FORMAT` as far as vertex formats go.
pub fn format_name(format: i32) -> String {
    let name = match format {
        2 => "R32G32B32A32_FLOAT",
        3 => "R32G32B32A32_UINT",
        4 => "R32G32B32A32_SINT",
        6 => "R32G32B32_FLOAT",
        7 => "R32G32B32_UINT",
        8 => "R32G32B32_SINT",
        10 => "R16G16B16A16_FLOAT",
        11 => "R16G16B16A16_UNORM",
        12 => "R16G16B16A16_UINT",
        13 => "R16G16B16A16_SNORM",
        14 => "R16G16B16A16_SINT",
        16 => "R32G32_FLOAT",
        17 => "R32G32_UINT",
        18 => "R32G32_SINT",
        24 => "R10G10B10A2_UNORM",
        25 => "R10G10B10A2_UINT",
        26 => "R11G11B10_FLOAT",
        28 => "R8G8B8A8_UNORM",
        29 => "R8G8B8A8_UNORM_SRGB",
        30 => "R8G8B8A8_UINT",
        31 => "R8G8B8A8_SNORM",
        32 => "R8G8B8A8_SINT",
        34 => "R16G16_FLOAT",
        35 => "R16G16_UNORM",
        36 => "R16G16_UINT",
        37 => "R16G16_SNORM",
        38 => "R16G16_SINT",
        41 => "R32_FLOAT",
        42 => "R32_UINT",
        43 => "R32_SINT",
        49 => "R8G8_UNORM",
        50 => "R8G8_UINT",
        51 => "R8G8_SNORM",
        52 => "R8G8_SINT",
        54 => "R16_FLOAT",
        55 => "R16_UNORM",
        56 => "R16_UINT",
        57 => "R16_SNORM",
        58 => "R16_SINT",
        60 => "R8_UNORM",
        61 => "R8_UINT",
        62 => "R8_SNORM",
        63 => "R8_SINT",
        67 => "R9G9B9E5_SHAREDEXP",
        _ => return format!("format {format}"),
    };
    name.to_owned()
}

/// The size of a vertex in a `DXGI_FORMAT`, when it is one we read.
pub fn format_size(format: i32) -> Option<usize> {
    Some(match format {
        2..=4 => 16,
        6..=8 => 12,
        10..=14 | 16..=18 => 8,
        24..=26 | 28..=32 | 34..=38 | 41..=43 | 67 => 4,
        49..=52 | 54..=58 => 2,
        60..=63 => 1,
        _ => return None,
    })
}

/// An IEEE half.
fn half(b: &[u8]) -> f32 {
    let h = u16::from_le_bytes([b[0], b[1]]);
    let m = (h & 1023) as f32 / 1024.0;
    let value = match h >> 10 & 31 {
        0 => m * 2f32.powi(-14),
        31 if m > 0.0 => f32::NAN,
        31 => f32::INFINITY,
        e => (1.0 + m) * 2f32.powi(e as i32 - 15),
    };
    if h >> 15 == 1 { -value } else { value }
}

/// A float of five exponent bits and `bits` of mantissa, without a sign.
fn small(v: u32, bits: u32) -> f32 {
    let m = (v & ((1 << bits) - 1)) as f32 / (1u32 << bits) as f32;
    match v >> bits & 31 {
        0 => m * 2f32.powi(-14),
        31 if m > 0.0 => f32::NAN,
        31 => f32::INFINITY,
        e => (1.0 + m) * 2f32.powi(e as i32 - 15),
    }
}

/// A vertex attribute's four components as floats; missing ones are 0, 0, 0, 1.
pub fn read_format(format: i32, b: &[u8]) -> Option<[f32; 4]> {
    let n = format_size(format)?;
    let b = b.get(..n)?;
    let f = |i: usize| f32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().expect("4 bytes"));
    let u = |i: usize| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().expect("4 bytes"));
    let s = |i: usize| i32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().expect("4 bytes"));
    let h = |i: usize| half(&b[i * 2..i * 2 + 2]);
    let u16at = |i: usize| f32::from(u16::from_le_bytes(b[i * 2..i * 2 + 2].try_into().expect("2 bytes")));
    let i16at = |i: usize| f32::from(i16::from_le_bytes(b[i * 2..i * 2 + 2].try_into().expect("2 bytes")));
    let un = |i: usize| u16at(i) / 65535.0;
    let sn = |i: usize| (i16at(i) / 32767.0).max(-1.0);
    let u8at = |i: usize| f32::from(b[i]);
    let i8at = |i: usize| f32::from(b[i] as i8);
    let un8 = |i: usize| u8at(i) / 255.0;
    let sn8 = |i: usize| (i8at(i) / 127.0).max(-1.0);
    Some(match format {
        2 => [f(0), f(1), f(2), f(3)],
        3 => [u(0) as f32, u(1) as f32, u(2) as f32, u(3) as f32],
        4 => [s(0) as f32, s(1) as f32, s(2) as f32, s(3) as f32],
        6 => [f(0), f(1), f(2), 1.0],
        7 => [u(0) as f32, u(1) as f32, u(2) as f32, 1.0],
        8 => [s(0) as f32, s(1) as f32, s(2) as f32, 1.0],
        10 => [h(0), h(1), h(2), h(3)],
        11 => [un(0), un(1), un(2), un(3)],
        12 => [u16at(0), u16at(1), u16at(2), u16at(3)],
        13 => [sn(0), sn(1), sn(2), sn(3)],
        14 => [i16at(0), i16at(1), i16at(2), i16at(3)],
        16 => [f(0), f(1), 0.0, 1.0],
        17 => [u(0) as f32, u(1) as f32, 0.0, 1.0],
        18 => [s(0) as f32, s(1) as f32, 0.0, 1.0],
        24 | 25 => {
            let v = u(0);
            let (r, g, b) = (v & 1023, v >> 10 & 1023, v >> 20 & 1023);
            if format == 24 {
                [r as f32 / 1023.0, g as f32 / 1023.0, b as f32 / 1023.0, (v >> 30) as f32 / 3.0]
            } else {
                [r as f32, g as f32, b as f32, (v >> 30) as f32]
            }
        }
        26 => {
            let v = u(0);
            [small(v & 2047, 6), small(v >> 11 & 2047, 6), small(v >> 22, 5), 1.0]
        }
        28 | 29 => [un8(0), un8(1), un8(2), un8(3)],
        30 => [u8at(0), u8at(1), u8at(2), u8at(3)],
        31 => [sn8(0), sn8(1), sn8(2), sn8(3)],
        32 => [i8at(0), i8at(1), i8at(2), i8at(3)],
        34 => [h(0), h(1), 0.0, 1.0],
        35 => [un(0), un(1), 0.0, 1.0],
        36 => [u16at(0), u16at(1), 0.0, 1.0],
        37 => [sn(0), sn(1), 0.0, 1.0],
        38 => [i16at(0), i16at(1), 0.0, 1.0],
        41 => [f(0), 0.0, 0.0, 1.0],
        42 => [u(0) as f32, 0.0, 0.0, 1.0],
        43 => [s(0) as f32, 0.0, 0.0, 1.0],
        49 => [un8(0), un8(1), 0.0, 1.0],
        50 => [u8at(0), u8at(1), 0.0, 1.0],
        51 => [sn8(0), sn8(1), 0.0, 1.0],
        52 => [i8at(0), i8at(1), 0.0, 1.0],
        54 => [h(0), 0.0, 0.0, 1.0],
        55 => [un(0), 0.0, 0.0, 1.0],
        56 => [u16at(0), 0.0, 0.0, 1.0],
        57 => [sn(0), 0.0, 0.0, 1.0],
        58 => [i16at(0), 0.0, 0.0, 1.0],
        60 => [un8(0), 0.0, 0.0, 1.0],
        61 => [u8at(0), 0.0, 0.0, 1.0],
        62 => [sn8(0), 0.0, 0.0, 1.0],
        63 => [i8at(0), 0.0, 0.0, 1.0],
        67 => {
            let v = u(0);
            let scale = 2f32.powi((v >> 27) as i32 - 24);
            [(v & 511) as f32 * scale, (v >> 9 & 511) as f32 * scale, (v >> 18 & 511) as f32 * scale, 1.0]
        }
        _ => return None,
    })
}

/// Triangles of a list or a strip, without those that name a vertex the
/// buffers do not have; how many were left out.
fn triangles(indices: &[u32], vertices: usize, strip: bool) -> (Vec<u32>, usize) {
    let mut out = Vec::with_capacity(indices.len());
    let mut left = 0;
    let push = |a: u32, b: u32, c: u32, out: &mut Vec<u32>, left: &mut usize| {
        if (a as usize) < vertices && (b as usize) < vertices && (c as usize) < vertices {
            out.extend_from_slice(&[a, b, c]);
        } else {
            *left += 1;
        }
    };
    if strip {
        for (i, w) in indices.windows(3).enumerate() {
            // Every other triangle of a strip winds the other way.
            if i % 2 == 0 {
                push(w[0], w[1], w[2], &mut out, &mut left);
            } else {
                push(w[1], w[0], w[2], &mut out, &mut left);
            }
        }
    } else {
        for w in indices.as_chunks::<3>().0 {
            push(w[0], w[1], w[2], &mut out, &mut left);
        }
        left += indices.len() % 3;
    }
    (out, left)
}

/// The geometry of a draw (`call`: which call of an indirect one), read from
/// the capture. Only the first instance is read.
pub fn export(capture: &Capture, draw: &Draw, call: u32) -> Result<Geometry> {
    let (vertices, first_vertex, indexed, first_index, base, instances) = match draw.cmd {
        Cmd::Draw { vertices, instances, first, .. } => (vertices, first, None, 0, 0, instances),
        Cmd::DrawIndexed { indices, instances, first, base, .. } => (0, 0, Some(indices), first, base, instances),
        Cmd::Indirect { .. } => {
            let what = crate::draws::indirect(capture, draw)?;
            let args = crate::draws::indirect_args(capture, draw, call)?;
            match what.args.first() {
                Some(0) => (args[0], args[2], None, 0, 0, args[1]),
                Some(1) => (0, 0, Some(args[0]), args[2], args[3] as i32, args[1]),
                other => bail!("{} runs {:?}, which names no vertices", draw.at(), other),
            }
        }
        _ => bail!("{} runs no vertex stage with an input layout", draw.at()),
    };
    let pipeline = capture.pipeline(draw.state.pso).with_context(|| format!("pipeline {} is not in the capture", draw.state.pso))?;
    let elements: Vec<(String, [u32; 6])> = pipeline
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::Layout { elements } => Some(elements.clone()),
            _ => None,
        })
        .next()
        .with_context(|| {
            format!(
                "pipeline {} has no input layout: its shaders fetch their own vertices; see `capture probe --draw {}`",
                draw.state.pso,
                draw.at()
            )
        })?;

    let mut notes = Vec::new();
    if instances > 1 {
        notes.push(format!("{instances} instances: only the first is exported"));
    }
    let mut geometry = Geometry { mode: 4, ..Geometry::default() };
    let strip = draw.state.topology == 4;
    match mode(draw.state.topology) {
        Some(m) => geometry.mode = m,
        None => notes.push(format!("topology {} is not one glTF has: read as triangles", draw.state.topology)),
    }

    // The buffers, read whole once each.
    let mut whole: HashMap<u32, Vec<u8>> = HashMap::new();
    let bytes_of = |res: u32, whole: &mut HashMap<u32, Vec<u8>>| -> Result<Vec<u8>> {
        if let Some(b) = whole.get(&res) {
            return Ok(b.clone());
        }
        let b = capture.buffer(res, Some((draw.place, draw.command)))?;
        whole.insert(res, b.clone());
        Ok(b)
    };

    // The indices, first: they say how many vertices are needed.
    let mut raw_indices = Vec::new();
    if let Some(count) = indexed {
        let Some((va, size, format)) = draw.state.index_buffer else {
            bail!("{} draws indices without an index buffer", draw.at());
        };
        let Va::At { res, offset } = va else {
            bail!("{}: the index buffer's address is not in the capture", draw.at());
        };
        let width = match format {
            57 => 2,
            42 => 4,
            other => bail!("{}: index format {other} is neither 16 nor 32 bits", draw.at()),
        };
        let all = bytes_of(res, &mut whole)?;
        let start = offset as usize + first_index as usize * width;
        let end = start + count as usize * width;
        let part = all.get(start..end).with_context(|| format!("{}: the indices lie outside their buffer", draw.at()))?;
        for i in part.chunks_exact(width) {
            let index = if width == 2 { u32::from(u16::from_le_bytes([i[0], i[1]])) } else { u32::from_le_bytes(i.try_into().expect("4 bytes")) };
            raw_indices.push((index as i64 + base as i64).max(0) as u32);
        }
        geometry.index_buffer = Some((res, offset, size, format));
    }
    // An indexed draw names its vertices by index: the buffers decide how many there are.
    let mut count = if indexed.is_some() { raw_indices.iter().copied().max().map_or(0, |m| m as usize + 1) } else { vertices as usize };
    // And no buffer holds more than its bound size says: a vertex starts at
    // its element's offset and needs the element's size.
    let mut room = usize::MAX;
    for (_, e) in &elements {
        if e[4] == 1 {
            continue;
        }
        let Some(width) = format_size(e[1] as i32) else { continue };
        if let Some((Va::At { .. }, size, stride)) = draw.state.vertex_buffers.get(&e[2]) {
            let (size, offset, stride) = (*size as usize, e[3] as usize, (*stride).max(1) as usize);
            let fits = if size >= offset + width { (size - offset - width) / stride + 1 } else { 0 };
            room = room.min(fits);
        }
    }
    if count > room {
        notes.push(format!("the draw names {count} vertices, the buffers hold {room}"));
        count = room;
    }

    // The elements, each from its buffer.
    for (name, e) in &elements {
        let (index, format, slot, offset, class, _) = (e[0], e[1] as i32, e[2], e[3], e[4], e[5]);
        let per_instance = class == 1;
        let buffer = match draw.state.vertex_buffers.get(&slot) {
            Some((Va::At { res, offset }, size, stride)) => Some((*res, *offset, *size, *stride)),
            Some((Va::Null, ..)) | None => None,
            Some((Va::Unknown { address }, ..)) => {
                notes.push(format!("{name}{index}: the address {address:#x} of its buffer is not in the capture"));
                None
            }
        };
        geometry.elements.push(Element { semantic: name.clone(), index, format, slot, offset, per_instance, buffer });
        let Some((res, at, size, stride)) = buffer else {
            notes.push(format!("{name}{index}: input slot {slot} has no buffer"));
            continue;
        };
        if format_size(format).is_none() {
            notes.push(format!("{name}{index}: {} is not read", format_name(format)));
            continue;
        }
        let all = bytes_of(res, &mut whole)?;
        let semantic = name.to_ascii_uppercase();
        let wanted = matches!(semantic.as_str(), "POSITION" | "NORMAL" | "TANGENT" | "TEXCOORD" | "COLOR");
        if !wanted {
            notes.push(format!("{name}{index} is left out of the glTF file"));
            continue;
        }
        let first = if per_instance { 0 } else { first_vertex as usize };
        let mut values = Vec::with_capacity(count);
        let mut short = 0;
        for v in 0..count {
            let start = at as usize + (first + v) * stride as usize + offset as usize;
            match all.get(start..).and_then(|b| read_format(format, b)) {
                Some(x) => values.push(x),
                None => {
                    short += 1;
                    values.push([0.0, 0.0, 0.0, 1.0]);
                }
            }
        }
        if short > 0 {
            notes.push(format!("{name}{index}: {short} vertices lie outside the {} bytes bound", size));
        }
        match semantic.as_str() {
            "POSITION" => geometry.positions = values.iter().map(|x| [x[0], x[1], x[2]]).collect(),
            "NORMAL" => {
                geometry.normals = Some(
                    values
                        .iter()
                        .map(|x| {
                            let len = (x[0] * x[0] + x[1] * x[1] + x[2] * x[2]).sqrt();
                            if len > 0.0 { [x[0] / len, x[1] / len, x[2] / len] } else { [0.0, 0.0, 0.0] }
                        })
                        .collect(),
                )
            }
            "TANGENT" => geometry.tangents = Some(values.iter().map(|x| [x[0], x[1], x[2], x[3]]).collect()),
            "TEXCOORD" => geometry.uvs.push((index, values.iter().map(|x| [x[0], x[1]]).collect())),
            "COLOR" => geometry.colors = Some(values.iter().map(|x| [x[0], x[1], x[2], x[3]]).collect()),
            _ => {}
        }
    }
    geometry.uvs.sort_by_key(|(i, _)| *i);
    if geometry.positions.is_empty() {
        bail!("{}: the layout has no POSITION", draw.at());
    }

    if indexed.is_some() {
        if geometry.mode == 4 {
            let (list, left) = triangles(&raw_indices, count, strip);
            if left > 0 {
                notes.push(format!("{left} triangles name vertices the buffers do not have and are left out"));
            }
            geometry.indices = list;
        } else {
            let bad = raw_indices.iter().filter(|i| (**i as usize) >= count).count();
            if bad > 0 {
                notes.push(format!("{bad} indices name vertices the buffers do not have"));
            }
            geometry.indices = raw_indices;
        }
    } else {
        geometry.indices = (0..count as u32).collect();
    }
    geometry.notes = notes;
    Ok(geometry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::tests::{buffer, write};
    use crate::capture::{Pipeline, Submit};
    use crate::draws::draw_at;

    /// Four vertices of 32 bytes: position (3 floats), uv (2 floats), colour
    /// (4 bytes), 8 bytes to spare; and 16-bit indices.
    fn scene(dir: &std::path::Path, topology: i32, indices: &[u16]) -> crate::capture::Capture {
        let mut vb = Vec::new();
        for i in 0..4u32 {
            for x in [i as f32, 0.0, 0.0] {
                vb.extend_from_slice(&x.to_le_bytes());
            }
            for x in [i as f32, 1.0] {
                vb.extend_from_slice(&x.to_le_bytes());
            }
            vb.extend_from_slice(&[255, 0, 0, 255]);
            vb.extend_from_slice(&[0; 8]);
        }
        let ib: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
        let pipeline = Pipeline {
            id: 7,
            parts: vec![Part::Layout {
                elements: vec![
                    ("POSITION".into(), [0, 6, 0, 0, 0, 0]),
                    ("TEXCOORD".into(), [0, 16, 0, 12, 0, 0]),
                    ("COLOR".into(), [0, 28, 0, 20, 0, 0]),
                ],
            }],
            name: "vertex 0123456789abcdef".into(),
        };
        let lists = [vec![
            Cmd::Pipeline { pso: 7 },
            Cmd::VertexBuffers { start: 0, count: 1, views: Some(vec![(Va::At { res: 1, offset: 0 }, 128, 32)]) },
            Cmd::IndexBuffer { view: Some((Va::At { res: 2, offset: 0 }, ib.len() as u32, 57)) },
            Cmd::Topology { kind: topology },
            Cmd::DrawIndexed { indices: indices.len() as u32, instances: 1, first: 0, base: 0, first_instance: 0 },
        ]];
        let submits = [Submit { frame: 0, lists: vec![0], deltas: Vec::new(), views: Vec::new() }];
        let path = write(dir, &[buffer(1, 128, "vb"), buffer(2, 64, "ib")], &lists, &submits, &[(1, 0, vb), (2, 0, ib)], &[], &[pipeline]);
        Capture::open(&path).unwrap()
    }

    #[test]
    fn an_indexed_draw_reads_its_buffers_through_its_layout() {
        let dir = std::env::temp_dir().join(format!("victory-assets-mesh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let capture = scene(&dir, 3, &[0, 1, 2, 2, 1, 3]);
        let draw = draw_at(&capture, "0:4").unwrap();
        let g = export(&capture, &draw, 0).unwrap();
        assert_eq!(g.positions, vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0], [3.0, 0.0, 0.0]]);
        assert_eq!(g.uvs.len(), 1);
        assert_eq!(g.uvs[0].1, vec![[0.0, 1.0], [1.0, 1.0], [2.0, 1.0], [3.0, 1.0]]);
        assert_eq!(g.colors.as_ref().unwrap()[2], [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(g.indices, vec![0, 1, 2, 2, 1, 3]);
        assert_eq!(g.mode, 4);
        assert_eq!(g.index_buffer, Some((2, 0, 12, 57)));
        assert!(g.notes.is_empty(), "{:?}", g.notes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_strip_becomes_a_list_and_a_triangle_of_unknown_vertices_is_left_out() {
        let dir = std::env::temp_dir().join(format!("victory-assets-strip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // A strip 0,1,2,3: triangles (0,1,2) and (2,1,3) by winding; and one
        // that names vertex 9, which the buffer does not have.
        let capture = scene(&dir, 4, &[0, 1, 2, 3, 9]);
        let draw = draw_at(&capture, "0:4").unwrap();
        let g = export(&capture, &draw, 0).unwrap();
        assert_eq!(g.indices, vec![0, 1, 2, 2, 1, 3]);
        assert!(g.notes.iter().any(|n| n.starts_with("1 triangles name vertices")), "{:?}", g.notes);
        assert!(g.notes.iter().any(|n| n.starts_with("the draw names 10 vertices")), "{:?}", g.notes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn formats_read_as_their_components() {
        assert_eq!(read_format(6, &[0, 0, 0x80, 0x3f, 0, 0, 0, 0, 0, 0, 0, 0]), Some([1.0, 0.0, 0.0, 1.0]));
        assert_eq!(read_format(28, &[255, 128, 0, 255]), Some([1.0, 128.0 / 255.0, 0.0, 1.0]));
        assert_eq!(read_format(35, &[0, 0, 0xff, 0xff]), Some([0.0, 1.0, 0.0, 1.0]));
        assert_eq!(read_format(16, &[0, 0, 0, 0, 0, 0, 0, 0]), Some([0.0, 0.0, 0.0, 1.0]));
        // Half of 1.0 is 0x3C00.
        assert_eq!(read_format(34, &[0, 0x3c, 0, 0]), Some([1.0, 0.0, 0.0, 1.0]));
        // Too short for its format, and a format not read.
        assert_eq!(read_format(6, &[0; 8]), None);
        assert_eq!(read_format(70, &[0; 16]), None);
    }
}
