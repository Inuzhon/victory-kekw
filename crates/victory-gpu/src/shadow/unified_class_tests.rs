use super::{class_pieces, mem_class as c, protection_freed, title_memory_protection};

#[test]
fn classes_follow_the_newest_protection_and_split_where_they_change() {
    // Far from anything else the tests record.
    let base = 0x7f00_0000_0000usize;
    title_memory_protection(base, 0x30000, 0x2404);
    title_memory_protection(base + 0x10000, 0x10000, 0x22004);
    let p = class_pieces(base as u64 - 0x1000, 0x32000);
    assert_eq!(
        p,
        vec![
            (base as u64 - 0x1000, base as u64, c::UNKNOWN),
            (base as u64, base as u64 + 0x10000, c::WRITE_COMBINED),
            (base as u64 + 0x10000, base as u64 + 0x20000, c::COHERENT),
            (base as u64 + 0x20000, base as u64 + 0x30000, c::WRITE_COMBINED),
            (base as u64 + 0x30000, base as u64 + 0x31000, c::UNKNOWN),
        ]
    );
    assert_eq!(c::of_protection(0x2004), c::NONCOHERENT);
    assert_eq!(c::of_protection(0x1404), c::GPU_READONLY);
    assert_eq!(c::of_protection(0x801), c::CPU_ONLY);
    assert_eq!(c::of_protection(0x42404), c::WRITE_COMBINED);
    protection_freed(base, 0x30000);
    assert_eq!(class_pieces(base as u64, 0x100), vec![(base as u64, base as u64 + 0x100, c::UNKNOWN)]);
}
