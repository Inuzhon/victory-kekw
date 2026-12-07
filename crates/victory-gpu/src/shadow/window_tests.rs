use super::{
    GROW_STEP, WINDOW, chained, cover, default_card_limits_mb, grid, grow_reach, grown_extent, holder, holding_in,
    longest_tail, named_window, overlap, reach_of, resolve_card_limits, tail_of, trim, unsized_window,
    window_of,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

/// A growing window holds what was asked on 256 KiB steps, takes in the
/// cell's window it replaces, and reaches the cell's end for an ask
/// without a length (whose reach the caller makes the cell's end).
#[test]
fn grown_windows_hold_the_asks_and_what_was_there() {
    let cell = 0xd_1200_0000u64;
    assert_eq!(GROW_STEP, 256 << 10);
    // First ask, with a length: its steps only.
    assert_eq!(grown_extent(cell + 0x5_1000, cell + 0x5_2000, None), (cell + 0x4_0000, cell + 0x8_0000));
    // A later ask below it: the new window runs from it to the old one's end.
    let now = Some((cell + 0x4_0000, 0x4_0000));
    assert_eq!(grown_extent(cell + 0x1_0000, cell + 0x1_0100, now), (cell, cell + 0x8_0000));
    // An ask without a length: to the cell's end.
    assert_eq!(grown_extent(cell + 0x30_0000, cell + WINDOW, now), (cell + 0x4_0000, cell + WINDOW));
    // An ask that runs into the next cell keeps going past it.
    assert_eq!(grown_extent(cell + 0x3f_0000, cell + WINDOW + 0x100, None), (cell + 0x3c_0000, cell + WINDOW + GROW_STEP));
}

/// Only the window that begins in the ask's cell is given, even when one
/// of the cell below reaches far enough to hold the ask.
#[test]
fn a_window_of_the_cell_below_does_not_hold_the_ask() {
    let cell = 0xd_1200_0000u64;
    // From the cell below, to 512 KiB into this one.
    let map = BTreeMap::from([((cell - 0x4_0000, 0xc_0000), 1u32)]);
    assert_eq!(holding_in(&map, cell, cell + 0x1_0000, cell + 0x2_0000), None);
}

#[test]
fn the_cells_window_holds_an_ask_only_up_to_its_end() {
    let cell = 0xd_1200_0000u64;
    let map = BTreeMap::from([((cell + 0x4_0000, 0x4_0000), 2u32)]);
    assert_eq!(holding_in(&map, cell, cell + 0x5_0000, cell + 0x6_0000), Some(2));
    // To its last byte, and from its first.
    assert_eq!(holding_in(&map, cell, cell + 0x4_0000, cell + 0x8_0000), Some(2));
    // Past its end.
    assert_eq!(holding_in(&map, cell, cell + 0x7_0000, cell + 0x8_0001), None);
    // Below its start.
    assert_eq!(holding_in(&map, cell, cell + 0x3_0000, cell + 0x5_0000), None);
}

/// An ask without a length reaches the cell's end: the cell's window that
/// already goes past it holds the ask.
#[test]
fn a_window_past_the_cells_end_holds_an_ask_without_a_length() {
    let cell = 0xd_1200_0000u64;
    let map = BTreeMap::from([((cell + 0x3c_0000, 0x8_0000), 3u32)]);
    assert_eq!(holding_in(&map, cell, cell + 0x3d_0000, cell + WINDOW), Some(3));
}

/// W1, then W2 for an ask above it, then W3 for one below: each new
/// window holds the one it takes the place of.
#[test]
fn each_grown_window_holds_the_one_before() {
    let cell = 0xd_1200_0000u64;
    let bytes = |(from, to): (u64, u64)| (from, to - from);
    let holds = |(from, to): (u64, u64), (start, len): (u64, u64)| from <= start && to >= start + len;
    let first = grown_extent(cell + 0x11_0000, cell + 0x12_0000, None);
    assert_eq!(first, (cell + 0x10_0000, cell + 0x14_0000));
    let second = grown_extent(cell + 0x21_0000, cell + 0x22_0000, Some(bytes(first)));
    assert_eq!(second, (cell + 0x10_0000, cell + 0x24_0000));
    assert!(holds(second, bytes(first)));
    let third = grown_extent(cell + 0x5_0000, cell + 0x6_0000, Some(bytes(second)));
    assert_eq!(third, (cell + 0x4_0000, cell + 0x24_0000));
    assert!(holds(third, bytes(second)));
    assert!(holds(third, bytes(first)));
}

/// An ask without a length reads past its cell by the reach: the grown
/// window holds what its window holds without `grow`, so a vertex block
/// that begins near the cell's end is not cut off.
#[test]
fn a_grown_window_for_an_ask_without_a_length_holds_the_reach() {
    let cell = 0xd_1200_0000u64;
    let reach = 2 << 20;
    let ask = cell + 0x3e_0000;
    let to = grow_reach(cell, ask + 1, true, reach);
    assert_eq!(to, cell + WINDOW + reach);
    let (from, end) = grown_extent(ask, to, None);
    let (start, bytes) = unsized_window(ask, reach);
    assert!(from >= start && end == start + bytes, "{from:#x}..{end:#x}");
    // Reach 0: to the cell's end, as before the reach.
    assert_eq!(grow_reach(cell, ask + 1, true, 0), cell + WINDOW);
    // An ask with a length reads what it asked for.
    assert_eq!(grow_reach(cell, ask + 0x100, false, reach), ask + 0x100);
}

#[test]
fn overlap_is_the_part_both_ranges_have() {
    // Against [0x1000, 0x3000).
    let part = |address, len| overlap(address, len, 0x1000, 0x2000);
    assert_eq!(part(0x1800, 0x800), Some((0x1800, 0x800)), "inside");
    assert_eq!(part(0x800, 0x1000), Some((0x1000, 0x800)), "across its start");
    assert_eq!(part(0x2800, 0x1000), Some((0x2800, 0x800)), "across its end");
    assert_eq!(part(0x5000, 0x1000), None, "apart");
    assert_eq!(part(0, 0x800), None, "apart, below");
    assert_eq!(part(0, 0x1000), None, "touching its start");
    assert_eq!(part(0x3000, 0x1000), None, "touching its end");
}

#[test]
fn a_chain_drops_the_windows_gone_and_ends_with_the_old_one() {
    let (held, gone, old) = (Arc::new(1u32), Arc::new(2u32), Arc::new(3u32));
    let before = vec![Arc::downgrade(&gone), Arc::downgrade(&held)];
    drop(gone);
    let chain = chained(&before, &old);
    let values: Vec<u32> = chain.iter().filter_map(Weak::upgrade).map(|v| *v).collect();
    assert_eq!(values, [1, 3]);
    assert_eq!(chain.len(), 2);
    // The list it started from is as it was.
    assert_eq!(before.len(), 2);
    assert!(before[0].upgrade().is_none());
    assert!(Weak::ptr_eq(&before[1], &Arc::downgrade(&held)));
    // The chain holds nothing.
    assert_eq!(Arc::strong_count(&old), 1);
}

#[test]
fn a_chain_of_three_keeps_their_order() {
    let (first, second, third) = (Arc::new(1u32), Arc::new(2u32), Arc::new(3u32));
    let of_second = chained(&[], &first);
    let of_third = chained(&of_second, &second);
    let of_fourth = chained(&of_third, &third);
    let values: Vec<u32> = of_fourth.iter().filter_map(Weak::upgrade).map(|v| *v).collect();
    assert_eq!(values, [1, 2, 3]);
    assert_eq!((of_second.len(), of_third.len()), (1, 2));
}

#[test]
fn system_side_is_only_charged_to_the_legacy_card_quota() {
    assert!(std::ptr::eq(super::system_side_counter(true), &super::CARD_BYTES[0]));
    assert!(std::ptr::eq(super::system_side_counter(false), &super::SYSTEM_CARD_BYTES));
}

#[test]
fn small_card_copy_burst_can_displace_a_large_buffer() {
    use super::{AtomicU64, card_copy_size_allowed, reserve_card_copy_bytes};
    const MIB: u64 = 1 << 20;
    const LARGE: u64 = 64 * MIB;
    // Use the RTX 4060's reported DXGI budget from #946, with synthetic requests.
    let (default_min, limit) = resolve_card_limits(Some(7189 * MIB), None, None);
    let run = |minimum| {
        let bytes = AtomicU64::new(0);
        let admit = |size| {
            card_copy_size_allowed(size, minimum) && reserve_card_copy_bytes(&bytes, size, limit)
        };
        let small_copies = (0..1536).filter(|_| admit(MIB)).count();
        let large_admitted = admit(LARGE);
        (small_copies, large_admitted, bytes.into_inner())
    };

    // The launcher's 64 KiB minimum spends the allowance before the large copy arrives.
    assert_eq!(run(64 << 10), (1294, false, 1294 * MIB));
    // A 16 MiB minimum (the default before 65dc0af3) keeps the allowance for the large copy.
    assert_eq!(run(16 * MIB), (0, true, LARGE));
    // Since 65dc0af3 a card of 12 GiB or less keeps copies from half a MiB, so small copies
    // take the allowance first: measured faster there (CPU search 377 MB to 14.7 MB a frame).
    assert_eq!(default_min, 512 << 10);
    assert_eq!(run(default_min), (1294, false, 1294 * MIB));
}

#[test]
fn card_limits_scale_with_local_vram_budget() {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;

    // Unknown (WARP / query failure): the old baseline. <= 12 GiB: 18% of
    // the budget, 512 to 2048 MiB, from half a MiB up (0: the floor, #641).
    assert_eq!(default_card_limits_mb(None), (16, 512));
    assert_eq!(default_card_limits_mb(Some(2 * GIB)), (0, 512));
    assert_eq!(default_card_limits_mb(Some(8 * GIB)), (0, 1474));
    assert_eq!(default_card_limits_mb(Some(11229 * MIB)), (0, 2021));
    assert_eq!(default_card_limits_mb(Some(12 * GIB)), (0, 2048));

    // 16 GB tier (> 12 GiB, < 20 GiB), including WDDM budgets around 13.5–15 GiB.
    assert_eq!(default_card_limits_mb(Some(13 * GIB)), (1, 2048));
    assert_eq!(default_card_limits_mb(Some(14 * GIB)), (1, 2048));
    assert_eq!(default_card_limits_mb(Some(15 * GIB)), (1, 2048));
    assert_eq!(default_card_limits_mb(Some(16 * GIB)), (1, 2048));

    // 24–32+ GB tier (>= 20 GiB): 1 MiB min, 25% of budget capped at 8192 MiB.
    assert_eq!(default_card_limits_mb(Some(20 * GIB)), (1, 5120));
    assert_eq!(default_card_limits_mb(Some(24 * GIB)), (1, 6144));
    assert_eq!(default_card_limits_mb(Some(32 * GIB)), (1, 8192));
    assert_eq!(default_card_limits_mb(Some(48 * GIB)), (1, 8192));

    // Explicit env overrides always win, clamp min to >= half a MiB (#641), and saturate on overflow.
    assert_eq!(resolve_card_limits(Some(32 * GIB), Some(8), Some(4096)), (8 * MIB, 4096 * MIB));
    assert_eq!(resolve_card_limits(Some(12 * GIB), Some(0), Some(1024)), (512 << 10, 1024 * MIB));
    assert_eq!(resolve_card_limits(None, Some(u64::MAX), Some(u64::MAX)), (u64::MAX, u64::MAX));
    assert_eq!(resolve_card_limits(None, None, None), (16 * MIB, 512 * MIB));
}

#[test]
fn window_room_follows_the_budget() {
    const GIB: u64 = 1 << 30;
    assert_eq!(super::default_window_card_mb(None), 0);
    assert_eq!(super::default_window_card_mb(Some(6 * GIB)), 0);
    assert_eq!(super::default_window_card_mb(Some(8 * GIB)), 737);
    assert_eq!(super::default_window_card_mb(Some(11229 << 20)), 1010);
    assert_eq!(super::default_window_card_mb(Some(12 * GIB)), 1024);
    // 16 GB cards (an RX 9060 XT's budget: 15,450 MB), and 24 GB and more.
    assert_eq!(super::default_window_card_mb(Some(13 * GIB)), 2560);
    assert_eq!(super::default_window_card_mb(Some(15450 << 20)), 2560);
    assert_eq!(super::default_window_card_mb(Some(20 * GIB)), 5120);
    assert_eq!(super::default_window_card_mb(Some(24 * GIB)), 5120);
}

#[test]
fn window_line_keeps_the_room_held_for_targets() {
    use super::{default_window_card_percent, window_line};
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    assert_eq!(default_window_card_percent(7400 * MIB), 80);
    assert_eq!(default_window_card_percent(11229 * MIB), 80);
    assert_eq!(default_window_card_percent(12 * GIB), 80);
    assert_eq!(default_window_card_percent(15450 * MIB), 89);
    assert_eq!(default_window_card_percent(24 * GIB), 91);
    const ANY: u64 = u64::MAX;
    // Up to 12 GiB: four fifths, whatever is kept, as before.
    let b = 11229 * MIB;
    assert_eq!(window_line(b, 80, 0, ANY), b / 100 * 80);
    assert_eq!(window_line(b, 80, 3 * GIB, ANY), b / 100 * 80);
    // A 16 GB card: 89 % once nothing is kept, four fifths while the
    // targets' 3,072 MiB are.
    let b = 15450 * MIB;
    assert_eq!(window_line(b, 89, 0, ANY), b / 100 * 89);
    assert_eq!(window_line(b, 89, 3072 * MIB, ANY), b / 100 * 80);
    assert_eq!(window_line(b, 89, 512 * MIB, ANY), b / 100 * 89 - 512 * MIB);
    // Not over the texture queue's line (play with frame generation
    // ready: 86; on: 80), nor under four fifths for a lower one.
    assert_eq!(window_line(b, 89, 0, b / 100 * 86), b / 100 * 86);
    assert_eq!(window_line(b, 89, 0, b / 100 * 80), b / 100 * 80);
    assert_eq!(window_line(b, 89, 0, b / 100 * 60), b / 100 * 80);
    // A lower share asked for is kept to.
    assert_eq!(window_line(b, 60, 0, ANY), b / 100 * 60);
    assert_eq!(window_line(b, 60, GIB, ANY), b / 100 * 60);
}

/// An ask that may take any window takes the longest that holds all of
/// it, and none that holds only a part.
#[test]
fn an_ask_takes_the_longest_window_that_holds_it() {
    let cell = 0xd_1200_0000u64;
    let (ask, end) = (cell + 0x9_0000, cell + 0xb_0000);
    assert_eq!(holder([].into_iter(), ask, end), None);
    let there = [
        (cell, 0x4_0000),            // ends below the ask
        (cell + 0x8_0000, 0x2_0000), // holds its first half only
        (cell + 0x8_0000, 0x4_0000), // holds it
        (cell + 0x4_0000, 0x10_0000), // holds it, longer
        (cell + 0xa_0000, 0x40_0000), // begins above it
    ];
    assert_eq!(holder(there.into_iter(), ask, end), Some((cell + 0x4_0000, 0x10_0000)));
    // Of two as long, the one that begins lower.
    let two = [(cell + 0x8_0000, 0x8_0000), (cell + 0x4_0000, 0x8_0000)];
    assert_eq!(holder(two.into_iter(), ask, end), Some((cell + 0x4_0000, 0x8_0000)));
}

/// What windows lie over counts each byte once.
#[test]
fn overlapping_windows_cover_their_memory_once() {
    assert_eq!(cover([].into_iter()), 0);
    let apart = [(0x10_0000u64, 0x4_0000u64), (0x20_0000, 0x4_0000)];
    assert_eq!(cover(apart.into_iter()), 0x8_0000);
    // One inside another, one overlapping its end, one touching.
    let over = [
        (0x10_0000u64, 0x10_0000u64),
        (0x14_0000, 0x4_0000),
        (0x1c_0000, 0x8_0000),
        (0x24_0000, 0x4_0000),
    ];
    assert_eq!(cover(over.into_iter()), 0x18_0000);
}

/// What cut windows would not hold: below the lowest ask's step in every
/// window, above the highest ask's 1 MiB line only where every ask gave
/// a length; a window nothing asked for counts nothing.
#[test]
fn trim_counts_what_nothing_asked_for() {
    let cell = 0xd_1200_0000u64;
    // A root view 2.25 MiB into its cell: that much below, nothing above.
    let root = (cell, WINDOW, [cell + 0x24_0000, cell + 0x24_0001], true);
    assert_eq!(trim([root].into_iter()), [0x24_0000, 0x24_0000, 0]);
    // Asks with a length from 1.1 MiB to 1.5 MiB: 1 MiB below, 2 MiB
    // above the 2 MiB line.
    let sized = (cell, WINDOW, [cell + 0x11_0000, cell + 0x18_0000], false);
    assert_eq!(trim([sized].into_iter()), [0x10_0000, 0, 0x20_0000]);
    // All of it asked for, and never asked for.
    let whole = (cell, WINDOW, [cell, cell + WINDOW], false);
    let none = (cell, WINDOW, [u64::MAX, 0], false);
    assert_eq!(trim([whole, none].into_iter()), [0; 3]);
    assert_eq!(trim([root, sized].into_iter()), [0x34_0000, 0x24_0000, 0x20_0000]);
}

/// A tail runs from the ask's page to the end of its 4 MiB cell, and an
/// ask takes the longest tail there is that holds it.
#[test]
fn tails_run_to_the_cells_end_and_the_longest_is_taken() {
    let cell = 0xd_1200_0000u64;
    let ask = cell + 0x12_3456;
    assert_eq!(tail_of(ask, ask + 1, 0), (cell + 0x10_0000, WINDOW - 0x10_0000));
    // The cell's first page: the whole cell, the window there always was.
    assert_eq!(tail_of(cell + 0xffff, cell + 0x1_0000, 0), (cell, WINDOW));
    let end = cell + WINDOW;
    let tail = |from: u64| (cell + from, WINDOW - from);
    // Nothing there, or only tails that begin above the ask.
    assert_eq!(longest_tail([].into_iter(), ask, ask + 1, 0), None);
    assert_eq!(longest_tail([tail(0x20_0000)].into_iter(), ask, ask + 1, 0), None);
    // The longest of those that hold the ask; windows that do not reach
    // the cell's end (cut on a finer grid for asks with a length) and
    // windows of other cells are not tails.
    let there = [
        (cell - WINDOW, WINDOW),
        (cell, 0x4_0000),
        tail(0x8_0000),
        tail(0x10_0000),
        (cell + 0x10_0000, 0x4_0000),
        tail(0x20_0000),
    ];
    assert_eq!(longest_tail(there.into_iter(), ask, ask + 1, 0), Some(tail(0x8_0000)));
    let (start, bytes) = tail(0x8_0000);
    assert!(start <= ask && start + bytes == end);
    // The whole cell's window is the longest tail of all.
    let with_whole = [(cell, WINDOW), tail(0x8_0000)];
    assert_eq!(longest_tail(with_whole.into_iter(), ask, ask + 1, 0), Some((cell, WINDOW)));
}

/// An ask without a length reads past the end of its 4 MiB cell: a mesh's
/// vertex block that begins 128 KiB below the line and is 1.1 MB long
/// (a van's, in a captured frame) lies whole in its window.
#[test]
fn an_unsized_ask_reads_past_its_cells_end() {
    let cell = 0xc_9a80_0000u64;
    let (ask, block) = (cell + 0x3e_0040, 1_155_028u64);
    // As it was: the window ends with the cell, 131,008 bytes on.
    let (start, bytes) = unsized_window(ask, 0);
    assert_eq!((start, bytes), (cell, WINDOW));
    assert_eq!(start + bytes - ask, 131_008);
    assert!(start + bytes < ask + block);
    // With the default reach the block is whole, and so is one of the
    // reach's length that begins on the cell's last byte.
    let reach = reach_of(None);
    assert_eq!(reach, 2 << 20);
    let (start, bytes) = unsized_window(ask, reach);
    assert_eq!((start, bytes), (cell, WINDOW + reach));
    assert!(start + bytes >= ask + block);
    let last = cell + WINDOW - 1;
    let (start, bytes) = unsized_window(last, reach);
    assert!(start == cell && start + bytes >= last + reach);
    // Every ask of a cell names the same window.
    assert_eq!(unsized_window(cell, reach), unsized_window(last, reach));
    // An ask with a length inside the cell names the same window, on
    // the 4 MiB grid: the cell's memory is held once. One cut finer, or
    // over two cells, names the window it did.
    let long = unsized_window(ask, reach);
    assert_eq!(named_window(ask, ask + 1, true, WINDOW, reach), long);
    assert_eq!(named_window(cell + 0x1000, cell + 0x9000, false, WINDOW, reach), long);
    assert_eq!(named_window(cell + 0x1000, cell + 0x9000, false, 64 << 10, reach), (cell, 0x1_0000));
    assert_eq!(named_window(last, last + 0x1000, false, WINDOW, reach), (cell, 2 * WINDOW));
    assert_eq!(named_window(cell + 0x1000, cell + 0x9000, false, WINDOW, 0), (cell, WINDOW));
    // A tail reaches as far.
    assert_eq!(tail_of(ask, ask + 1, reach), (cell + 0x3c_0000, 0x4_0000 + reach));
    let tail = tail_of(ask, ask + 1, reach);
    assert_eq!(longest_tail([(cell, WINDOW), tail].into_iter(), ask, ask + 1, reach), Some(tail));
    // The setting: multiples of 64 KiB up to 4 MiB, 0 for none.
    assert_eq!(reach_of(Some(0)), 0);
    assert_eq!(reach_of(Some(1024)), 1 << 20);
    assert_eq!(reach_of(Some(4096)), 4 << 20);
    for bad in [1, 100, 8192] {
        assert_eq!(reach_of(Some(bad)), 2 << 20, "{bad}");
    }
}

/// The setting takes powers of two from 64 KiB to 4 MiB; anything else
/// leaves the grid as it was.
#[test]
fn the_grid_is_a_power_of_two_or_the_default() {
    assert_eq!(grid(None), WINDOW);
    assert_eq!(grid(Some(4096)), WINDOW);
    assert_eq!(grid(Some(1024)), 1 << 20);
    assert_eq!(grid(Some(256)), 256 << 10);
    assert_eq!(grid(Some(64)), 64 << 10);
    for bad in [0, 32, 100, 1000, 8192] {
        assert_eq!(grid(Some(bad)), WINDOW, "{bad}");
    }
}

/// A window holds its ask and is cut on the grid; on the default grid
/// it is the window there always was.
#[test]
fn windows_hold_their_ask_on_the_grid() {
    let (address, end) = (0xd_1234_5678u64, 0xd_1234_5678u64 + 0x9000);
    assert_eq!(window_of(address, end, WINDOW), (0xd_1200_0000, 4 << 20));
    assert_eq!(window_of(address, end, 1 << 20), (0xd_1230_0000, 1 << 20));
    assert_eq!(window_of(address, end, 256 << 10), (0xd_1234_0000, 256 << 10));
    // An ask across a grid line takes both cells.
    let end = address + 0x4_0000;
    assert_eq!(window_of(address, end, 256 << 10), (0xd_1234_0000, 512 << 10));
    for g in [64u64 << 10, 256 << 10, 1 << 20, WINDOW] {
        let (start, len) = window_of(address, end, g);
        assert!(start <= address && start + len >= end);
        assert!(start % g == 0 && len % g == 0);
    }
}
