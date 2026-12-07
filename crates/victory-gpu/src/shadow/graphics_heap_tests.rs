use super::*;

#[test]
fn registered_views_share_the_largest_graphics_buffer_at_their_offsets() {
    const BASE: u64 = 0x3000_0000;
    const SIZE: u64 = 32 << 20;
    let mut buffers = Buffers::new();
    buffers.graphics = Some(GraphicsHeap { start: BASE, end: BASE + SIZE, attempted: false, shadow: None });
    buffers.insert(1, BASE, SIZE + PAGE as u64);
    buffers.insert(2, BASE, SIZE);
    let inner = BASE + 24 * PAGE as u64;
    let end = inner + PAGE as u64;
    buffers.insert(3, inner, end - inner);
    assert_eq!(buffers.graphics_buffer(inner, end), Some((BASE, SIZE)));
    assert_eq!(buffers.graphics_buffer(BASE + SIZE, BASE + SIZE + 1), None);

    let shared = Shadow::unbacked(BASE, std::ptr::null_mut(), SIZE, false);
    let layout = buffers.graphics.as_mut().unwrap();
    layout.shadow = Some(shared.clone());
    layout.attempted = true;
    let (_, entry) = find_buffer(&buffers.map, buffers.max_size(), inner, end).unwrap();
    let alias = buffers.copy(inner, entry).unwrap();
    assert!(Arc::ptr_eq(alias, &shared));
    assert_eq!(alias.offset(inner + 64), inner - BASE + 64);
    assert!(buffers.copy(BASE, buffers.map.get(&(BASE, 1)).unwrap()).is_none());
    assert_eq!(buffers.copies().count(), 1);
    buffers.remove(3, inner);
    assert!(Arc::ptr_eq(buffers.shared_graphics().unwrap(), &shared));
}
