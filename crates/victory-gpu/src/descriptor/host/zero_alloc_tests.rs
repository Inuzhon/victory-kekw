use super::*;

/// A dynamic slot (past the title's `count`, with no `Made` key) that
/// shows a host texture is still reported by `slots_showing`, not a
/// title slot a draw makes again: slot eviction then counts the texture
/// as blocked and leaves it, as before the key was carried.
#[test]
fn a_dynamic_slot_showing_a_texture_still_blocks_its_eviction() {
    use windows::core::Interface;

    let Some(h) = host() else {
        return; // no host GPU
    };
    let Some(heap) = HostHeap::new(false, 4) else {
        return;
    };
    let s0 = heap.dynamic(1).unwrap();
    assert!(s0 >= heap.count, "a dynamic slot lies past the title's");
    assert_eq!(heap.made.get(s0), None, "and has no Made key");
    let (buf, _) = h.upload_buffer(256).expect("upload buffer");
    let raw = buf.as_raw() as usize;
    heap.keep_ref(s0, Some(&buf));
    let found = heap.slots_showing(&std::collections::HashSet::from([raw]), 0, 0);
    assert_eq!(found.len(), 1, "the dynamic slot is reported");
    let (index, shown, key, ok, _, indexed) = found[0];
    assert_eq!((index, shown, key), (s0, raw, 0));
    assert!(!ok && !indexed, "neither made again by a draw nor picked by index: blocked");
    heap.keep_ref(s0, None);
}

#[test]
fn keep_ref_skips_clone_on_identity_and_retires_on_replacement() {
    use windows::core::Interface;

    let Some(h) = host() else {
        return; // no host GPU
    };
    let Some(heap) = HostHeap::new(false, 4) else {
        return;
    };
    let s0 = heap.dynamic(1).unwrap();
    let (buf_a, _) = h.upload_buffer(256).expect("upload buffer A");
    let (buf_b, _) = h.upload_buffer(256).expect("upload buffer B");

    assert_eq!(crate::host::references(&buf_a), 1);
    assert_eq!(crate::host::references(&buf_b), 1);

    // First bind takes one COM reference into `kept[s0]`.
    heap.keep_ref(s0, Some(&buf_a));
    assert_eq!(crate::host::references(&buf_a), 2);
    assert_eq!(
        heap.kept_in(s0).as_ref().map(Interface::as_raw),
        Some(buf_a.as_raw())
    );
    #[cfg(feature = "diagnostics")]
    assert_eq!(heap.shows(s0, &buf_a), Some(true));

    // Repeated binds of the same COM resource short-circuit without cloning
    // or pushing duplicates into the retirement queue.
    for _ in 0..16 {
        heap.keep_ref(s0, Some(&buf_a));
    }
    assert_eq!(crate::host::references(&buf_a), 2);
    assert_eq!(
        heap.kept_in(s0).as_ref().map(Interface::as_raw),
        Some(buf_a.as_raw())
    );

    // Replacing with `buf_b` swaps the slot and retires `buf_a`.
    heap.keep_ref(s0, Some(&buf_b));
    assert_eq!(
        heap.kept_in(s0).as_ref().map(Interface::as_raw),
        Some(buf_b.as_raw())
    );
    assert_eq!(crate::host::references(&buf_b), 2);
    // `buf_a` is no longer held by the slot: refcount is 1 (dropped
    // immediately if bury_lag == 0) or 2 (local + retirement queue).
    assert!(matches!(crate::host::references(&buf_a), 1 | 2));
    #[cfg(feature = "diagnostics")]
    {
        assert_eq!(heap.shows(s0, &buf_b), Some(true));
        assert_eq!(heap.shows(s0, &buf_a), Some(false));
    }

    // Clearing to `None` retires `buf_b`; clearing again is a no-op.
    heap.keep_ref(s0, None);
    assert!(heap.kept_in(s0).is_none());
    heap.keep_ref(s0, None);
    assert!(heap.kept_in(s0).is_none());
    assert!(matches!(crate::host::references(&buf_b), 1 | 2));

    heap.release(heap.id(), s0, 1, true);
}

#[test]
fn repeated_descriptor_owner_returns_while_the_slot_is_locked() {
    if !crate::asked_for!("VICTORY_QUICK_KEEP") {
        return;
    }
    let (Some(host), Some(heap)) = (host(), HostHeap::new(false, 4)) else {
        eprintln!("no host descriptor heap; skipped");
        return;
    };
    let index = heap.dynamic(1).unwrap();
    let (buffer, _) = host.upload_buffer(256).expect("upload buffer");
    heap.keep(index, Some(buffer.clone()));
    let slot = heap.kept[index as usize].lock().unwrap_or_else(|e| e.into_inner());
    let completed = std::thread::scope(|scope| {
        let (done, completion) = std::sync::mpsc::channel();
        let heap = &heap;
        let buffer = &buffer;
        scope.spawn(move || {
            heap.keep_ref(index, Some(buffer));
            let _ = done.send(());
        });
        let completed = completion.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
        drop(slot);
        completed
    });
    assert!(completed, "a repeated owner still waited on the slot lock");
    assert_eq!(crate::host::references(&buffer), 2);
    heap.release(heap.id(), index, 1, true);
}
