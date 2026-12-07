//! The BCPack decoder's public contract: the built-in tables load, an
//! unknown format and a destination that is not whole blocks are refused.

use victory_formats::bcpack::{Tables, decode};

#[test]
fn the_builtin_tables_load() {
    assert!(Tables::builtin().is_ok());
}

#[test]
fn an_unknown_format_is_refused() {
    let tables = Tables::builtin().unwrap();
    let mut dst = [0u8; 64];
    assert!(decode(0, &[0u8; 16], &mut dst, &tables).is_err());
    assert!(decode(8, &[0u8; 16], &mut dst, &tables).is_err());
}

#[test]
fn a_destination_that_is_not_whole_blocks_is_refused() {
    let tables = Tables::builtin().unwrap();
    let mut seven = [0u8; 7];
    assert!(decode(1, &[0u8; 8], &mut seven, &tables).is_err());
    let mut empty = [0u8; 0];
    assert!(decode(1, &[0u8; 8], &mut empty, &tables).is_err());
}
