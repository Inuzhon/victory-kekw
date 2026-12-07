use super::*;

#[test]
fn sample_install_is_repeatable_and_preserves_user_edits() {
    let temp = tempfile::tempdir().unwrap();
    install_hello(temp.path()).unwrap();
    install_hello(temp.path()).unwrap();
    let entry = temp.path().join("hello/mod.lua");
    fs::write(&entry, b"-- player edit").unwrap();
    assert!(install_hello(temp.path()).is_err());
    assert_eq!(fs::read(entry).unwrap(), b"-- player edit");
}
