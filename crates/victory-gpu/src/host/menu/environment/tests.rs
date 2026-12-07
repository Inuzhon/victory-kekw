use super::*;

#[test]
fn a_catalog_entry_can_be_found_edited_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".env");
    let mut page = Environment::open(path.clone()).unwrap();
    assert!(page.names.iter().any(|name| name == "VICTORY_DATA_DIR"));
    page.key(VK_RETURN);
    for unit in "VICTORY_FULLSCREEN".encode_utf16() { page.character(unit); }
    page.key(VK_RETURN);
    assert_eq!(page.names.first().map(String::as_str), Some("VICTORY_FULLSCREEN"));
    assert!(page.names.iter().all(|name| name.contains("VICTORY_FULLSCREEN")));
    page.key(VK_RETURN);
    for unit in "stretch".encode_utf16() { page.character(unit); }
    page.key(VK_RETURN);
    assert_eq!(envfile::read(&path).unwrap()["VICTORY_FULLSCREEN"], "stretch");
    page.key(VK_DELETE);
    assert!(!envfile::read(&path).unwrap().contains_key("VICTORY_FULLSCREEN"));
}
