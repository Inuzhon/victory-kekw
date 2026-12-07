use super::*;

/// The title's submissions are counted frame by frame: a menu's three a
/// frame leave the card alone, a frame of the game's thirty keeps it awake.
#[test]
fn submissions_are_counted_frame_by_frame() {
    let counts = PerFrame::new();
    assert_eq!(counts.last(), 0, "no whole frame yet");
    for _ in 0..3 {
        counts.sent(1);
    }
    assert_eq!(counts.last(), 0, "the first frame is not over");
    counts.sent(2);
    assert_eq!(counts.last(), 3);
    assert!(counts.last() < MANY, "a menu's frame");
    for _ in 0..29 {
        counts.sent(2);
    }
    counts.sent(3);
    assert_eq!(counts.last(), 30);
    assert!(counts.last() >= MANY, "a frame of the game");
    // Frames presented without a submission are passed over: the last
    // one with any (frame 3, one) is what counts.
    counts.sent(5);
    assert_eq!(counts.last(), 1);
}

/// Kept awake while the title submits, in frames of many submissions:
/// not in a menu's frames of three, not once it is quiet, and in the
/// comparing mode only on its turns.
#[test]
fn the_card_is_kept_awake_only_through_busy_frames() {
    let (last, now) = (1_000, 1_100);
    assert!(wanted_at(last, now, 30, Mode::On), "a frame of the game");
    assert!(!wanted_at(last, now, 3, Mode::On), "a menu's frame");
    assert!(!wanted_at(last, now, MANY - 1, Mode::On));
    assert!(wanted_at(last, now, MANY, Mode::On));
    assert!(!wanted_at(last, last + QUIET_MS, 30, Mode::On), "quiet");
    assert!(!wanted_at(0, now, 30, Mode::On), "nothing submitted yet");
    // `turns`: on in odd turns only.
    assert!(!wanted_at(last, now, 30, Mode::ByTurns));
    assert!(wanted_at(TURN_MS + 10, TURN_MS + 20, 30, Mode::ByTurns));
}

/// Card memory the CPU maps holds what the CPU wrote, with the card kept
/// awake meanwhile; the thread ends when it is let go.
#[test]
fn mapped_card_memory_is_written_by_the_cpu_and_read_by_the_card() {
    let Some(host) = crate::host::host() else {
        return;
    };
    let awake = start(&host.device, || true);
    assert!(awake.is_some());
    let Some((buffer, data)) = host.mapped_card_buffer(4096, true) else {
        return;
    };
    let (seen, back) = host.shared_buffer(4096).unwrap();
    // SAFETY: mappings of 4096 bytes; a list, a queue and a fence of the
    // test's own, and nothing is read before the copy has run.
    let read = unsafe {
        for i in 0..4096 {
            data.add(i).write((i * 7 + i / 251) as u8);
        }
        let device = &host.device;
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.CopyBufferRegion(&seen, 0, &buffer, 0, 4096);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        queue.Signal(&fence, 1).unwrap();
        // No event: returns when the fence is there.
        fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
        std::slice::from_raw_parts(back, 4096).to_vec()
    };
    assert!(read.iter().enumerate().all(|(i, &b)| b == (i * 7 + i / 251) as u8));
    drop(awake);
}
