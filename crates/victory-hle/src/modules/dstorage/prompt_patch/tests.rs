use super::*;
use std::io::Write;

#[test]
fn validates_original_bytes_and_overlays_only_the_intersection() {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"0123456789").unwrap();
    let patch = Patch {
        offset: 3,
        original: blake3::hash(b"3456"),
        replacement: b"abcd".to_vec(),
        used: AtomicBool::new(false),
    };
    assert!(patch.matches(&file));
    let mut left = *b"1234";
    patch.apply(1, &mut left);
    assert_eq!(&left, b"12ab");
    let mut right = *b"6789";
    patch.apply(6, &mut right);
    assert_eq!(&right, b"d789");
    let mut outside = *b"789";
    patch.apply(7, &mut outside);
    assert_eq!(&outside, b"789");
    let bad = Patch { original: blake3::hash(b"other"), ..patch };
    assert!(!bad.matches(&file));
}
