use super::*;

#[test]
fn a_family_is_the_name_without_its_build_and_wrapper() {
    assert_eq!(family("PS_ClearMulti4_f05fef9c_Wrapped"), "PS_ClearMulti4");
    assert_eq!(family("VS_Passthrough_1ee0b30c_Wrapped"), "VS_Passthrough");
    assert_eq!(family("MS_VS_PedTransformD_PositionOnly_80bda104_Wrapped"), "MS_VS_PedTransformD_PositionOnly");
    // Not a build suffix: only the wrapper comes off.
    assert_eq!(family("PS_CompositeNMB"), "PS_CompositeNMB");
    assert_eq!(family("PS_x_1234567_Wrapped"), "PS_x_1234567");
    assert_eq!(family("_Wrapped"), "_Wrapped");
}

#[test]
fn a_row_round_trips_through_the_index_file() {
    let row = Row {
        hash16: "0123456789abcdef".into(),
        stages: "Ms+Ps".into(),
        family: "MS_VS_Thing".into(),
        name: "MS_VS_Thing_80bda104_Wrapped".into(),
        carrier: PathBuf::from("C:\\game\\shaders.rpf"),
        offset: 0x1000,
        size: 4321,
        kind: "0x41".into(),
        flags: "packed,bitcode".into(),
    };
    let text = format!("{HEADER}\n{}\n", row.line());
    let dir = std::env::temp_dir().join(format!("victory-assets-index-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("shaders.tsv");
    std::fs::write(&path, text).unwrap();
    let rows = load_index(&path).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].line(), row.line());
    // The columns are read by their place, not by what they are called.
    assert_eq!((rows[0].offset, rows[0].size), (0x1000, 4321));
    assert!(rows[0].packed());
    assert!(rows[0].matches("thing"));
    assert!(rows[0].matches("0123456789abcdef"));
    assert!(rows[0].matches("0123"));
    assert!(!rows[0].matches("012"));
    assert!(rows[0].matches("MS"));
    assert!(rows[0].matches("Vs"), "the family MS_VS_Thing has it");
    assert!(!rows[0].matches("gs"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_file_name_keeps_the_title_name_and_drops_what_is_not_a_name() {
    let mut row = Row {
        hash16: "0123456789abcdef".into(),
        stages: "-".into(),
        family: "?".into(),
        name: "VS_Blit/../x:1_Wrapped".into(),
        carrier: PathBuf::from("shaders.rpf"),
        offset: 0,
        size: 0,
        kind: "-".into(),
        flags: "raw".into(),
    };
    assert_eq!(row.slug(), "VS_Blit_.._x_1_Wrapped");
    row.name = "-".into();
    assert_eq!(row.slug(), "unnamed");
}
