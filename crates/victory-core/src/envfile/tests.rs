use super::*;

#[test]
fn edits_preserve_other_lines_and_round_trip_windows_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".env");
    let untouched = "\u{feff}# a comment\r\nOTHER=keep it\r\nVICTORY_GAME_DIR=D:\\Games With Spaces\\GTA\r\n";
    fs::write(&path, format!("{untouched}VICTORY_MODE=old\r\nexport VICTORY_MODE=latest # last\r\n")).unwrap();
    assert_eq!(read(&path).unwrap()["VICTORY_MODE"], "latest");
    let raw = r#"  D:\Games\some #folder "quoted"  "#;
    edit(&path, [("VICTORY_MODE", Some(raw)), ("VICTORY_TEST", Some(""))]).unwrap();
    let current = read(&path).unwrap();
    assert_eq!(current["VICTORY_MODE"], raw);
    assert_eq!(current["VICTORY_TEST"], "");
    assert_eq!(current["VICTORY_GAME_DIR"], r"D:\Games With Spaces\GTA");
    assert!(fs::read_to_string(&path).unwrap().starts_with(untouched));
    edit(&path, [("VICTORY_MODE", None)]).unwrap();
    assert!(!read(&path).unwrap().contains_key("VICTORY_MODE"));
}
