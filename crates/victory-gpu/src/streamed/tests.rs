use super::*;

#[test]
fn a_released_or_rewritten_span_cannot_reuse_an_old_copy() {
    let windows = Windows { cpu: 1000, gpu: 2000, len: 300 };
    let mut registry = Registry::new();
    let range = windows.span(1024, 64).unwrap();
    registry.place(windows, range.clone());
    let Some(Read::Fill { at, generation }) = registry.read(1, 2024, 2072) else { panic!("missing range") };
    assert!(registry.filled(at, generation, 1, 2024..2072));
    assert!(matches!(registry.read(1, 2028, 2056), Some(Read::Copied)));
    assert!(matches!(registry.read(2, 2028, 2056), Some(Read::Fill { .. })));
    assert!(registry.read(1, 2016, 2072).is_none());
    registry.invalidate(1030, 1);
    assert!(registry.read(1, 2028, 2056).is_none());
    registry.place(windows, range);
    assert!(!registry.filled(at, generation, 1, 2024..2072));
    assert!(matches!(registry.read(1, 2028, 2056), Some(Read::Fill { .. })));
}
