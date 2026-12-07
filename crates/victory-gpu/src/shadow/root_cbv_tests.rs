use std::sync::Arc;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc,
    VirtualFree,
};

use super::{
    ROOT_CBV_LEN, RootCbv, WINDOW, expected_root_cbv_scratch_len, find, find_root_cbv, grow,
    loose_covering, register, remove_loose_for_test, unregister, unsized_window_left,
};

/// Pure length check: `unsized_window_left` preserves the exact remaining
/// byte count `shadow.left(address).min(ROOT_CBV_LEN)` that an unsized
/// loose window would have provided when `!grow()`, including near a 4 MiB
/// cell boundary when `VICTORY_WINDOW_REACH_KB=0` (`reach == 0`).
#[test]
fn unsized_window_left_matches_unsized_window_across_reach_modes() {
    let cell = 0xd_1200_0000u64;
    let reach_default = 2 << 20;

    // Default 2 MiB reach: every address inside the cell has >= 2 MiB left.
    assert_eq!(unsized_window_left(cell + 0x10, reach_default).min(ROOT_CBV_LEN), ROOT_CBV_LEN);
    assert_eq!(
        unsized_window_left(cell + WINDOW - 0x100 + 0x10, reach_default).min(ROOT_CBV_LEN),
        ROOT_CBV_LEN
    );
    assert_eq!(
        unsized_window_left(cell + WINDOW - 16, reach_default).min(ROOT_CBV_LEN),
        ROOT_CBV_LEN
    );

    // VICTORY_WINDOW_REACH_KB=0 (`reach == 0`): clamps at the 4 MiB cell boundary.
    assert_eq!(unsized_window_left(cell + 0x1010, 0).min(ROOT_CBV_LEN), ROOT_CBV_LEN);
    assert_eq!(
        unsized_window_left(cell + WINDOW - 4096 + 0x10, 0).min(ROOT_CBV_LEN),
        4096 - 0x10
    );
    assert_eq!(unsized_window_left(cell + WINDOW - 17, 0).min(ROOT_CBV_LEN), 17);
    assert_eq!(unsized_window_left(cell + WINDOW - 16, 0).min(ROOT_CBV_LEN), 16);

    // Non-zero small reach: reaches past the cell by `reach`.
    assert_eq!(unsized_window_left(cell + WINDOW - 16, 64 << 10), (64 << 10) + 16);

    // Near u64::MAX: saturates without overflowing.
    assert_eq!(unsized_window_left(u64::MAX - 15, reach_default).min(ROOT_CBV_LEN), 15);
    assert_eq!(unsized_window_left(u64::MAX - 15, 0).min(ROOT_CBV_LEN), 15);
}

/// Unaligned loose root CBVs allocate no `LOOSE` window when `!grow()`
/// (preserving exact pre-patch scratch length near window ends), preserve
/// pre-existing grown backing lengths under `VICTORY_WINDOW_GROW=1` (e.g.
/// `cell_end - 17` seeded by a sized lookup under `REACH_KB=0`), hit
/// small registered `BUFFERS` (`< 64 KiB`), and keep aligned loose root
/// CBVs on the exact same `Arc<Shadow>` as `shadow::find(addr, 0)`.
#[test]
fn find_root_cbv_unaligned_skips_loose_registered_hits_buffers_and_aligned_shares_backing() {
    // Overflow guard works without touching the host device.
    assert!(find_root_cbv(u64::MAX).is_none());

    if crate::host::host().is_none() {
        return; // no host GPU
    }

    // Reserve 12 MiB of exclusive virtual address space so `[cell0, cell0 + 8 MiB)`
    // contains two complete 4 MiB cells owned exclusively by this test (isolated
    // from any unrelated concurrent test's `LOOSE` allocations).
    const RESERVE_LEN: usize = (3 * WINDOW) as usize;
    // SAFETY: reserving exclusive virtual address space for synthetic testing.
    let base = unsafe { VirtualAlloc(std::ptr::null(), RESERVE_LEN, MEM_RESERVE, PAGE_NOACCESS) } as u64;
    assert_ne!(base, 0);
    let cell0 = (base + WINDOW - 1) & !(WINDOW - 1);
    let cell1 = cell0 + WINDOW;
    assert!(cell1 + WINDOW <= base + RESERVE_LEN as u64);

    // Commit only small 4 KiB pages inside our reserved cells.
    for page in [cell0, cell0 + 0x1_0000, cell0 + 0x1_2000, cell1 - 4096, cell1] {
        // SAFETY: `page` lies inside our reserved 12 MiB region.
        let p = unsafe { VirtualAlloc(page as *mut _, 4096, MEM_COMMIT, PAGE_READWRITE) } as u64;
        assert_eq!(p, page);
    }

    // 1. Unaligned loose addresses:
    //    - When `!grow()`: must return `Scratch(expected_len)` and create NO
    //      `LOOSE` window covering any of those addresses.
    //    - When `grow()`: leaves grown windows on the original lookup path so
    //      a preceding sized `find(cell1 - 17, 512)` that grew 256 KiB past
    //      `cell1` still yields `left().min(ROOT_CBV_LEN) == 65536` even when
    //      `VICTORY_WINDOW_REACH_KB=0`.
    if !grow() {
        for addr in [
            cell0 + 0x10,
            cell0 + 0x20,
            cell0 + 0x80,
            cell0 + 0xf0,
            cell1 - 4096 + 0x10,
            cell1 - 17,
            cell1 - 16,
        ] {
            assert_eq!(loose_covering(addr), None, "fresh reserved cell must have no LOOSE window before test");
            let expected = expected_root_cbv_scratch_len(addr);
            match find_root_cbv(addr) {
                Some(RootCbv::Scratch(len)) => assert_eq!(len, expected, "scratch len mismatch at {addr:#x}"),
                _ => panic!("unaligned loose address {addr:#x} must route to Scratch when !grow()"),
            }
            assert_eq!(
                loose_covering(addr),
                None,
                "unaligned loose root CBV at {addr:#x} must not allocate any LOOSE window"
            );
        }
    } else {
        let near_end = cell1 - 17;
        assert_eq!(loose_covering(near_end), None);
        // Seed a sized lookup crossing the 4 MiB cell boundary (grows 256 KiB past `cell1`).
        let seeded = find(near_end, 512).expect("seeded grown window");
        let expected_left = seeded.left(near_end).min(ROOT_CBV_LEN);
        assert_eq!(
            expected_left, ROOT_CBV_LEN,
            "seeded grown window past cell boundary must leave >= 64 KiB"
        );
        let got = match find_root_cbv(near_end) {
            Some(RootCbv::Shadow(s)) => s,
            _ => panic!("under VICTORY_WINDOW_GROW=1, find_root_cbv must stay on grown lookup path"),
        };
        let orig = find(near_end, 1).expect("original unsized grown lookup");
        assert!(
            Arc::ptr_eq(&got, &orig),
            "find_root_cbv under grow() must select the exact same backing as find(_, 1)"
        );
        if super::reach() == 0 {
            assert!(
                Arc::ptr_eq(&seeded, &got),
                "under VICTORY_WINDOW_GROW=1 + VICTORY_WINDOW_REACH_KB=0, find_root_cbv must reuse the seeded grown backing"
            );
        }
        assert_eq!(
            got.left(near_end).min(ROOT_CBV_LEN),
            orig.left(near_end).min(ROOT_CBV_LEN),
            "scratch length must match the selected grown backing's left()"
        );
        assert_eq!(got.left(near_end).min(ROOT_CBV_LEN), ROOT_CBV_LEN);
        let (win_start, win_len) = got.span();
        drop(orig);
        drop(got);
        drop(seeded);
        remove_loose_for_test(win_start, win_len);
    }

    // 2. Small registered BUFFERS entry (< 64 KiB, aligned start): both
    //    aligned and unaligned offsets inside it must hit BUFFERS and clamp
    //    to the exact remaining buffer size without creating a LOOSE window.
    let reg_aligned = cell0 + 0x1_0000;
    let reg_len = 4096u64;
    register(0x2024_cb01, reg_aligned, reg_len);
    match find_root_cbv(reg_aligned) {
        Some(RootCbv::Shadow(s)) => {
            assert_eq!(s.span(), (reg_aligned, reg_len));
            assert_eq!(s.left(reg_aligned), reg_len);
            assert_eq!(s.gpu(reg_aligned) % 256, 0);
        }
        _ => panic!("aligned offset inside small registered buffer must hit BUFFERS"),
    }
    match find_root_cbv(reg_aligned + 0x10) {
        Some(RootCbv::Shadow(s)) => {
            assert_eq!(s.span(), (reg_aligned, reg_len));
            assert_eq!(s.left(reg_aligned + 0x10), reg_len - 0x10);
            assert_eq!(s.gpu(reg_aligned + 0x10) % 256, 0x10);
        }
        _ => panic!("unaligned offset inside small registered buffer must still hit BUFFERS"),
    }
    assert_eq!(loose_covering(reg_aligned), None);
    unregister(0x2024_cb01, reg_aligned);

    // 3. Small registered BUFFERS entry with an unaligned title start:
    //    binding at its start has offset 0 so `shadow.gpu(addr) % 256 == 0`
    //    and can still bind directly without scratch or LOOSE.
    let reg_unaligned = cell0 + 0x1_2010;
    register(0x2024_cb02, reg_unaligned, reg_len);
    match find_root_cbv(reg_unaligned) {
        Some(RootCbv::Shadow(s)) => {
            assert_eq!(s.span(), (reg_unaligned, reg_len));
            assert_eq!(s.left(reg_unaligned), reg_len);
            assert_eq!(s.gpu(reg_unaligned) % 256, 0);
        }
        _ => panic!("unaligned-start registered buffer must hit BUFFERS directly"),
    }
    assert_eq!(loose_covering(reg_unaligned), None);
    unregister(0x2024_cb02, reg_unaligned);

    // 4. Aligned loose root CBV starting 256 bytes before the 4 MiB cell
    //    boundary (`cell1 - 256`): must share the exact same `Arc<Shadow>`
    //    as `shadow::find(addr, 0)` (no duplicate 8 MiB window, preserving
    //    backing identity with root UAVs and root SRVs).
    let boundary_aligned = cell1 - 256;
    assert_eq!(loose_covering(boundary_aligned), None);
    let uav_shadow = find(boundary_aligned, 0).expect("unsized window for boundary address");
    let cbv_shadow = match find_root_cbv(boundary_aligned) {
        Some(RootCbv::Shadow(s)) => s,
        _ => panic!("aligned loose root CBV near cell boundary must return Shadow"),
    };
    assert!(
        Arc::ptr_eq(&uav_shadow, &cbv_shadow),
        "aligned loose root CBV near 4 MiB boundary must share exact backing with shadow::find(_, 0)"
    );
    assert_eq!(cbv_shadow.gpu(boundary_aligned) % 256, 0);
    let (win0_start, win0_len) = uav_shadow.span();
    drop(cbv_shadow);
    drop(uav_shadow);
    remove_loose_for_test(win0_start, win0_len);

    // Also check reverse order in cell1: `find_root_cbv` first, then `find(_, 0)`.
    let aligned_in_cell1 = cell1 + 0x100;
    assert_eq!(loose_covering(aligned_in_cell1), None);
    let cbv_first = match find_root_cbv(aligned_in_cell1) {
        Some(RootCbv::Shadow(s)) => s,
        _ => panic!("aligned loose root CBV in cell1 must return Shadow"),
    };
    let uav_second = find(aligned_in_cell1, 0).expect("unsized window in cell1");
    assert!(
        Arc::ptr_eq(&cbv_first, &uav_second),
        "find(_, 0) after find_root_cbv must hit the exact same backing"
    );
    let (win1_start, win1_len) = cbv_first.span();
    drop(uav_second);
    drop(cbv_first);
    remove_loose_for_test(win1_start, win1_len);

    // SAFETY: `base` came from `VirtualAlloc` above and all windows are removed.
    unsafe {
        VirtualFree(base as *mut _, 0, MEM_RELEASE);
    }
}
