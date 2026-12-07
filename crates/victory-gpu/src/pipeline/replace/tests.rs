use super::*;

/// Synthetic container metadata for the compatibility checks.
fn compute(threads: u32, registers: &[u32]) -> Vec<u8> {
    let dxil = [
        0x0005_0066u32,
        7,
        u32::from_le_bytes(*b"DXIL"),
        0x106,
        16,
        4,
        0xdec0_4342,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect::<Vec<_>>();
    let mut info = [0u8; 48];
    info[24] = 5;
    info[36..40].copy_from_slice(&threads.to_le_bytes());
    info[40] = 1;
    info[44] = 1;
    let mut psv = Vec::from(48u32.to_le_bytes());
    psv.extend(info);
    psv.extend((registers.len() as u32).to_le_bytes());
    if !registers.is_empty() {
        psv.extend(24u32.to_le_bytes());
        for &r in registers {
            psv.extend(
                [7u32, 1, r, r, 11, 0]
                    .into_iter()
                    .flat_map(u32::to_le_bytes),
            );
        }
    }
    let mut bytes = victory_shader::dxbc::build(&[(FourCC::DXIL, &dxil), (FourCC::PSV0, &psv)]);
    bytes[4] = 1;
    bytes
}

#[test]
fn shader_replacement_keeps_the_dispatch_and_resource_bindings() {
    let original = compute(64, &[1, 2]);
    assert!(compatible(&original, &compute(64, &[2])).is_ok());
    assert!(compatible(&original, &compute(32, &[2])).is_err());
    assert!(compatible(&original, &compute(64, &[3])).is_err());
    let mut truncated = compute(64, &[1]);
    truncated.pop();
    assert!(compatible(&original, &truncated).is_err());
}

#[test]
fn shader_replacement_needs_its_exact_local_baseline() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("1111111111111111.compute.dxil");
    let baseline = file.with_extension("base.dxil");
    let replacement = compute(64, &[2]);
    let original = compute(64, &[1, 2]);
    std::fs::write(&file, &replacement).unwrap();
    assert!(load(&file, &original).is_err());
    std::fs::write(&baseline, compute(64, &[2, 1])).unwrap();
    assert!(load(&file, &original).is_err());
    std::fs::write(&baseline, &original).unwrap();
    assert_eq!(load(&file, &original).unwrap(), replacement);
    assert_eq!(index(folder.path()).unwrap()["compute"].len(), 1);
}
