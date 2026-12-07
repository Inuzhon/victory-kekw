use super::*;

#[cfg(windows)]
#[test]
fn mod_input_window_ownership_keeps_key_releases_paired_and_respects_f1() {
    let owns = |message, held, f1| {
        mod_owns_message(std::ptr::null_mut(), message, b'E' as usize, 0, f1, |_| held)
    };
    assert!(!owns(wm::WM_KEYDOWN, false, false));
    assert!(!owns(wm::WM_KEYUP, true, false));
    assert!(owns(wm::WM_KEYDOWN, true, false));
    assert!(owns(wm::WM_KEYUP, false, false));
    assert!(!owns(wm::WM_KEYDOWN, true, true));
    assert!(!owns(wm::WM_KEYUP, true, true));
}

#[cfg(windows)]
#[test]
fn mod_input_window_keys_and_all_five_mouse_buttons() {
    for (msg, key, wparam) in [
        (wm::WM_LBUTTONDOWN, 1, 0), (wm::WM_RBUTTONUP, 2, 0),
        (wm::WM_MBUTTONDBLCLK, 4, 0), (wm::WM_XBUTTONUP, 5, 1 << 16),
        (wm::WM_XBUTTONDOWN, 6, 2 << 16), (wm::WM_KEYDOWN, 0x57, 0x57),
        (wm::WM_SYSKEYUP, 0x77, 0x77),
    ] {
        assert_eq!(mod_message_key(msg, wparam, 0), Some(key));
    }
    assert_eq!(mod_message_key(wm::WM_CHAR, b'w' as usize, 0), None);
    assert_eq!(mod_message_key(wm::WM_CHAR, 0x0d, 0x1c << 16), Some(0x0d));
    assert_eq!(mod_message_key(wm::WM_KEYDOWN, 0x11, 0x11d << 16), Some(0xa3));
    assert_eq!(mod_mouse_wparam(0x0002_007f, |vk| matches!(vk, 1 | 4 | 5)), 0x0002_004e);
}

#[test]
fn mouse_reference_handles_focus_reset_and_warp() {
    if !mouse_capture_enabled() { assert_eq!(captured_mouse_delta(false), None); }
    let mut reference = None;
    assert_eq!(mouse_motion(&mut reference, (480, 390), None), (0, 0));
    assert_eq!(mouse_motion(&mut reference, (500, 400), None), (20, 10));
    reference = None; // Refocus never reports motion from another application.
    assert_eq!(mouse_motion(&mut reference, (500, 400), Some((960, 540))), (0, 0));
    assert_eq!(mouse_motion(&mut reference, (970, 535), Some((960, 540))), (10, -5));
    assert_eq!(mouse_motion(&mut reference, (960, 540), None), (0, 0));
    assert_eq!(reference, Some((960, 540))); // Failed/disabled warp uses the sample.
}

extern "system" fn noop(_: u8, _: *mut c_void) {}

#[test]
fn registrations_come_and_go() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mut a, mut b) = (0, 0);
    assert_eq!(
        RegisterAppStateChangeNotification(Some(noop), std::ptr::null_mut(), &mut a),
        0
    );
    assert_eq!(
        RegisterAppStateChangeNotification(Some(noop), std::ptr::null_mut(), &mut b),
        0
    );
    UnregisterAppStateChangeNotification(a);
    let left: Vec<_> = ROUTINES.lock().entries.iter().map(|r| r.0).collect();
    assert_eq!(left, [b]);
    UnregisterAppStateChangeNotification(b);
}

#[test]
fn constrained_registrations_come_and_go() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mut a, mut b) = (0, 0);
    assert_eq!(
        RegisterAppConstrainedChangeNotification(Some(noop), std::ptr::null_mut(), &mut a),
        0
    );
    assert_eq!(
        RegisterAppConstrainedChangeNotification(Some(noop), std::ptr::null_mut(), &mut b),
        0
    );
    assert_eq!(
        RegisterAppConstrainedChangeNotification(None, std::ptr::null_mut(), &mut a),
        ERROR_INVALID_PARAMETER
    );
    UnregisterAppConstrainedChangeNotification(a);
    let left: Vec<_> = CONSTRAINED.lock().entries.iter().map(|r| r.0).collect();
    assert_eq!(left, [b]);
    UnregisterAppConstrainedChangeNotification(b);
}

/// What `recording_routine` saw: (context, flag) per call, in order.
static CALLS: Mutex<Vec<(usize, u8)>> = Mutex::new(Vec::new());

extern "system" fn recording_routine(flag: u8, context: *mut c_void) {
    CALLS.lock().unwrap().push((context as usize, flag));
}

#[test]
fn constrained_routines_run_before_suspend_routines() {
    let constrain = Notifications::new();
    let suspend = Notifications::new();
    let mut id = 0;
    for ctx in [10usize, 11] {
        assert_eq!(
            constrain.register(Some(recording_routine), ctx as *mut c_void, &mut id),
            0
        );
    }
    for ctx in [20usize, 21] {
        assert_eq!(
            suspend.register(Some(recording_routine), ctx as *mut c_void, &mut id),
            0
        );
    }
    constrain_then_suspend(&constrain, &suspend);
    assert_eq!(*CALLS.lock().unwrap(), [(10, 1), (11, 1), (20, 1), (21, 1)]);
}

static TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn unregister_waits_for_in_flight_lifecycle_callbacks() {
    use std::sync::mpsc;

    struct Context {
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
        destroyed: AtomicBool,
        saw_destroyed: AtomicBool,
    }

    extern "system" fn slow_routine(_: u8, ctx: *mut c_void) {
        // SAFETY: points to `Context` kept alive until the test joins both threads.
        let ctx = unsafe { &*ctx.cast::<Context>() };
        let _ = ctx.entered.send(());
        let _ = ctx.release.lock().unwrap().recv();
        if ctx.destroyed.load(Ordering::Acquire) {
            ctx.saw_destroyed.store(true, Ordering::Release);
        }
    }

    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for is_constrained in [false, true] {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let ctx = std::sync::Arc::new(Context {
            entered: entered_tx,
            release: Mutex::new(release_rx),
            destroyed: AtomicBool::new(false),
            saw_destroyed: AtomicBool::new(false),
        });
        let mut reg = 0usize;
        let raw = std::sync::Arc::as_ptr(&ctx) as *mut c_void;
        let rc = if is_constrained {
            RegisterAppConstrainedChangeNotification(Some(slow_routine), raw, &mut reg)
        } else {
            RegisterAppStateChangeNotification(Some(slow_routine), raw, &mut reg)
        };
        assert_eq!(rc, 0);

        let dispatch = std::thread::spawn(|| {
            constrain_then_suspend(&CONSTRAINED, &ROUTINES);
        });

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("callback entered");

        let (unreg_tx, unreg_rx) = mpsc::channel();
        let ctx_unreg = ctx.clone();
        let unreg = std::thread::spawn(move || {
            if is_constrained {
                UnregisterAppConstrainedChangeNotification(reg);
            } else {
                UnregisterAppStateChangeNotification(reg);
            }
            ctx_unreg.destroyed.store(true, Ordering::Release);
            let _ = unreg_tx.send(());
        });

        let returned_early = unreg_rx.recv_timeout(Duration::from_millis(50)).is_ok();
        let _ = release_tx.send(());
        if !returned_early {
            unreg_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("unregister completed after callback returned");
        }
        dispatch.join().unwrap();
        unreg.join().unwrap();
        assert!(
            !returned_early && !ctx.saw_destroyed.load(Ordering::Acquire),
            "unregister returned while callback was still running (constrained={is_constrained}, returned_early={returned_early}, saw_destroyed={})",
            ctx.saw_destroyed.load(Ordering::Acquire),
        );
    }
}

#[test]
fn unregister_skips_unstarted_sibling_and_suspend_callbacks() {
    struct UnregOther {
        called: AtomicBool,
        targets: [(bool, AtomicUsize); 2],
    }
    struct Flag(AtomicBool);

    extern "system" fn unreg_siblings(_: u8, ctx: *mut c_void) {
        // SAFETY: points to `UnregOther` live for the duration of the test.
        let ctx = unsafe { &*ctx.cast::<UnregOther>() };
        ctx.called.store(true, Ordering::SeqCst);
        for (is_constrained, target) in &ctx.targets {
            let id = target.load(Ordering::Acquire);
            if id != 0 {
                if *is_constrained {
                    UnregisterAppConstrainedChangeNotification(id);
                } else {
                    UnregisterAppStateChangeNotification(id);
                }
            }
        }
    }
    extern "system" fn mark_called(_: u8, ctx: *mut c_void) {
        // SAFETY: points to `Flag` live for the duration of the test.
        let flag = unsafe { &*ctx.cast::<Flag>() };
        flag.0.store(true, Ordering::SeqCst);
    }

    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let c1_ctx = UnregOther {
        called: AtomicBool::new(false),
        targets: [(true, AtomicUsize::new(0)), (false, AtomicUsize::new(0))],
    };
    let c2_ctx = Flag(AtomicBool::new(false));
    let s1_ctx = Flag(AtomicBool::new(false));
    let s2_ctx = UnregOther {
        called: AtomicBool::new(false),
        targets: [(false, AtomicUsize::new(0)), (false, AtomicUsize::new(0))],
    };
    let s3_ctx = Flag(AtomicBool::new(false));

    let (mut c1, mut c2, mut s1, mut s2, mut s3) = (0, 0, 0, 0, 0);
    assert_eq!(
        RegisterAppConstrainedChangeNotification(
            Some(unreg_siblings),
            (&raw const c1_ctx) as *mut c_void,
            &mut c1
        ),
        0
    );
    assert_eq!(
        RegisterAppConstrainedChangeNotification(
            Some(mark_called),
            (&raw const c2_ctx) as *mut c_void,
            &mut c2
        ),
        0
    );
    assert_eq!(
        RegisterAppStateChangeNotification(
            Some(mark_called),
            (&raw const s1_ctx) as *mut c_void,
            &mut s1
        ),
        0
    );
    assert_eq!(
        RegisterAppStateChangeNotification(
            Some(unreg_siblings),
            (&raw const s2_ctx) as *mut c_void,
            &mut s2
        ),
        0
    );
    assert_eq!(
        RegisterAppStateChangeNotification(
            Some(mark_called),
            (&raw const s3_ctx) as *mut c_void,
            &mut s3
        ),
        0
    );
    c1_ctx.targets[0].1.store(c2, Ordering::Release);
    c1_ctx.targets[1].1.store(s1, Ordering::Release);
    s2_ctx.targets[0].1.store(s3, Ordering::Release);

    constrain_then_suspend(&CONSTRAINED, &ROUTINES);

    UnregisterAppConstrainedChangeNotification(c1);
    UnregisterAppConstrainedChangeNotification(c2);
    UnregisterAppStateChangeNotification(s1);
    UnregisterAppStateChangeNotification(s2);
    UnregisterAppStateChangeNotification(s3);

    assert!(c1_ctx.called.load(Ordering::SeqCst));
    assert!(s2_ctx.called.load(Ordering::SeqCst));
    assert!(
        !c2_ctx.0.load(Ordering::SeqCst),
        "unregistered sibling constrained callback must not run"
    );
    assert!(
        !s1_ctx.0.load(Ordering::SeqCst),
        "suspend callback unregistered during constrained phase must not run"
    );
    assert!(
        !s3_ctx.0.load(Ordering::SeqCst),
        "unregistered sibling suspend callback must not run"
    );
}

#[test]
fn self_unregister_does_not_deadlock_while_other_thread_waits_and_unrelated_returns() {
    use std::sync::mpsc;

    struct Context {
        is_constrained: bool,
        reg: AtomicUsize,
        self_unregistered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
        destroyed: AtomicBool,
        saw_destroyed: AtomicBool,
    }

    extern "system" fn self_unreg_routine(_: u8, ctx: *mut c_void) {
        // SAFETY: points to `Context` kept alive until all threads join.
        let ctx = unsafe { &*ctx.cast::<Context>() };
        let reg = ctx.reg.load(Ordering::Acquire);
        if ctx.is_constrained {
            UnregisterAppConstrainedChangeNotification(reg);
        } else {
            UnregisterAppStateChangeNotification(reg);
        }
        let _ = ctx.self_unregistered.send(());
        let _ = ctx.release.lock().unwrap().recv();
        if ctx.destroyed.load(Ordering::Acquire) {
            ctx.saw_destroyed.store(true, Ordering::Release);
        }
    }

    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for is_constrained in [false, true] {
        let (self_tx, self_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let ctx = std::sync::Arc::new(Context {
            is_constrained,
            reg: AtomicUsize::new(0),
            self_unregistered: self_tx,
            release: Mutex::new(release_rx),
            destroyed: AtomicBool::new(false),
            saw_destroyed: AtomicBool::new(false),
        });
        let mut reg = 0usize;
        let raw = std::sync::Arc::as_ptr(&ctx) as *mut c_void;
        let rc = if is_constrained {
            RegisterAppConstrainedChangeNotification(Some(self_unreg_routine), raw, &mut reg)
        } else {
            RegisterAppStateChangeNotification(Some(self_unreg_routine), raw, &mut reg)
        };
        assert_eq!(rc, 0);
        ctx.reg.store(reg, Ordering::Release);

        let dispatch = std::thread::spawn(|| {
            constrain_then_suspend(&CONSTRAINED, &ROUTINES);
        });

        self_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("callback self-unregistered without deadlocking");

        // Unregistering zero or an unrelated registration must not block
        // behind this in-flight callback.
        UnregisterAppStateChangeNotification(0);
        UnregisterAppConstrainedChangeNotification(0);
        UnregisterAppStateChangeNotification(usize::MAX);
        UnregisterAppConstrainedChangeNotification(usize::MAX);

        // Another thread unregistering the same registration must still wait
        // until the dispatch thread finishes running the callback.
        let (other_tx, other_rx) = mpsc::channel();
        let ctx_other = ctx.clone();
        let other = std::thread::spawn(move || {
            if is_constrained {
                UnregisterAppConstrainedChangeNotification(reg);
            } else {
                UnregisterAppStateChangeNotification(reg);
            }
            ctx_other.destroyed.store(true, Ordering::Release);
            let _ = other_tx.send(());
        });

        let returned_early = other_rx.recv_timeout(Duration::from_millis(50)).is_ok();
        let _ = release_tx.send(());
        if !returned_early {
            other_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("other thread's unregister finished after callback returned");
        }
        dispatch.join().unwrap();
        other.join().unwrap();
        assert!(
            !returned_early && !ctx.saw_destroyed.load(Ordering::Acquire),
            "other thread's unregister returned while self-unregistered callback was still running (constrained={is_constrained})",
        );
    }
}

#[test]
fn oversized_windows_shrink_to_the_screen() {
    let area = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    assert_eq!(fit_into(&area, 3840, 2160), (1848, 1040));
    assert_eq!(fit_into(&area, 1280, 720), (1280, 720));
    assert_eq!(
        fit_into(&area, wm::CW_USEDEFAULT, 0),
        (wm::CW_USEDEFAULT, 0)
    );
}

#[test]
fn configured_window_limit_fits_4k_into_1080p() {
    let area = RECT {
        left: 100,
        top: 50,
        right: 2660,
        bottom: 1490,
    };
    assert_eq!(fit_with_limit(&area, 3840, 2160, Some((1920, 1080))), (1920, 1080));
    assert_eq!(fit_with_limit(&area, 640, 480, Some((1920, 1080))), (640, 480));
    assert_eq!(fit_with_limit(&area, 3840, 2160, None), (2560, 1440));
}

#[test]
fn configured_window_limit_still_respects_the_work_area() {
    let area = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    assert_eq!(fit_with_limit(&area, 3840, 2160, Some((2560, 1440))), (1848, 1040));
    assert_eq!(
        fit_with_limit(&area, wm::CW_USEDEFAULT, 0, Some((1920, 1080))),
        (wm::CW_USEDEFAULT, 0)
    );
}

#[test]
fn configured_window_limit_preserves_non_widescreen_proportions() {
    let area = RECT {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1440,
    };
    assert_eq!(fit_with_limit(&area, 1600, 1200, Some((1920, 1080))), (1440, 1080));
}

#[test]
fn window_limit_requires_two_positive_dimensions() {
    assert_eq!(parse_window_limit("1920x1080"), Some((1920, 1080)));
    assert_eq!(parse_window_limit(" 1920 X 1080 "), Some((1920, 1080)));
    for bad in [
        "",
        "1920",
        "0x1080",
        "1920x0",
        "-1x1080",
        "1920x-1",
        "1920x1080x2",
        "2147483648x1080",
    ] {
        assert_eq!(parse_window_limit(bad), None, "{bad}");
    }
}

#[test]
fn fullscreen_box_preserves_aspect_on_ultrawide_and_tall_screens() {
    // 4K 16:9 on a 5120x2160 (21:9) display: native 1:1 3840x2160 centred with 640px bars.
    assert_eq!(fullscreen_box(5120, 2160, 3840, 2160, false), (640, 0, 3840, 2160));
    // 1440p 16:9 on a 5120x2160 (21:9) display: scaled 1.5x to 3840x2160 centred.
    assert_eq!(fullscreen_box(5120, 2160, 2560, 1440, false), (640, 0, 3840, 2160));
    // 1440p 16:9 on a 5120x1440 (32:9) display: 2560x1440 centred with 1280px bars.
    assert_eq!(fullscreen_box(5120, 1440, 2560, 1440, false), (1280, 0, 2560, 1440));
    // 16:9 on a 16:10 (2560x1600) display: letterboxed vertically at 2560x1440.
    assert_eq!(fullscreen_box(2560, 1600, 2560, 1440, false), (0, 80, 2560, 1440));
    // Explicit stretch fills the screen.
    assert_eq!(fullscreen_box(5120, 2160, 3840, 2160, true), (0, 0, 5120, 2160));
}

#[test]
fn borderless_style_drops_the_frame_and_keeps_the_rest() {
    let style = wm::WS_OVERLAPPEDWINDOW | wm::WS_VISIBLE;
    let ex = wm::WS_EX_WINDOWEDGE | wm::WS_EX_CLIENTEDGE | wm::WS_EX_TOPMOST;
    let (s, e) = borderless_style(style, ex);
    assert_eq!(s, wm::WS_POPUP | wm::WS_VISIBLE);
    assert_eq!(e, wm::WS_EX_TOPMOST);
    assert_eq!(borderless_style(s, e), (s, e));
}

#[test]
fn alt_enter_is_told_from_enter_and_other_keys() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_F4, VK_RETURN};
    let alt = 1isize << 29;
    let ret = VK_RETURN as usize;
    assert!(is_alt_enter(wm::WM_SYSKEYDOWN, ret, alt));
    assert!(is_alt_enter(wm::WM_SYSKEYUP, ret, alt));
    assert!(is_alt_enter(wm::WM_SYSCHAR, 0x0d, alt));
    assert!(!is_alt_enter(wm::WM_SYSKEYDOWN, ret, 0));
    assert!(!is_alt_enter(wm::WM_KEYDOWN, ret, alt));
    assert!(!is_alt_enter(wm::WM_SYSKEYDOWN, VK_F4 as usize, alt));
}

#[test]
fn hooked_windows_still_reach_the_title_procedure() {
    let null = std::ptr::null_mut();
    let hwnd = CreateWindowExW(
        0,
        w!("STATIC"),
        w!("before"),
        0,
        0,
        0,
        10,
        10,
        null,
        null,
        null,
        std::ptr::null(),
    );
    assert!(!hwnd.is_null());
    let mut text = [0u16; 16];
    // SAFETY: our window; the buffer holds 16 characters.
    unsafe {
        assert_eq!(wm::GetWindowLongW(hwnd, wm::GWL_STYLE) as u32 & wm::WS_POPUP != 0, enabled("VICTORY_FULLSCREEN"));
        wm::SetWindowTextW(hwnd, w!("after"));
        let n = wm::GetWindowTextW(hwnd, text.as_mut_ptr(), 16);
        assert_eq!(String::from_utf16_lossy(&text[..n as usize]), "after");
        assert!(!wm::GetPropW(hwnd, TITLE_PROC).is_null());

        let mode = || wm::GetPropW(hwnd, victory_gpu::SETTINGS_DISPLAY_MODE_PROP) as usize;
        if mode() != 0 {
            let display = |state| wm::SendMessageW(hwnd, victory_gpu::SETTINGS_DISPLAY_MODE_MESSAGE, state, 0);
            display(1);
            let mut before = RECT::default();
            wm::GetWindowRect(hwnd, &mut before);
            display(2);
            assert_eq!(mode(), 2);
            display(3);
            assert_eq!(mode(), 3);
            display(1);
            assert_eq!(mode(), 1);
            let mut restored = RECT::default();
            wm::GetWindowRect(hwnd, &mut restored);
            let bounds = |r: RECT| (r.left, r.top, r.right, r.bottom);
            assert_eq!(bounds(before), bounds(restored));
        }
        wm::DestroyWindow(hwnd);
    }
}

thread_local! {
    /// The system commands `recording` received, low four bits cleared.
    static COMMANDS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Stands in for a title's procedure: notes system commands and acts
/// on none of them (no menu loop, no minimising).
extern "system" fn recording(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == wm::WM_SYSCOMMAND {
        COMMANDS.with(|c| c.borrow_mut().push(wparam & 0xFFF0));
        return 0;
    }
    // SAFETY: the system's default procedure, called as the system would.
    unsafe { wm::DefWindowProcW(hwnd, message, wparam, lparam) }
}

#[test]
fn the_keyboard_menu_never_reaches_the_title() {
    let null = std::ptr::null_mut();
    let hwnd = CreateWindowExW(
        0,
        w!("STATIC"),
        w!("menu"),
        0,
        0,
        0,
        10,
        10,
        null,
        null,
        null,
        std::ptr::null(),
    );
    assert!(!hwnd.is_null());
    // SAFETY: our window, owned by this thread, so each message is
    // handled before SendMessageW returns. `recording` stands in for the
    // title's procedure and the original is put back before the window
    // is destroyed.
    unsafe {
        let title = wm::GetPropW(hwnd, TITLE_PROC);
        wm::SetPropW(hwnd, TITLE_PROC, recording as *const () as *mut c_void);
        let command = |c: u32, key: u8| {
            wm::SendMessageW(hwnd, wm::WM_SYSCOMMAND, c as usize, LPARAM::from(key))
        };
        command(wm::SC_KEYMENU, 0); // Alt or F10
        command(wm::SC_KEYMENU, b' '); // Alt+Space
        command(wm::SC_KEYMENU | 1, 0); // the low bits are the system's
        command(wm::SC_MINIMIZE, 0);
        wm::SetPropW(hwnd, TITLE_PROC, title);
        wm::DestroyWindow(hwnd);
    }
    let seen = COMMANDS.with(|c| c.borrow().clone());
    assert_eq!(seen, [wm::SC_MINIMIZE as usize]);
}

/// The user's close and another program's WM_CLOSE to the top-level window
/// end the title; nothing else does.
#[test]
fn closes_asked_of_the_window_end_the_title() {
    let command = |c: u32| close_request(wm::WM_SYSCOMMAND, c as usize, true);
    assert_eq!(command(wm::SC_CLOSE), Some("window closed"));
    assert_eq!(command(wm::SC_CLOSE | 2), Some("window closed")); // the low bits are the system's
    assert_eq!(close_request(wm::WM_CLOSE, 0, true), Some("window closed (WM_CLOSE)"));
    assert_eq!(close_request(wm::WM_CLOSE, 0, false), None); // a child window's
    for c in [wm::SC_KEYMENU, wm::SC_MINIMIZE, wm::SC_MAXIMIZE] {
        assert_eq!(command(c), None);
    }
    for message in [wm::WM_DESTROY, wm::WM_NCDESTROY, wm::WM_SIZE] {
        assert_eq!(close_request(message, wm::SC_CLOSE as usize, true), None);
    }
}

#[test]
fn client_xy_extracts_signed_coordinates() {
    assert_eq!(client_xy(0), (0, 0));
    assert_eq!(client_xy(((540_i32 << 16) | 960_i32) as isize), (960, 540));
    let neg = ((-12_i16 as u16 as usize) << 16) | (-5_i16 as u16 as usize);
    assert_eq!(client_xy(neg as isize), (-5, -12));
}
