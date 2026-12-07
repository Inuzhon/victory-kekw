use super::*;

fn sample(x: f32, y: f32, z: f32, heading: f32) -> Sample {
    Sample {
        position: [x, y, z],
        heading,
        timer: 0,
    }
}

#[test]
fn ahead_uses_the_game_heading_convention() {
    let north = ahead(sample(0.0, 0.0, 0.0, 0.0), 2.0);
    assert!((north[1] - 2.0).abs() < 1e-5);
    // Heading 90 is counter-clockwise from north, so it faces -X.
    let left = ahead(sample(0.0, 0.0, 0.0, 90.0), 2.0);
    assert!((left[0] + 2.0).abs() < 1e-3);
}

#[test]
fn route_distance_sums_segments() {
    let route = [
        sample(0.0, 0.0, 0.0, 0.0),
        sample(3.0, 4.0, 0.0, 0.0),
        sample(3.0, 4.0, 0.0, 0.0),
    ];
    assert!((route_distance(&route) - 5.0).abs() < 1e-4);
}

#[test]
fn json_escape_keeps_the_line_one_line() {
    assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
}

#[test]
fn parses_hex_and_decimal_hashes() {
    assert_eq!(parse_hash("0x90F35B2F"), Some(0x90F3_5B2F));
    assert_eq!(parse_hash("1234"), Some(1234));
    assert_eq!(parse_hash("nope"), None);
}
