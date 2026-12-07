use super::*;

#[test]
fn a_moved_bc1_view_can_keep_its_old_levels_during_an_upgrade() {
    let resource = [3, 0, 0, 0, 512, 0, 512, 0xA_0001, 71, 1, 0, 0x105, 0, 0];
    let mip_view = |at, first| {
        let mut view = [0; 16];
        view[0] = 71;
        view[1] = D3D12_SRV_DIMENSION_TEXTURE2D.0 as u32;
        view[4] = first;
        view[5] = u32::MAX;
        view[10] = at;
        View::Placed(false, resource, view)
    };
    let old = mip_view(0x10000, 3);
    let upgrade = mip_view(0x20000, 2);
    let comparison = MovedMips::new(&old, &upgrade).expect("same BC1 texture layout");
    assert_eq!(comparison.first_mip, 3);
    assert_eq!(comparison.layout.desc.element_bytes, 8);
    assert!(MovedMips::new(&old, &mip_view(0x30000, 4)).is_none());
}

#[test]
fn older_submissions_only_reuse_the_current_mip_proof() {
    let stage = MipKeepStage::OlderSubmissions { state: 7, after: 10 };
    let proof = VisibleMipEvidence {
        keys: [1, 2], handle: 3, state: 7, resource: 4, present: 6, checked_at: 20_000,
        held: HeldMipMatch { serial: 5, base: 2, first: 2, bytes: 4096 },
        first_mip: 2, prefix_bytes: 4096, visible_bytes: 2048,
        old_address: 0x10000, new_address: 0x20000,
    };
    let state = stage.prior_state().unwrap();
    assert_eq!(stage.after(), 10);
    assert!(proof.applies([1, 2], 3, state, 6, 36_000));
    assert!(!proof.applies([1, 8], 3, state, 6, 36_000));
    assert!(!proof.applies([8, 2], 3, state, 6, 36_000));
    assert!(!proof.applies([1, 2], 9, state, 6, 36_000));
    assert!(!proof.applies([1, 2], 3, state + 1, 6, 36_000));
    assert!(!proof.applies([1, 2], 3, state, 7, 36_000));
    assert!(!proof.applies([1, 2], 3, state, 6, 36_001));
}

#[test]
fn stale_show_later_keeps_the_replacement_and_the_upload_key() {
    use crate::descriptor::{HEAP_IIDS, HeapDesc, Placement, SHADER_VISIBLE, VIEWS_KIND, create_heap, release};
    use crate::object::{S_OK, This};

    #[repr(C)]
    struct Extended(HeapDesc, Placement);

    struct TitleHeap(This);
    impl Drop for TitleHeap {
        fn drop(&mut self) {
            release(self.0);
        }
    }

    // This small null limit leaves one title slot and 14 dynamic slots.
    let (Some(device), Some(host_heap)) = (host(), HostHeap::new_with(false, 1, Some(15), None)) else {
        eprintln!("no host adapter or descriptor heap; skipped");
        return;
    };
    let extended = Extended(
        HeapDesc { kind: VIEWS_KIND, count: 1, flags: SHADER_VISIBLE, nodes: 1 },
        Placement { address: 0, size: 0 },
    );
    let mut raw = std::ptr::null();
    assert_eq!(create_heap(std::ptr::null(), &extended.0, &HEAP_IIDS[0], &mut raw), S_OK);
    let title = TitleHeap(raw);
    let guest = crate::descriptor::heap(title.0);
    let index = 0;
    let handle = guest.handle(index).expect("registered descriptor slot");

    // Two synthetic 2D views of equal shape, with different title backing.
    let view = |address: u32| {
        let mut desc = [0; 16];
        (desc[0], desc[1], desc[2], desc[5], desc[10]) = (98, 4, 5768, 1, address);
        View::Placed(false, [3, 0, 0, 0, 64, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0], desc)
    };
    crate::descriptor::record(handle, view(0x10000));
    assert_eq!(crate::descriptor::view(handle), Some(view(0x10000)));
    let (_, uploaded) = host_heap.prepare_texture_slot(index, handle).expect("first placed view");
    crate::descriptor::record(handle, view(0x20000));
    assert_eq!(crate::descriptor::view(handle), Some(view(0x20000)));
    let (_, replacement) = host_heap.prepare_texture_slot(index, handle).expect("replacement placed view");
    assert_ne!(uploaded, replacement);

    // The title recorded both descriptors while its deferred host slot was empty.
    assert!(guest.host.set(Some(host_heap)).is_ok());
    let heap = guest.host().expect("test host heap");
    let list = device.new_list().expect("host list for a deferred flip");
    let owner = std::ptr::from_ref(heap) as usize;
    let list_address = std::ptr::from_ref(&list) as usize;
    let pending_flip = || {
        let pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        pending.iter().find(|p| p.origin.0 == list_address && p.flip.heap == owner && p.flip.index == index)
            .map(|p| (p.id, p.flip.key))
    };

    // A newer guest record with an empty host slot must not inherit the old upload.
    assert_eq!(heap.made.get(index), Some(0));
    heap.texture_slot_show_after(&list, index, handle, uploaded);
    assert_eq!(pending_flip(), None);
    {
        let _made = heap.made.lock(index);
        heap.made.set(index, replacement);
        heap.quick_is(index, replacement);
    }
    heap.texture_slot_show_after(&list, index, handle, uploaded);
    assert_eq!(heap.made.get(index), Some(replacement));
    assert_eq!(heap.quick[index as usize].load(Ordering::Acquire), replacement);
    assert_eq!(pending_flip(), None);

    // An upload that only schedules a flip still belongs to the first key.
    heap.texture_slot_flip(&list, index, handle, uploaded);
    let (id, key) = pending_flip().expect("pending upload flip");
    assert_eq!(key, uploaded);
    let landed = take_pending_list_flip(id).expect("upload flip");
    FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(landed);
    assert_eq!(heap.texture_slots_flip(), 0);
    assert_eq!(heap.made.get(index), Some(replacement));
}

#[test]
fn pending_list_flips_promote_once_and_clean_up() {
    let heap = 0xdead_beefusize;
    let id1 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id2 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    {
        let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        pending.push(PendingListFlip {
            id: id1,
            origin: (1, 1),
            flip: Flip { after: 0, heap, index: 7, handle: 0, key: 11, late: Some(1) },
        });
        pending.push(PendingListFlip {
            id: id2,
            origin: (2, 1),
            flip: Flip { after: 0, heap, index: 8, handle: 0, key: 12, late: Some(1) },
        });
        PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    }
    let taken = take_pending_list_flip(id1).expect("id1 should be present");
    assert_eq!(taken.index, 7);
    assert!(take_pending_list_flip(id1).is_none(), "second take must be a no-op");
    remove_pending_list_flip(id2);
    assert!(take_pending_list_flip(id2).is_none(), "removed entry must be gone");
}

#[test]
fn deferred_flip_closure_keeps_pending_entry_alive_until_called_or_dropped() {
    let heap = 0xcafe_babeusize;
    let id1 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id2 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    {
        let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        for (id, idx) in [(id1, 10), (id2, 11)] {
            pending.push(PendingListFlip {
                id,
                origin: (3, 1),
                flip: Flip { after: 0, heap, index: idx, handle: 0, key: 20, late: Some(1) },
            });
        }
        PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    }
    struct TestGuard(u64);
    impl TestGuard {
        fn id(&self) -> u64 {
            self.0
        }
    }
    impl Drop for TestGuard {
        fn drop(&mut self) {
            remove_pending_list_flip(self.0);
        }
    }
    let make_cb = |id: u64| -> Box<dyn Fn() -> Option<u32> + Send + 'static> {
        let guard = TestGuard(id);
        Box::new(move || take_pending_list_flip(guard.id()).map(|f| f.index))
    };
    let cb1 = make_cb(id1);
    let cb2 = make_cb(id2);
    // Must still be present after make_cb returns (guard moved, not dropped).
    assert_eq!(cb1(), Some(10));
    assert_eq!(cb1(), None);
    drop(cb2);
    assert!(take_pending_list_flip(id2).is_none(), "dropping uncalled closure cleans up entry");
}

/// `VICTORY_KEEP_SHOWN=checked`: a texture of the same description elsewhere stands for the
/// new one only where both memories begin and end alike (a move), not where a streamer
/// gave the slot another texture of that size and format, nor where a memory is unreadable.
#[test]
fn a_moved_texture_is_kept_only_with_the_same_ends() {
    let memory: Vec<u8> = (0..64 * 1024u32).map(|i| (i * 31 + i / 4096) as u8).collect();
    let mut moved = memory.clone();
    let mut other = memory.clone();
    // (The middle of a move may still differ: only the ends are compared.)
    moved[20_000] ^= 0xff;
    other[64 * 1024 - 1] ^= 1;
    let all = [memory.as_slice(), moved.as_slice(), other.as_slice()];
    let base = |i: usize| (i as u64 + 1) << 32;
    let read = |at: u64, out: &mut [u8]| {
        let Some(bytes) = all.get(((at >> 32) as usize).wrapping_sub(1)) else {
            return false;
        };
        let offset = (at & 0xffff_ffff) as usize;
        match bytes.get(offset..offset + out.len()) {
            Some(src) => {
                out.copy_from_slice(src);
                true
            }
            None => false,
        }
    };
    let len = memory.len() as u64;
    assert!(super::same_ends(base(0), base(1), len, read));
    assert!(!super::same_ends(base(0), base(2), len, read));
    // Unreadable (no such memory) or no address: not kept.
    assert!(!super::same_ends(base(0), base(7), len, read));
    assert!(!super::same_ends(0, base(1), len, read));
    // Under 8 KiB: compared whole.
    assert!(super::same_ends(base(0), base(1), 6000, read));
}
