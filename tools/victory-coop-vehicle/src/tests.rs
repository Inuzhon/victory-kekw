use super::*;

#[test]
fn parses_hex_and_decimal_hashes() {
    assert_eq!(parse_hash("0x90F35B2F"), Some(0x90F3_5B2F));
    assert_eq!(parse_hash("1234"), Some(1234));
    assert_eq!(parse_hash("nope"), None);
}

#[test]
fn distance_is_euclidean() {
    assert!((distance([0.0, 0.0, 0.0], [3.0, 4.0, 0.0]) - 5.0).abs() < 1e-5);
}

#[test]
fn json_escape_keeps_one_line() {
    assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
}
