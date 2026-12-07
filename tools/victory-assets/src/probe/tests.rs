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
