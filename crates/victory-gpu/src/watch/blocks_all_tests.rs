use super::Blocks;

/// `Blocks::all` answers as counting the range block by block did, across words and pieces.
#[test]
fn all_is_the_count_of_the_range() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let span = Blocks::IN_PIECE * 2 + 300;
    for round in 0..200 {
        let mut set = Blocks::new();
        let start = Blocks::IN_PIECE - 150;
        let hole = next() as usize % (span * 2);
        for block in start..start + span {
            if block != start + hole && (round % 7 != 0 || next() % 50 != 0) {
                set.insert(block);
            }
        }
        for _ in 0..200 {
            let a = start.saturating_sub(70) + next() as usize % (span + 140);
            let b = a + next() as usize % 300;
            let counted = set.range(a..b).count() == b - a;
            assert_eq!(set.all(a, b), counted, "round {round}, [{a}, {b})");
        }
    }
    assert!(Blocks::new().all(5, 5));
    assert!(!Blocks::new().all(5, 6));
}
