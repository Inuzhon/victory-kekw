use super::*;

#[test]
fn the_gate_sends_only_what_clears_it() {
    // Unset and 0 keep every upload on the original path.
    assert!(!gate(None, 4096));
    // 1 means every non-empty upload, which is what the first version did.
    assert!(!gate(Some(0), 0));
    assert!(gate(Some(0), 1));
    assert!(gate(Some(0), 4096));
    // A size gate sends only the large handoffs, and still refuses absurd ones.
    assert!(!gate(Some(4 << 20), 4096));
    assert!(gate(Some(4 << 20), 4 << 20));
    assert!(gate(Some(4 << 20), 8 << 20));
    assert!(!gate(Some(4 << 20), (512 << 20) + 1));
}

#[test]
fn a_threshold_too_large_to_hold_is_not_a_threshold() {
    // What `threshold` does with its MiB count, without reading the environment (which a test
    // cannot change once the switch has been read).
    let from_mib = |mib: u64| match mib {
        0 => None,
        1 => Some(0),
        mib => mib.checked_mul(1 << 20),
    };
    assert_eq!(from_mib(0), None);
    assert_eq!(from_mib(1), Some(0));
    assert_eq!(from_mib(4), Some(4 << 20));
    // A count that would wrap must not turn into a small gate.
    assert_eq!(from_mib(u64::MAX), None);
    assert_eq!(from_mib(u64::MAX / (1 << 20) + 1), None);
}

#[test]
fn rounding_keeps_reusable_classes() {
    assert_eq!(bounce_size(1), 4 << 20);
    assert_eq!(bounce_size(129 << 20), RETAINED_BYTES);
    assert_eq!(bounce_size(RETAINED_BYTES), RETAINED_BYTES);
    assert_eq!(bounce_size(RETAINED_BYTES + 1), RETAINED_BYTES + 1);
}

#[test]
#[ignore = "native D3D12 transfer of 257 MiB; run in an isolated process"]
fn unretainable_bounce_has_no_rounding_slack() {
    let host = host().expect("D3D12 required");
    const SIZE: usize = 257 << 20;
    // SAFETY: initialize the entire immutable source before COPY, retain both
    // resources through DIRECT completion, and only then read or retire.
    unsafe {
        let (source, data) = host.upload_buffer(SIZE as u64).unwrap();
        std::ptr::write_bytes(data, 0x31, SIZE);
        std::ptr::write_bytes(data.add(SIZE - 16), 0xb7, 16);
        let slot = send(host, host.queue(), &source, SIZE as u64).unwrap();
        let bounce = slot.bounce().unwrap();
        let width = bounce.GetDesc().Width;
        let back = host.read_back_buffer(32).unwrap();
        let (alloc, list) = host.make_prelude().unwrap();
        alloc.Reset().unwrap();
        list.Reset(&alloc, None).unwrap();
        list.CopyBufferRegion(&back, 0, bounce, 0, 16);
        list.CopyBufferRegion(&back, 16, bounce, (SIZE - 16) as u64, 16);
        list.Close().unwrap();
        host.queue().ExecuteCommandLists(&[Some(list.cast().unwrap())]);
        let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        host.queue().Signal(&fence, 1).unwrap();
        fence.SetEventOnCompletion(1, HANDLE::default()).unwrap();
        assert_eq!(fence.GetCompletedValue(), 1);
        let mut ptr = std::ptr::null_mut();
        back.Map(0, None, Some(&mut ptr)).unwrap();
        let got = std::slice::from_raw_parts(ptr.cast::<u8>(),32);
        assert_eq!(&got[..16], &[0x31;16]);
        assert_eq!(&got[16..], &[0xb7;16]);
        back.Unmap(0, None);
        give_back(slot);
        assert!(QUEUE.lock().unwrap().as_ref().unwrap().as_ref().unwrap().free.is_empty());
        assert_eq!(width, SIZE as u64);
    }
}

#[test]
fn uploads_preserve_bytes_and_reuse_only_after_drawing() {
    let host = host().expect("D3D12 device required for upload queue test");
    // SAFETY: test-owned buffers; all commands finish before resources are reused.
    unsafe {
        let (source, data) = host.upload_buffer(1024).unwrap();
        let (readback, result) = host.shared_buffer(1024).unwrap();
        let card = host.uav_buffer(1024).unwrap();
        let (allocator, list) = host.make_prelude().unwrap();
        let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        assert!(send(host, &host.queue, &source, 0).is_none());
        assert!(send(host, &host.queue, &source, (512 << 20) + 1).is_none());
        for round in 1..=3u64 {
            let expected: Vec<u8> = (0..1024).map(|i| (i as u8).wrapping_mul(37).wrapping_add(round as u8)).collect();
            std::ptr::copy_nonoverlapping(expected.as_ptr(), data, 1024);
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            // Unaligned sizes/offsets, separated ranges, and a repeated source span.
            let slot = send(host, &host.queue, &source, 1024).expect("copy queue must upload");
            let bounce = slot.bounce().unwrap();
            for (dst, src, len) in [(0, 3, 13), (300, 311, 257), (600, 3, 13)] {
                list.CopyBufferRegion(&card, dst, bounce, src, len);
            }
            crate::barstat::rb(&list, &[transition(&card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            list.CopyBufferRegion(&readback, 0, &card, 0, 1024);
            list.Close().unwrap();
            host.queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            host.queue.Signal(&fence, round).unwrap();
            fence.SetEventOnCompletion(round, HANDLE::default()).unwrap();
            let bytes = std::slice::from_raw_parts(result, 1024);
            assert_eq!(&bytes[..13], &expected[3..16]);
            assert_eq!(&bytes[300..557], &expected[311..568]);
            assert_eq!(&bytes[600..613], &expected[3..16]);
            give_back(slot);
        }
    }
}
