use super::*;

#[test]
fn convolution_stream_as_the_title_drives_it() {
    let mut base = vec![0u8; 0x10_0000];
    let mut dsp = std::ptr::null_mut();
    assert_eq!(
        XDspConnectWithMaximumStreamLimit(
            base.as_mut_ptr().cast(),
            0x10_0000,
            24,
            0x80,
            1,
            &mut dsp
        ),
        S_OK
    );
    let ir = vec![0f32; 0x800];
    // Stereo convolution with option 2, as the title asks for.
    let desc = StreamDesc {
        kind: CONVOLUTION,
        options: 2,
        frames: 0x400,
        channels: 2,
        ir_floats: 0x800,
        ir: ir.as_ptr(),
    };
    let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
    assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
    let mut output = vec![1f32; 0x800];
    let input = vec![0.5f32; 0x800];
    let command = Command {
        gains: [1.0, 1.0],
        input: input.as_ptr(),
        output: output.as_mut_ptr(),
        reserved: 0,
    };
    let mut ticket = 0;
    assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
    // SAFETY: the stream's status block.
    let (completed, result) = unsafe {
        (
            (*status).completed.load(Ordering::Acquire),
            (*status).result.load(Ordering::Acquire),
        )
    };
    assert_eq!((completed, result), (ticket, S_OK));
    assert!(output.iter().all(|&s| s == 0.0));
    assert_eq!(XDspDeactivate(stream), S_OK);

    // Mono streams refuse stereo options; transforms are mono only.
    let bad = StreamDesc {
        channels: 1,
        ..desc
    };
    assert_eq!(
        XDspActivate(dsp, &bad, &mut status, &mut stream),
        E_INVALIDARG
    );
    let transform = StreamDesc {
        kind: 2,
        options: 0,
        channels: 1,
        ir_floats: 0,
        ir: std::ptr::null(),
        ..desc
    };
    assert_eq!(
        XDspActivate(dsp, &transform, &mut status, &mut stream),
        S_OK
    );
    assert_eq!(XDspDeactivate(stream), S_OK);
    assert_eq!(XDspDisconnect(dsp), S_OK);
}

#[test]
fn a_mono_convolution_is_computed() {
    let mut base = vec![0u8; 0x10_0000];
    let mut dsp = std::ptr::null_mut();
    assert_eq!(XDspConnectWithMaximumStreamLimit(base.as_mut_ptr().cast(), 0x10_0000, 24, 0x80, 1, &mut dsp), S_OK);
    // a response of one sample, 0.5, two samples late
    let ir = convolve::layout(&[0.0, 0.0, 0.5]);
    let desc = StreamDesc {
        kind: CONVOLUTION,
        options: 0,
        frames: 0x400,
        channels: 1,
        ir_floats: ir.len() as u32,
        ir: ir.as_ptr(),
    };
    let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
    assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
    let input: Vec<f32> = (0..0x400).map(|i| (i % 7) as f32 / 7.0).collect();
    let mut output = vec![0f32; 0x400];
    let command = Command { gains: [1.0, 1.0], input: input.as_ptr(), output: output.as_mut_ptr(), reserved: 0 };
    let mut ticket = 0;
    assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
    for n in 2..0x400 {
        let want = input[n - 2] * 0.5 * gain();
        assert!((output[n] - want).abs() < 1e-4, "sample {n}: {} vs {want}", output[n]);
    }
    // A scale from 1.0 down to 0.0 across the next block.
    let command = Command { gains: [1.0, 0.0], ..command };
    assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
    for n in 0..0x400 {
        let earlier = if n < 2 { input[0x400 - 2 + n] } else { input[n - 2] };
        let want = earlier * 0.5 * gain() * (1.0 - n as f32 / 0x400 as f32);
        // The FFT leaves noise of about 1e-4 across the block boundary.
        assert!((output[n] - want).abs() < 1e-3, "sample {n}: {} vs {want}", output[n]);
    }
    assert_eq!(XDspDeactivate(stream), S_OK);
    assert_eq!(XDspDisconnect(dsp), S_OK);
}

#[test]
fn concurrent_submit_commands_issue_unique_monotonic_tickets() {
    use std::sync::Barrier;

    const THREADS: usize = 8;
    const ITERS: usize = 4_000;
    const TOTAL: u32 = (THREADS * ITERS) as u32;

    let mut base = vec![0u8; 0x10_0000];
    let mut dsp = std::ptr::null_mut();
    assert_eq!(
        XDspConnectWithMaximumStreamLimit(
            base.as_mut_ptr().cast(),
            0x10_0000,
            24,
            4,
            2,
            &mut dsp
        ),
        S_OK
    );
    let desc = StreamDesc {
        kind: 2,
        options: 0,
        frames: 0x200,
        channels: 1,
        ir_floats: 0,
        ir: std::ptr::null(),
    };
    let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
    assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);

    let stream_addr = stream as usize;
    let start = Barrier::new(THREADS);
    let mut all_tickets = Vec::with_capacity(TOTAL as usize);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(THREADS);
        for _ in 0..THREADS {
            let start = &start;
            handles.push(scope.spawn(move || {
                let command = Command {
                    gains: [1.0, 1.0],
                    input: std::ptr::null(),
                    output: std::ptr::null_mut(),
                    reserved: 0,
                };
                let mut tickets = Vec::with_capacity(ITERS);
                start.wait();
                for _ in 0..ITERS {
                    let mut ticket = 0;
                    let hr =
                        XDspSubmitCommand(stream_addr as *mut Stream, &command, &mut ticket);
                    assert_eq!(hr, S_OK);
                    tickets.push(ticket);
                }
                tickets
            }));
        }
        for h in handles {
            all_tickets.extend(h.join().unwrap());
        }
    });

    // SAFETY: `status` stays alive until `XDspDeactivate` below.
    let status = unsafe { &*status };
    assert_eq!(status.submitted.load(Ordering::Acquire), TOTAL);
    assert_eq!(status.completed.load(Ordering::Acquire), TOTAL);
    assert_eq!(status.result.load(Ordering::Acquire), S_OK);

    all_tickets.sort_unstable();
    let expected: Vec<u32> = (1..=TOTAL).collect();
    assert_eq!(all_tickets, expected);

    assert_eq!(XDspDeactivate(stream), S_OK);
    assert_eq!(XDspDisconnect(dsp), S_OK);
}

#[test]
fn status_poller_observes_monotonic_completion_and_zeroed_output() {
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;

    const SUBMITTERS: usize = 4;
    const ITERS: usize = 2_000;
    const TOTAL: u32 = (SUBMITTERS * ITERS) as u32;
    const FRAMES: usize = 0x200;

    let mut base = vec![0u8; 0x10_0000];
    let mut dsp = std::ptr::null_mut();
    assert_eq!(
        XDspConnectWithMaximumStreamLimit(
            base.as_mut_ptr().cast(),
            0x10_0000,
            24,
            4,
            2,
            &mut dsp
        ),
        S_OK
    );
    let desc = StreamDesc {
        kind: 2,
        options: 0,
        frames: FRAMES as u32,
        channels: 1,
        ir_floats: 0,
        ir: std::ptr::null(),
    };

    let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
    assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
    let stream_addr = stream as usize;
    let status_addr = status as usize;
    let start = Barrier::new(SUBMITTERS + 1);
    let finished = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let start_ref = &start;
        let finished_ref = &finished;
        let poller = scope.spawn(move || {
            // SAFETY: `status` stays alive until `XDspDeactivate` after this scope joins.
            let status = unsafe { &*(status_addr as *const Status) };
            let mut prev = 0u32;
            start_ref.wait();
            loop {
                let c = status.completed.load(Ordering::Acquire);
                let r = status.result.load(Ordering::Relaxed);
                let s = status.submitted.load(Ordering::Acquire);
                assert!(c >= prev, "completed regressed from {prev} to {c}");
                assert!(s >= c, "completed {c} exceeded submitted {s}");
                assert_eq!(r, S_OK);
                prev = c;
                if finished_ref.load(Ordering::Acquire) == SUBMITTERS {
                    let c = status.completed.load(Ordering::Acquire);
                    let s = status.submitted.load(Ordering::Acquire);
                    assert!(c >= prev, "completed regressed from {prev} to {c}");
                    assert_eq!(c, TOTAL, "lost completed tickets");
                    assert_eq!(s, TOTAL, "lost submitted tickets");
                    break;
                }
                std::hint::spin_loop();
            }
        });
        for _ in 0..SUBMITTERS {
            let start_ref = &start;
            let finished_ref = &finished;
            scope.spawn(move || {
                let mut output = vec![1.0f32; FRAMES];
                start_ref.wait();
                for _ in 0..ITERS {
                    output.fill(1.0);
                    let command = Command {
                        gains: [1.0, 1.0],
                        input: std::ptr::null(),
                        output: output.as_mut_ptr(),
                        reserved: 0,
                    };
                    let mut ticket = 0;
                    assert_eq!(
                        XDspSubmitCommand(stream_addr as *mut Stream, &command, &mut ticket),
                        S_OK
                    );
                    assert!(output.iter().all(|&s| s == 0.0));
                }
                finished_ref.fetch_add(1, Ordering::Release);
            });
        }
        poller.join().unwrap();
    });
    assert_eq!(XDspDeactivate(stream), S_OK);

    const BLOCKS: usize = 256;
    let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
    assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
    let mut buffers: Vec<Vec<f32>> = (0..BLOCKS).map(|_| vec![1.0f32; FRAMES]).collect();
    let ptrs: Vec<usize> = buffers
        .iter_mut()
        .map(|b| b.as_mut_ptr() as usize)
        .collect();
    let stream_addr = stream as usize;
    let status_addr = status as usize;
    let pair_start = Barrier::new(2);
    std::thread::scope(|scope| {
        let pair_start = &pair_start;
        let ptrs = &ptrs;
        let submitter = scope.spawn(move || {
            pair_start.wait();
            for (i, &buf) in ptrs.iter().enumerate() {
                let command = Command {
                    gains: [1.0, 1.0],
                    input: std::ptr::null(),
                    output: buf as *mut f32,
                    reserved: 0,
                };
                let mut ticket = 0;
                assert_eq!(
                    XDspSubmitCommand(stream_addr as *mut Stream, &command, &mut ticket),
                    S_OK
                );
                assert_eq!(ticket, (i + 1) as u32);
            }
        });
        // SAFETY: `status` stays alive until `XDspDeactivate` after this scope joins.
        let status = unsafe { &*(status_addr as *const Status) };
        pair_start.wait();
        let mut checked = 0u32;
        while checked < BLOCKS as u32 {
            let c = status.completed.load(Ordering::Acquire);
            assert!(c >= checked, "completed regressed from {checked} to {c}");
            assert_eq!(status.result.load(Ordering::Relaxed), S_OK);
            while checked < c {
                let idx = checked as usize;
                // SAFETY: submitter stopped writing `buffers[idx]` before publishing `c`.
                let slice =
                    unsafe { std::slice::from_raw_parts(ptrs[idx] as *const f32, FRAMES) };
                assert!(
                    slice.iter().all(|&s| s == 0.0),
                    "ticket {} output not zeroed when completed reached {c}",
                    idx + 1
                );
                checked += 1;
            }
            std::hint::spin_loop();
        }
        submitter.join().unwrap();
    });
    assert_eq!(XDspDeactivate(stream), S_OK);
    assert_eq!(XDspDisconnect(dsp), S_OK);
}

#[test]
fn status_abi_layout_and_ticket_wraparound() {
    assert_eq!(size_of::<Status>(), 16);
    assert_eq!(align_of::<Status>(), 4);
    assert_eq!(std::mem::offset_of!(Status, submitted), 0);
    assert_eq!(std::mem::offset_of!(Status, completed), 4);
    assert_eq!(std::mem::offset_of!(Status, reserved), 8);
    assert_eq!(std::mem::offset_of!(Status, result), 12);

    let mut base = vec![0u8; 0x10_0000];
    let mut dsp = std::ptr::null_mut();
    assert_eq!(
        XDspConnectWithMaximumStreamLimit(
            base.as_mut_ptr().cast(),
            0x10_0000,
            24,
            4,
            2,
            &mut dsp
        ),
        S_OK
    );
    let desc = StreamDesc {
        kind: 2,
        options: 0,
        frames: 0x200,
        channels: 1,
        ir_floats: 0,
        ir: std::ptr::null(),
    };
    let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
    assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
    // SAFETY: our active stream, no other thread accesses it here.
    unsafe { &*stream }.submit.lock().unwrap().last = u32::MAX - 1;
    let command = Command {
        gains: [1.0, 1.0],
        input: std::ptr::null(),
        output: std::ptr::null_mut(),
        reserved: 0,
    };
    // SAFETY: `status` stays alive until `XDspDeactivate` below.
    let status = unsafe { &*status };
    for expected in [u32::MAX, 0, 1] {
        let mut ticket = 123;
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        assert_eq!(ticket, expected);
        assert_eq!(status.submitted.load(Ordering::Acquire), expected);
        assert_eq!(status.completed.load(Ordering::Acquire), expected);
        assert_eq!(status.result.load(Ordering::Acquire), S_OK);
    }
    assert_eq!(XDspDeactivate(stream), S_OK);
    assert_eq!(XDspDisconnect(dsp), S_OK);
}
