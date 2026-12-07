use super::*;

#[test]
fn a_reopened_block_is_validated_against_its_key_and_length() {
    let dir = tempfile::tempdir().unwrap();
    let key = blake3::hash(b"one range");
    let file = dir.path().join(format!("{}.blk", key.to_hex()));
    let staged = dir.path().join("block.pending");
    let different = blake3::hash(b"another range");
    let payload = b"decoded";
    publish_block(&staged, &file, key, payload).unwrap();
    fs::write(&staged, "interrupted write").unwrap();
    assert_eq!(scan(dir.path()).unwrap(), (HashSet::from([key]), charge((CHECKSUM_BYTES + payload.len()) as u64)));
    assert_eq!(read_block(&file, key, payload.len()).unwrap(), payload);
    assert!(read_block(&file, different, payload.len()).is_err());
    assert!(read_block(&file, key, payload.len() + 1).is_err());
    let mut record = fs::read(&file).unwrap();
    record[CHECKSUM_BYTES] ^= 1;
    fs::write(&file, record).unwrap();
    assert!(read_block(&file, key, payload.len()).is_err());
}
