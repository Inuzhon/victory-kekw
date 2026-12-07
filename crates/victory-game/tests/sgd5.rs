//! The SGD5 public surface: the magic decides is_sgd5, and a file that only
//! holds the magic has no records.

use victory_game::sgd5;

#[test]
fn the_magic_is_recognised_where_it_sits() {
    assert!(sgd5::is_sgd5(b"SGD5"));
    assert!(sgd5::is_sgd5(b"an archive around SGD5 data"));
    assert!(!sgd5::is_sgd5(b"nothing here"));
}

#[test]
fn a_file_without_a_record_marker_has_no_records() {
    let bytes = b"header SGD5 but no record marker";
    assert_eq!(sgd5::records(bytes).count(), 0);
}
