use super::*;

static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn submitted_inputs_keep_their_snapshot_until_released() {
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16G16_FLOAT, DXGI_FORMAT_R32G8X24_TYPELESS};

    let mut device = None;
    // SAFETY: WARP and the out pointer are for this test.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let adapter: IDXGIAdapter = factory.EnumWarpAdapter().unwrap();
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device).unwrap();
    }
    let device: ID3D12Device = device.unwrap();
    let depth = texture(&device, [64, 64], DXGI_FORMAT_R32G8X24_TYPELESS, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, SHADER_READ).unwrap();
    let motion = texture(&device, [64, 64], DXGI_FORMAT_R16G16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ).unwrap();
    let first = fg_snapshot(&device, [&depth, &motion]).unwrap();
    let submitted = Source::Snapshot(first.clone(), 0);
    let original_copy = first.textures[0].as_raw();
    assert_ne!(original_copy, depth.as_raw());
    drop(first);

    let next = fg_snapshot(&device, [&depth, &motion]).unwrap();
    assert_ne!(next.textures[0].as_raw(), original_copy);
    let (submitted_depth, state) = submitted.current();
    assert_eq!(submitted_depth.as_raw(), original_copy);
    assert_eq!(state, COPY_DEST);
    drop(submitted_depth);
    drop(submitted);

    let reused = fg_snapshot(&device, [&depth, &motion]).unwrap();
    assert_eq!(reused.textures[0].as_raw(), original_copy);

    // A dropped recording releases its pending snapshot immediately.
    let id = u64::MAX;
    pending().push(Noted {
        id,
        depth: Source::Snapshot(reused.clone(), 0),
        motion: Source::Snapshot(reused, 1),
        camera: plan::Camera {
            jitter: [0.0; 2],
            motion_scale: [1.0; 2],
            render: [64; 2],
            output: [64; 2],
            near: 0.15,
            far: 1000.0,
            fov_y: 1.0,
            reset: false,
            flags: 0,
        },
        frame_ms: 16.0,
        view_space_to_meters: 1.0,
        pose: None,
    });
    let under_recording = fg_snapshot(&device, [&depth, &motion]).unwrap();
    assert_ne!(under_recording.textures[0].as_raw(), original_copy);
    discard_pending(id);
    let reused = fg_snapshot(&device, [&depth, &motion]).unwrap();
    assert_eq!(reused.textures[0].as_raw(), original_copy);

    // A size change cannot release a texture that an earlier Present can
    // still read, even after the CPU drops its last reference to that frame.
    reused.retire_after.store(1, Release);
    let earlier = Arc::downgrade(&reused);
    drop(reused);
    let larger_depth = texture(&device, [128, 64], DXGI_FORMAT_R32G8X24_TYPELESS, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, SHADER_READ).unwrap();
    let different = fg_snapshot(&device, [&larger_depth, &motion]).unwrap();
    assert_ne!(different.textures[0].as_raw(), original_copy);
    assert!(earlier.upgrade().is_some());
}

fn reset_gate() {
    MOVIE_PLANE_UNTIL_FRAME.store(0, Relaxed);
    BINK_IDLE_UNTIL_FRAME.store(0, Relaxed);
    BINK_IDLE_UNTIL_MS.store(0, Relaxed);
    BINK_MOVIES_OPEN.store(0, Relaxed);
    *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// An in-world Bink video decodes every frame while the 3D scene is upscaled: that is
/// play, and frame generation stays on (#1579). Once the scene stops (a full-screen
/// movie), the gate holds it off again.
#[test]
fn an_upscaled_scene_keeps_frame_generation_on_through_in_world_bink() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    bink_movie_opened();
    note_bink_movie();
    let until = BINK_IDLE_UNTIL_FRAME.load(Acquire);
    let now = crate::host::now_ms();
    *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) = Some((0, [1280, 720], [2560, 1440], 0, std::time::Instant::now()));
    assert!(!take_movie_plane_at(until - 1, now));
    let long_ago = std::time::Instant::now().checked_sub(std::time::Duration::from_millis(SCENE_UPSCALED_MS + 50));
    *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) = long_ago.map(|at| (0, [1280, 720], [2560, 1440], 0, at));
    assert!(take_movie_plane_at(until - 1, now));
    reset_gate();
}

#[test]
fn a_late_movie_note_does_not_shorten_an_earlier_lease() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_movie_plane_at(10);
    note_movie_plane_at(1);
    assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 10 + MOVIE_PLANE_HOLD_FRAMES);
    assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 10 + BINK_IDLE_HOLD_FRAMES);
    reset_gate();
}

/// The latest retest refreshed the movie gate from ordinary A8 UI alpha
/// textures on nearly every frame, with no movie open. Such a note must
/// hold neither the short lease nor the long Bink-idle lease.
#[test]
fn an_alpha_plane_without_a_bink_movie_does_not_hold_the_gate() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_alpha_plane_at(10);
    assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 0);
    assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 0);
    assert!(!take_movie_plane(10));
    reset_gate();
}

/// The exact `R8_UNORM` plane upload uses the dedicated decoder buffer,
/// which ordinary one-byte UI textures can also match. It is no more a
/// movie sign than the A8 near-match unless a Bink movie is open.
#[test]
fn a_plane_upload_without_a_bink_movie_does_not_hold_the_gate() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_plane_upload_at(10);
    assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 0);
    assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 0);
    assert!(!take_movie_plane(10));
    reset_gate();
}

/// With a movie open, an alpha plane still bridges the last few uploads,
/// but must not extend the 1,200-present Bink idle lease: a Bink handle
/// that stays open after the last frame would otherwise keep FG off for
/// the whole run as UI textures refreshed.
#[test]
fn an_alpha_plane_of_an_open_bink_movie_extends_only_the_short_lease() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    BINK_MOVIES_OPEN.store(1, Relaxed);
    note_alpha_plane_at(10);
    assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 10 + MOVIE_PLANE_HOLD_FRAMES);
    assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 0);
    assert!(take_movie_plane(10 + MOVIE_PLANE_HOLD_FRAMES));
    assert!(!take_movie_plane(11 + MOVIE_PLANE_HOLD_FRAMES));
    reset_gate();
}

/// The fresh retest's movie gate: one long Bink handle stayed open, and
/// every present after the retire was classed as a movie forever. The
/// open count is still kept for diagnostics; only the idle lease expires.
#[test]
fn an_idle_bink_handle_stops_holding_the_gate() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_bink_movie();
    BINK_MOVIES_OPEN.store(1, Relaxed);
    let until = BINK_IDLE_UNTIL_FRAME.load(Acquire);
    assert!(take_movie_plane(until), "the last movie frame must still be held off");
    assert!(!take_movie_plane(until + 1), "an idle handle must not latch the gate forever");
    // Diagnostics still see the handle.
    assert_eq!(BINK_MOVIES_OPEN.load(Acquire), 1);
    reset_gate();
}

/// The new retest held 13-15 presents off every second after the movie
/// closed with 0 Bink signs: 1,200 presents is ~100 s at gameplay's 12
/// presents/s. The wall-clock half must end that tail at 5 s, before the
/// frame half would, while still holding the queued presents taken before
/// the last sign.
#[test]
fn an_idle_bink_lease_expires_by_clock_before_its_frame_count() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_bink_movie();
    let until_frame = BINK_IDLE_UNTIL_FRAME.load(Acquire);
    let until_ms = BINK_IDLE_UNTIL_MS.load(Acquire);
    assert!(until_frame > MOVIE_PLANE_HOLD_FRAMES);
    assert!(take_movie_plane_at(until_frame - 1, until_ms - 1));
    assert!(!take_movie_plane_at(until_frame - 1, until_ms + 1));
    reset_gate();
}

/// A skipped movie is held on its last frame and returns before the
/// wrapper's normal sign; each wrapped call must keep renewing the lease.
#[test]
fn late_signs_extend_the_idle_lease_without_shortening_it() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_movie_plane_at(10);
    note_movie_plane_at(10 + BINK_IDLE_HOLD_FRAMES - MOVIE_PLANE_HOLD_FRAMES);
    let until = BINK_IDLE_UNTIL_FRAME.load(Acquire);
    assert_eq!(until, 10 + 2 * BINK_IDLE_HOLD_FRAMES - MOVIE_PLANE_HOLD_FRAMES);
    assert!(take_movie_plane(until));
    assert!(!take_movie_plane(until + 1));
    reset_gate();
}
