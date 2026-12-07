use super::*;

#[test]
fn a_file_is_a_glb_of_the_mesh_it_was_given() {
    let dir = std::env::temp_dir().join(format!("victory-assets-glb-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mesh.glb");
    let mesh = Mesh {
        name: "a mesh".into(),
        positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 2.0, 0.0], [f32::NAN, 0.0, 0.0]],
        normals: Some(vec![[0.0, 0.0, 1.0]; 4]),
        tangents: None,
        uvs: vec![vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [0.5, 0.5]]],
        colors: None,
        indices: vec![0, 1, 2],
        mode: 4,
        extras: "a note".into(),
    };
    write(&path, &mesh).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[..4], b"glTF");
    assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize, bytes.len());
    let json_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    assert_eq!(&bytes[16..20], b"JSON");
    assert!(json_len.is_multiple_of(4));
    let text = std::str::from_utf8(&bytes[20..20 + json_len]).unwrap();
    // One position accessor with the bounds, one index accessor, and the attributes.
    assert!(text.contains("\"POSITION\": 0"), "{text}");
    assert!(text.contains("\"NORMAL\": 1"), "{text}");
    assert!(text.contains("\"TEXCOORD_0\": 2"), "{text}");
    assert!(text.contains("\"min\": [0,0,0]"), "{text}");
    assert!(text.contains("\"max\": [1,2,0]"), "{text}");
    assert!(text.contains("\"count\": 4,\"type\": \"VEC3\""), "{text}");
    assert!(text.contains("\"count\": 3,\"type\": \"SCALAR\""), "{text}");
    assert!(text.contains("\"mode\": 4"), "{text}");
    // The binary part follows, and holds 4 positions, 4 normals, 4 pairs and 3 indices.
    let bin_len = u32::from_le_bytes(bytes[20 + json_len..24 + json_len].try_into().unwrap()) as usize;
    assert_eq!(&bytes[24 + json_len..28 + json_len], b"BIN\0");
    assert_eq!(bin_len, 4 * 12 + 4 * 12 + 4 * 8 + 3 * 2 + 2);
    let bin = &bytes[28 + json_len..];
    // The value that was not a number is zero in the file.
    assert_eq!(&bin[3 * 12..4 * 12], &[0u8; 12]);
    let _ = std::fs::remove_dir_all(&dir);
}
