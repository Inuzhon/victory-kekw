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
