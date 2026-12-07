use super::*;

#[test]
fn sparse_title_and_dynamic_places_are_disjoint() {
    let null = KEEP_IN_PLACE + 6;
    let count = KEEP_IN_PLACE + 12;
    let places = Places::new(count, 2, null).unwrap();
    assert_eq!(places.get(KEEP_IN_PLACE - 1), Some(KEEP_IN_PLACE - 1));
    assert_eq!(places.get(count - 1), None);
    assert_eq!(places.claim(count - 1), Some(KEEP_IN_PLACE));
    assert_eq!(places.claim(KEEP_IN_PLACE), Some(KEEP_IN_PLACE + 1));
    assert_eq!(places.get(count), Some(null - 2));
    assert_eq!(places.get(count + 1), Some(null - 1));
    assert_eq!(places.claim(count + 2), None);
    assert_eq!(places.null(), null);
    assert_eq!(places.sink(), null - 3);
}

#[test]
fn releasing_a_sparse_title_slot_unpublishes_it_and_reuses_it_last() {
    let first = KEEP_IN_PLACE;
    let places = Places::new(first + 20, 2, first + 5).unwrap();
    assert_eq!(places.claim(first), Some(first));
    let mut unpublished = false;
    places.release(first, || unpublished = true);
    assert!(unpublished);
    assert_eq!(places.get(first), None);
    assert_eq!(places.claim(first + 1), Some(first + 1));
    assert_eq!(places.claim(first + 2), Some(first));
    assert_eq!(places.claim(first + 3), None);
}

#[test]
fn small_heaps_keep_their_title_and_dynamic_slots_contiguous() {
    let places = Places::new(24, 4, 48).unwrap();
    assert_eq!(places.get(23), Some(23));
    assert_eq!(places.get(24), Some(24));
    assert_eq!(places.get(27), Some(27));
    assert_eq!(places.get(28), None);
    assert_eq!(places.claim(48), None);
}
