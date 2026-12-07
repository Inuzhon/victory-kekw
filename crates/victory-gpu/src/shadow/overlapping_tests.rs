use super::{for_each_overlapping, peek_overlapping};

/// No copy is named for an address no title buffer was taken at: the
/// walk gives the same answer both ways, and calls nothing.
#[test]
fn an_address_with_no_copy_names_none() {
    let far = (1u64 << 46) - (1 << 20);
    let mut seen = 0;
    for_each_overlapping(far, 4096, |_| seen += 1);
    assert_eq!(seen, 0);
    assert!(peek_overlapping(far, 4096).is_empty());
    for_each_overlapping(far, 0, |_| seen += 1);
    assert_eq!(seen, 0, "a zero length names nothing");
}

/// A range that overflows its end is refused, as `peek_overlapping` refuses
/// it: neither panics nor walks.
#[test]
fn a_range_past_the_address_space_is_refused() {
    let mut seen = 0;
    for_each_overlapping(u64::MAX - 1, 4096, |_| seen += 1);
    assert_eq!(seen, 0);
    assert!(peek_overlapping(u64::MAX - 1, 4096).is_empty());
}
