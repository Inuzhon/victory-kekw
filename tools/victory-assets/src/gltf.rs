//! A binary glTF (`.glb`) of one mesh: its positions and what else it has.

use std::path::Path;

use anyhow::{Context, Result};

use crate::json;

/// One mesh as glTF wants it. Every attribute has as many elements as there
/// are positions.
#[derive(Clone, Debug, Default)]
pub struct Mesh {
    pub name: String,
    pub positions: Vec<[f32; 3]>,
    pub normals: Option<Vec<[f32; 3]>>,
    pub tangents: Option<Vec<[f32; 4]>>,
    /// By semantic index: `TEXCOORD_0`, `TEXCOORD_1`, ...
    pub uvs: Vec<Vec<[f32; 2]>>,
    pub colors: Option<Vec<[f32; 4]>>,
    pub indices: Vec<u32>,
    /// The glTF primitive mode (4: triangles).
    pub mode: u32,
    /// What the file cannot hold; written as the mesh's `extras`.
    pub extras: String,
}

const ARRAY_BUFFER: u32 = 34962;
const ELEMENT_ARRAY_BUFFER: u32 = 34963;
const FLOAT: u32 = 5126;
const UNSIGNED_SHORT: u32 = 5123;
const UNSIGNED_INT: u32 = 5125;

struct Glb {
    bin: Vec<u8>,
    views: Vec<String>,
    accessors: Vec<String>,
}

impl Glb {
    fn view(&mut self, data: &[u8], target: u32) -> usize {
        while !self.bin.len().is_multiple_of(4) {
            self.bin.push(0);
        }
        let at = self.bin.len();
        self.bin.extend_from_slice(data);
        self.views.push(format!(
            "{{{}}}",
            [
                json::field("buffer", "0"),
                json::field("byteOffset", &at.to_string()),
                json::field("byteLength", &data.len().to_string()),
                json::field("target", &target.to_string()),
            ]
            .join(",")
        ));
        self.views.len() - 1
    }

    fn accessor(&mut self, data: &[u8], target: u32, component: u32, kind: &str, count: usize, minmax: Option<([f32; 3], [f32; 3])>) -> usize {
        let view = self.view(data, target);
        let mut fields = vec![
            json::field("bufferView", &view.to_string()),
            json::field("componentType", &component.to_string()),
            json::field("count", &count.to_string()),
            json::field("type", &json::string(kind)),
        ];
        if let Some((min, max)) = minmax {
            fields.push(json::field("min", &format!("[{},{},{}]", min[0], min[1], min[2])));
            fields.push(json::field("max", &format!("[{},{},{}]", max[0], max[1], max[2])));
        }
        self.accessors.push(format!("{{{}}}", fields.join(",")));
        self.accessors.len() - 1
    }
}

fn floats<const N: usize>(values: &[[f32; N]]) -> Vec<u8> {
    values.iter().flat_map(|v| v.iter().flat_map(|x| x.to_le_bytes())).collect()
}

/// Writes `mesh` as a `.glb` file. Positions keep their float values as they
/// are; a value that is not finite is written as zero (glTF has no other).
pub fn write(path: &Path, mesh: &Mesh) -> Result<()> {
    let count = mesh.positions.len();
    let finite = |mut data: Vec<u8>| -> Vec<u8> {
        for chunk in data.as_chunks_mut::<4>().0 {
            if !f32::from_le_bytes(*chunk).is_finite() {
                chunk.copy_from_slice(&0f32.to_le_bytes());
            }
        }
        data
    };
    let mut glb = Glb { bin: Vec::new(), views: Vec::new(), accessors: Vec::new() };
    let mut attributes = Vec::new();
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for p in &mesh.positions {
        for i in 0..3 {
            if p[i].is_finite() {
                min[i] = min[i].min(p[i]);
                max[i] = max[i].max(p[i]);
            }
        }
    }
    if count == 0 {
        min = [0.0; 3];
        max = [0.0; 3];
    }
    let a = glb.accessor(&finite(floats(&mesh.positions)), ARRAY_BUFFER, FLOAT, "VEC3", count, Some((min, max)));
    attributes.push(json::field("POSITION", &a.to_string()));
    if let Some(normals) = &mesh.normals {
        let a = glb.accessor(&finite(floats(normals)), ARRAY_BUFFER, FLOAT, "VEC3", normals.len(), None);
        attributes.push(json::field("NORMAL", &a.to_string()));
    }
    if let Some(tangents) = &mesh.tangents {
        let a = glb.accessor(&finite(floats(tangents)), ARRAY_BUFFER, FLOAT, "VEC4", tangents.len(), None);
        attributes.push(json::field("TANGENT", &a.to_string()));
    }
    for (i, uvs) in mesh.uvs.iter().enumerate() {
        let a = glb.accessor(&finite(floats(uvs)), ARRAY_BUFFER, FLOAT, "VEC2", uvs.len(), None);
        attributes.push(json::field(&format!("TEXCOORD_{i}"), &a.to_string()));
    }
    if let Some(colors) = &mesh.colors {
        let a = glb.accessor(&finite(floats(colors)), ARRAY_BUFFER, FLOAT, "VEC4", colors.len(), None);
        attributes.push(json::field("COLOR_0", &a.to_string()));
    }
    let (index_bytes, component) = if count <= 65535 {
        (mesh.indices.iter().flat_map(|i| (*i as u16).to_le_bytes()).collect::<Vec<u8>>(), UNSIGNED_SHORT)
    } else {
        (mesh.indices.iter().flat_map(|i| i.to_le_bytes()).collect::<Vec<u8>>(), UNSIGNED_INT)
    };
    let indices = glb.accessor(&index_bytes, ELEMENT_ARRAY_BUFFER, component, "SCALAR", mesh.indices.len(), None);

    let mut primitive = vec![
        json::field("attributes", &format!("{{{}}}", attributes.join(","))),
        json::field("indices", &indices.to_string()),
        json::field("mode", &mesh.mode.to_string()),
    ];
    if !mesh.extras.is_empty() {
        primitive.push(json::field("extras", &format!("{{{}}}", json::field("note", &json::string(&mesh.extras)))));
    }
    let document = format!(
        "{{{}}}",
        [
            json::field("asset", &format!("{{{},{}}}", json::field("version", &json::string("2.0")), json::field("generator", &json::string("victory-assets")))),
            json::field("scene", "0"),
            json::field("scenes", "[{\"nodes\":[0]}]"),
            json::field("nodes", &format!("[{{{},{}}}]", json::field("mesh", "0"), json::field("name", &json::string(&mesh.name)))),
            json::field(
                "meshes",
                &format!("[{{{},{}}}]", json::field("name", &json::string(&mesh.name)), json::field("primitives", &format!("[{{{}}}]", primitive.join(","))))
            ),
            json::field("accessors", &format!("[{}]", glb.accessors.join(","))),
            json::field("bufferViews", &format!("[{}]", glb.views.join(","))),
            json::field("buffers", &format!("[{{{}}}]", json::field("byteLength", &glb.bin.len().to_string()))),
        ]
        .join(",")
    );

    let mut json_chunk = document.into_bytes();
    while !json_chunk.len().is_multiple_of(4) {
        json_chunk.push(b' ');
    }
    while !glb.bin.len().is_multiple_of(4) {
        glb.bin.push(0);
    }
    let mut out = Vec::with_capacity(28 + json_chunk.len() + glb.bin.len());
    out.extend_from_slice(&0x4654_6C67u32.to_le_bytes()); // "glTF"
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&((28 + json_chunk.len() + glb.bin.len()) as u32).to_le_bytes());
    out.extend_from_slice(&(json_chunk.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes()); // "JSON"
    out.extend_from_slice(&json_chunk);
    out.extend_from_slice(&(glb.bin.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x004E_4942u32.to_le_bytes()); // "BIN\0"
    out.extend_from_slice(&glb.bin);
    std::fs::write(path, out).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests;
