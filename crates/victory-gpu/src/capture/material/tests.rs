use super::*;

#[test]
fn current_material_row_must_fit_the_bound_view() {
    assert_eq!(row_address(0x1000, 0x40, 0x33), Some(0x1030));
    assert_eq!(row_address(0x1000, 0x40, 0x34), None);
    assert_eq!(row_address(u64::MAX - 4, 0x20, 0), None);
}

#[test]
fn material_rows_account_for_different_shadows_and_reset_between_frames() {
    let mut rows = PresentRows::default();
    assert!(rows.take(10, 4, 0x1000));
    assert!(!rows.take(10, 4, 0x1000));
    assert!(rows.take(10, 5, 0x1000));
    for i in 1..MAX_ROWS - 1 {
        assert!(rows.take(10, 4, 0x1000 + (i * ROW_BYTES) as u64));
    }
    assert!(!rows.take(10, 4, 0x2000));
    assert!(rows.take(11, 4, 0x1000));
    assert!(!rows.take(10, 4, 0x2000));
}
