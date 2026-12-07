use super::*;

fn entry(relative: &str, lines: usize) -> Entry {
    Entry { relative: relative.to_owned(), lines }
}

#[test]
fn a_production_file_over_the_cap_violates_it() {
    assert!(violates(&entry("crates/victory-gpu/src/host.rs", HARD + 1), HARD));
    assert!(!violates(&entry("crates/victory-gpu/src/host.rs", HARD), HARD));
    assert!(!violates(&entry("crates/victory-gpu/src/host.rs", SOFT), SOFT));
}

#[test]
fn test_files_and_generated_tables_are_left_out() {
    for path in [
        "crates/victory-shader/src/emit/valu_tests.rs",
        "crates/victory-shader/src/emit/lower/tests.rs",
        "crates/victory-gpu/tests/replay.rs",
        "crates/victory-formats/src/bcpack_goldens/bc6.rs",
        "crates/victory-shader/src/gfx10/opcodes.rs",
        "crates/victory-loader/src/heap_sites/frame_users.rs",
    ] {
        assert!(!violates(&entry(path, 10_000), HARD), "{path}");
    }
}
