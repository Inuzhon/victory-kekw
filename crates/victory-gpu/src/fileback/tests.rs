use super::*;

#[test]
fn file_snapshots_start_zero_and_keep_each_written_page() {
    let folder = tempfile::tempdir().unwrap();
    let len = 3 * 4096 + 37;
    let mut stored = MappedStorage::new(folder.path(), len).unwrap();
    // SAFETY: the view owns exactly len writable bytes until stored drops.
    let bytes = unsafe { std::slice::from_raw_parts_mut(stored.as_mut_ptr(), len) };
    assert!(bytes.iter().all(|&v| v == 0));
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = i.wrapping_mul(71) as u8;
    }
    for (i, byte) in bytes.iter().enumerate() {
        assert_eq!(*byte, i.wrapping_mul(71) as u8);
    }
    drop(stored);
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
}

#[test]
fn empty_snapshots_are_rejected_without_creating_a_file() {
    let folder = tempfile::tempdir().unwrap();
    assert!(MappedStorage::new(folder.path(), 0).is_err());
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
}
