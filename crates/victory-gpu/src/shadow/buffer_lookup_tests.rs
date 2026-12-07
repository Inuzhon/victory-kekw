use super::*;

#[test]
fn a_remembered_miss_expires_when_a_buffer_is_registered() {
    let start = 0x7c00_0000_0000;
    let address = start + 128;
    let len = 64;
    assert!(matches!(lookup_buffer(address, len), BufferHit::Miss));
    {
        let _registry = buffers_read();
        remember(address, len, changes(), None);
        assert!(matches!(found(address, len), Some(BufferHit::Miss)));
        assert!(found(address, len + 1).is_none());
    }

    register(0x7c00_0001, start, 256);
    let memo_expired = found(address, len).is_none();
    let registered = extent(address);
    unregister(0x7c00_0001, start);

    assert!(memo_expired);
    assert_eq!(registered, Some((start, 256)));
    assert!(matches!(lookup_buffer(address, len), BufferHit::Miss));
}

#[test]
#[ignore = "benchmark"]
fn registered_buffer_miss_cost() {
    use std::{hint::black_box, time::Instant};

    const BASE: u64 = 0x7b00_0000_0000;
    const BUFFERS: usize = 1 << 15;
    const LOOKUPS: usize = 1 << 20;

    for i in 0..BUFFERS {
        register(i + 1, BASE + i as u64 * 4096, 1024);
    }
    for (name, count) in [("repeated", 256), ("streaming", BUFFERS)] {
        let addresses: Vec<_> = (0..count)
            .map(|i| BASE + ((i * 127) % BUFFERS) as u64 * 4096 + 2048)
            .collect();
        for &address in &addresses {
            assert!(matches!(lookup_buffer(address, 64), BufferHit::Miss));
        }
        let start = Instant::now();
        for &address in addresses.iter().cycle().take(LOOKUPS) {
            black_box(lookup_buffer(black_box(address), 64));
        }
        let ns = start.elapsed().as_nanos() as f64 / LOOKUPS as f64;
        let memo_misses = quick_find() && quick_find_misses();
        eprintln!("{name}: {ns:.2} ns/lookup (memo_misses={memo_misses}, {LOOKUPS} lookups)");
    }
    for i in 0..BUFFERS {
        unregister(i + 1, BASE + i as u64 * 4096);
    }
}

#[test]
fn find_reaches_covering_buffer_past_many_inner_buffers() {
    use crate::object::{This, slot};
    let outer_len = 64 * 1024u64;
    let outer_res = crate::resource::test_buffer(outer_len);
    let (ptr, _) = crate::resource::buffer_bytes(outer_res).expect("test buffer bytes");
    let base = ptr as u64;
    let outer_id = outer_res as usize;

    for i in 0..128usize {
        register(outer_id + 1 + i, base + (i as u64) * 256, 128);
    }

    // All 128 inner buffers start strictly below `target`, so a fixed
    // `.take(64)` reverse scan misses the covering outer buffer.
    let target = base + 48 * 1024;
    {
        let state = buffers_read();
        assert_eq!(
            find_buffer(&state.map, state.max_size(), target, target + 64).map(|(&key, _)| key),
            Some((base, outer_id))
        );
    }
    assert_eq!(extent(target), Some((base, outer_len)));
    assert_eq!(in_buffer(target, 64), Some((base, outer_len)));
    if let Some(outer) = find(target, 64) {
        assert_eq!((outer.start, outer.len), (base, outer_len));
        assert!(peek(target, 64).is_some_and(|s| Arc::ptr_eq(&s, &outer)));
        assert!(
            peek_overlapping(target, 64)
                .iter()
                .any(|s| Arc::ptr_eq(s, &outer))
        );
    }

    for i in 0..128usize {
        unregister(outer_id + 1 + i, base + (i as u64) * 256);
    }
    assert_eq!(slot::<extern "system" fn(This) -> u32>(outer_res, 0x10)(outer_res), 0);
}

#[test]
fn find_stops_at_max_size_bound_and_tightens_on_unregister() {
    let mut state = Buffers::new();
    let base = 0x7e00_0000_0000_u64;
    let huge = 64 << 20;
    let small = 256;

    state.insert(1, base, huge);
    state.insert(2, base + 0x1000, small);
    assert_eq!(state.max_size(), huge);
    assert_eq!(
        find_buffer(&state.map, state.max_size(), base + 0x2000, base + 0x2040)
            .map(|(&key, _)| key),
        Some((base, 1))
    );

    // Removing the largest buffer tightens `max_size` to the remaining buffers.
    assert!(state.remove(1, base).is_some());
    assert_eq!(state.max_size(), small);
    assert!(find_buffer(&state.map, state.max_size(), base + 0x2000, base + 0x2040).is_none());

    // Entries starting further back than `max_size` are not visited on a miss.
    let mut stale = BTreeMap::new();
    stale.insert(
        (base, 3),
        Entry {
            end: base + 1024,
            shadow: None,
        },
    );
    assert!(find_buffer(&stale, small, base + 512, base + 576).is_none());

    // Also exercise global `register` / `unregister` tightening `max_size`.
    register(0x7e00_0001, base, huge);
    assert!(buffers_read().max_size() >= huge);
    unregister(0x7e00_0001, base);
    assert!(buffers_read().max_size() < huge);
}

#[test]
fn max_size_tracks_equal_sizes_replacements_and_descending_removals() {
    let mut state = Buffers::new();
    let base = 0x7d00_0000_0000_u64;
    assert_eq!(state.max_size(), 0);

    // Multiple equal maximum-size buffers keep `max_size()` pinned until the
    // last one is removed, then fall back cleanly to the next largest size.
    state.insert(1, base, 512);
    state.insert(2, base + 0x1000, 4096);
    state.insert(3, base + 0x2000, 4096);
    state.insert(4, base + 0x3000, 4096);
    assert_eq!(state.max_size(), 4096);

    assert!(state.remove(2, base + 0x1000).is_some());
    assert_eq!(state.max_size(), 4096);
    assert!(state.remove(3, base + 0x2000).is_some());
    assert_eq!(state.max_size(), 4096);
    assert!(state.remove(4, base + 0x3000).is_some());
    assert_eq!(state.max_size(), 512);

    // In-place replacement: equal size is a no-op, growing raises the max,
    // shrinking lowers it immediately to the exact remaining maximum.
    state.insert(5, base + 0x4000, 2048);
    assert_eq!(state.max_size(), 2048);
    state.insert(5, base + 0x4000, 2048);
    assert_eq!(state.max_size(), 2048);
    state.insert(5, base + 0x4000, 8192);
    assert_eq!(state.max_size(), 8192);
    state.insert(5, base + 0x4000, 1024);
    assert_eq!(state.max_size(), 1024);

    // Removing distinct sizes in strictly descending order steps down to 0.
    state.insert(6, base + 0x5000, 256);
    for (resource, addr, next_max) in [
        (5, base + 0x4000, 512),
        (1, base, 256),
        (6, base + 0x5000, 0),
    ] {
        assert!(state.remove(resource, addr).is_some());
        assert_eq!(state.max_size(), next_max);
    }
    assert!(state.map.is_empty());
    assert!(state.sizes.is_empty());
    assert_eq!(state.max_size(), 0);
}
