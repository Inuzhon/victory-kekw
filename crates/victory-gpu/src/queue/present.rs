use super::*;

/// The GPU clock: [`TIMESTAMP_FREQUENCY`] ticks per second since its first
/// reading.
pub(crate) fn gpu_clock() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let elapsed = START.get_or_init(std::time::Instant::now).elapsed();
    (elapsed.as_nanos() / (1_000_000_000 / u128::from(TIMESTAMP_FREQUENCY))) as u64
}

/// `GetClockCalibration(gpu, cpu)`: the GPU clock and the CPU's performance
/// counter, read together (the GPU's work runs on the CPU's timeline).
pub(crate) extern "system" fn clock_calibration(_: This, gpu: *mut u64, cpu: *mut u64) -> HRESULT {
    if gpu.is_null() || cpu.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: both checked non-null.
    unsafe {
        gpu.write(gpu_clock());
        cpu.write(system_timestamp());
    }
    S_OK
}

/// `SuspendX(flags)`, which a title calls when the system suspends it:
/// what it gave the queues goes to the card and what was sent there is
/// settled, as before a fence wait, so nothing of it is left in flight.
pub(crate) extern "system" fn suspend_x(_: This, flags: u32) -> HRESULT {
    tracing::info!(flags, "the title suspends a queue");
    #[cfg(windows)]
    {
        before_sync();
        if crate::host::late() {
            crate::host::settle_for_fence();
        }
        release_held(false);
    }
    S_OK
}

/// `ResumeX()`: the queue takes work again; it never stopped taking it.
pub(crate) extern "system" fn resume_x(_: This) -> HRESULT {
    tracing::info!("the title resumes a queue");
    S_OK
}

/// What the title's GPU time is made to look like, in ticks
/// (`VICTORY_GPU_LOAD_MS`; unset: as it is).
///
/// The title asks for four GPU timestamps a frame, in pairs of 16 bytes, the
/// start in the second eight and the end in the first. All of them are written
/// when the frame's last submissions land, within microseconds, so every pair
/// says the card did nothing.
pub(crate) fn gpu_load() -> u64 {
    static LOAD: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *LOAD.get_or_init(|| {
        let ms = std::env::var("VICTORY_GPU_LOAD_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0);
        ms * (TIMESTAMP_FREQUENCY / 1000)
    })
}

/// The timestamp written at `at` when the clock says `now`, if a pair's start
/// is to lie `load` ticks before its end.
pub(crate) fn as_loaded(now: u64, at: usize, load: u64) -> u64 {
    if at & 8 != 0 {
        now.saturating_sub(load).max(1)
    } else {
        now
    }
}

pub(crate) fn system_timestamp() -> u64 {
    #[cfg(windows)]
    {
        let mut count = 0;
        // SAFETY: a valid out pointer.
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut count) };
        count as u64
    }
    #[cfg(not(windows))]
    0
}

/// Frames presented so far (also for `crate::host::awake`, in every build).
pub(crate) fn presented() -> u64 {
    FRAMES.load(Ordering::Relaxed)
}

/// The frame a list recorded now will be presented with. Used to lease movie
/// frame generation off in presents, not wall-clock milliseconds.
pub(crate) fn frame_count() -> u64 {
    FRAMES.load(Ordering::Relaxed)
}

/// Shows the first plane's first resource in our window, the second plane's
/// over it, each from its source rectangle into its place on the screen.
///
/// shortcut: two planes at most, one resource (view) of each, linear
/// filtering whatever the plane's scale filter, and no colour-space
/// conversion between planes.
pub(crate) extern "system" fn present(
    this: This,
    planes: u32,
    plane_parameters: *const Plane,
    _parameters: *const u8,
) -> HRESULT {
    #[cfg(not(windows))]
    let _ = this;
    #[cfg(all(windows, feature = "diagnostics"))]
    crate::copystat::present_begins();
    let called = crate::timeline::span("the title's Present");
    #[cfg(all(windows, feature = "diagnostics"))]
    crate::timeline::title_thread();
    // Submissions sent to the card and not waited for are settled first,
    // and what that frees runs in its own order, before anything is forced.
    #[cfg(windows)]
    if behind::on() {
        // The present goes into the line of what the queues were given.
    } else if crate::host::late() && !crate::host::late_free_present() {
        crate::host::settle_for_present();
        release_held(false);
        crate::host::settle_for_present();
    } else if crate::host::late() {
        // The present is sent ahead too: what waits for a value a flight
        // will write runs behind that flight, and nothing is settled here.
        release_held(false);
    }
    // What the present needs runs now, whatever its fence; another queue's
    // wait is kept across one present ([`release_at_present`]).
    // shortcut: with [`behind`]'s line a present still comes behind all
    // that was given before it, on every queue.
    #[cfg(windows)]
    if !behind::on() {
        release_at_present(this);
    }
    let frame = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    #[cfg(windows)]
    crate::texture::ahead::presented();
    #[cfg(all(windows, feature = "diagnostics"))]
    crate::capture::poll_request(frame);
    #[cfg(windows)]
    crate::world_frame(crate::draw::drawn());
    #[cfg(all(windows, feature = "diagnostics"))]
    planes_seen(frame, planes, plane_parameters);
    if frame.is_power_of_two() {
        let (draws, dispatches) = crate::list::take_counts();
        #[cfg(windows)]
        let (drawn, dispatched) = {
            static DRAWN: AtomicU64 = AtomicU64::new(0);
            static DISPATCHED: AtomicU64 = AtomicU64::new(0);
            let since = |last: &AtomicU64, now: u64| now - last.swap(now, Ordering::Relaxed);
            (
                since(&DRAWN, crate::draw::drawn()),
                since(&DISPATCHED, crate::draw::dispatched()),
            )
        };
        #[cfg(not(windows))]
        let (drawn, dispatched) = (0, 0);
        tracing::info!(
            frame,
            draws,
            drawn,
            dispatches,
            dispatched,
            "frame presented (since the last line: draws and dispatches, and those run on the host)"
        );
        #[cfg(windows)]
        if frame >= 256 {
            let (hits, misses) = crate::shader_cache::counts();
            tracing::info!(hits, misses, "shaders from the cache and translated so far");
            // `VICTORY_EARLY_DEPTH`: what became of the console's early depth
            // test in the pixel programs translated so far.
            let [given, off, exports] = victory_shader::emit::early_depth_counts();
            if given + off + exports > 0 {
                tracing::info!(
                    given,
                    off,
                    exports,
                    "pixel programs translated so far whose console code tests depth before them: given the host's early test (VICTORY_EARLY_DEPTH=1), left with the late test (switch off), left with it as they write depth, stencil or coverage"
                );
            }
        }
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    {
        crate::capture::frame_drew(frame, crate::draw::drawn());
        if crate::capture::listed(frame) {
            before_sync();
            crate::capture::dump_targets(frame);
        }
    }
    #[cfg(windows)]
    if behind::on() && !this.is_null() {
        const COPY_SOURCE: u32 = 0x800;
        let base_res = if planes > 0
            // SAFETY: the title passes `planes` plane descriptions.
            && let Some(plane) = unsafe { plane_parameters.as_ref() }
            && plane.count > 0
            && !plane.resources.is_null()
        {
            // SAFETY: the plane lists `count` resources.
            Some(unsafe { *plane.resources })
        } else {
            None
        };
        let take_copy = |resource: This| {
            crate::resource::host_copy(resource).map(|copy| {
                let state = crate::resource::host_transition(resource, COPY_SOURCE).map_or(COPY_SOURCE, |(_, before)| before);
                crate::resource::host_transition(resource, state);
                // (Lists not translated yet leave it in no state yet: the
                // one it is in when its turn in the line comes.)
                let state = if crate::list::thin::wanted() { u32::MAX } else { state };
                (resource as usize, copy, state)
            })
        };
        let texture = base_res.and_then(take_copy);
        let over_res = (planes > 1 && !plane_parameters.is_null())
            .then(|| overlay_resource(plane_parameters))
            .flatten()
            .filter(|&over_res| base_res != Some(over_res));
        let overlay = over_res.and_then(take_copy);
        let resource = texture.as_ref().map_or(0, |t| t.0);
        // The movie class belongs to this title frame. Decide it here, before
        // the async line can separate the present from the plane upload that
        // caused it, and carry the answer with the present.
        let video = crate::streamline::take_movie_plane(frame);
        let placement = base_res.map_or([crate::compose::Placement::WHOLE; 2], |base| {
            placements(plane_parameters, base, over_res.filter(|_| overlay.is_some()))
        });
        behind::present(
            this,
            texture.map(|(_, copy, state)| (copy, state)),
            overlay.map(|(_, copy, state)| (copy, state)),
            Shown { frame, resource, video, placement },
        );
        called.end();
        #[cfg(feature = "diagnostics")]
        frame_ends();
        #[cfg(all(feature = "ab", not(feature = "diagnostics")))]
        ab_frame_ends();
        return S_OK;
    }
    #[cfg(windows)]
    if planes > 0
        // SAFETY: the title passes `planes` plane descriptions.
        && let Some(plane) = unsafe { plane_parameters.as_ref() }
        && plane.count > 0
        && !plane.resources.is_null()
        // SAFETY: the plane lists `count` resources.
        && let resource = unsafe { *plane.resources }
        && let Some(texture) = crate::resource::host_resource(resource)
        && let Some(host) = crate::host::host()
    {
        const COPY_SOURCE: u32 = 0x800;
        let state = crate::resource::host_transition(resource, COPY_SOURCE)
            .map_or(COPY_SOURCE, |(_, before)| before);
        let overlay = (planes > 1)
            .then(|| overlay_resource(plane_parameters))
            .flatten()
            .filter(|&over_res| over_res != resource)
            .and_then(|over_res| {
                crate::resource::host_resource(over_res).map(|over_tex| {
                    let over_state = crate::resource::host_transition(over_res, COPY_SOURCE)
                        .map_or(COPY_SOURCE, |(_, before)| before);
                    (over_res, over_tex, over_state)
                })
            });
        let video = crate::streamline::take_movie_plane(frame);
        let placement = placements(plane_parameters, resource, overlay.as_ref().map(|(over_res, ..)| *over_res));
        show_planes(
            texture,
            state,
            overlay.as_ref().map(|(_, tex, st)| (*tex, *st)),
            Shown { frame, resource: resource as usize, video, placement },
        );
        crate::resource::host_transition(resource, state);
        if let Some((over_res, _, over_state)) = overlay {
            crate::resource::host_transition(over_res, over_state);
        }
        let _ = host;
    }
    #[cfg(not(windows))]
    let _ = (planes, plane_parameters);
    called.end();
    #[cfg(all(windows, feature = "diagnostics"))]
    frame_ends();
    #[cfg(all(windows, feature = "ab", not(feature = "diagnostics")))]
    ab_frame_ends();
    S_OK
}

/// In a build with `ab` and without diagnostics, the A/B
/// phases move on at the title's presents as [`frame_ends`] does.
#[cfg(all(windows, feature = "ab", not(feature = "diagnostics")))]
pub(crate) fn ab_frame_ends() {
    crate::ab::presented(|switch, was, will| {
        if switch == "VICTORY_ASYNC_SUBMIT" && was && !will {
            behind::leave();
        }
    });
}

/// Diagnostics: logs the planes a present passes each time their number
/// changes (only the first plane's first resource is shown): each
/// description's 72 bytes (the retail plane: token, count, resources, then
/// rectangles, color space and options), and the size and format of each
/// plane's first resource where its count is 1 to 8.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn planes_seen(frame: u64, planes: u32, at: *const Plane) {
    static LAST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);
    if LAST.swap(planes, Ordering::Relaxed) == planes || at.is_null() || planes == 0 {
        return;
    }
    let n = planes.min(4) as usize;
    // SAFETY: the title passes `planes` descriptions of 72 bytes each.
    let raw = unsafe { std::slice::from_raw_parts(at.cast::<u64>(), n * 9) };
    let words: Vec<String> = raw.iter().map(|w| format!("{w:x}")).collect();
    let mut seen = Vec::new();
    for i in 0..n {
        let (count, resources) = (raw[i * 9 + 1] as u32, raw[i * 9 + 2] as *const This);
        if !(1..=8).contains(&count) || resources.is_null() || !resources.is_aligned() {
            seen.push(format!("plane {i}: not read"));
            continue;
        }
        // SAFETY: the plane lists `count` resources.
        let first = unsafe { *resources };
        seen.push(match crate::resource::host_resource(first) {
            // SAFETY: a live host resource.
            Some(r) => {
                let d = unsafe { r.GetDesc() };
                format!("plane {i}: {count} resources, the first {}x{} format {}", d.Width, d.Height, d.Format.0)
            }
            None => format!("plane {i}: {count} resources, the first not on the host"),
        });
    }
    tracing::info!(frame, planes, raw = words.join(" "), seen = seen.join("; "), "the title's present passes another number of planes (only the first plane's first resource is shown)");
}

/// Diagnostics: the title's present is over.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn frame_ends() {
    crate::timeline::presented();
    crate::faultbook::frame();
    crate::ab::presented(|switch, was, will| {
        if switch == "VICTORY_ASYNC_SUBMIT" && was && !will {
            behind::leave();
        }
    });
}

/// Where the base plane (`base`) and the overlay (`overlay`) of a present
/// are shown.
#[cfg(windows)]
pub(crate) fn placements(parameters: *const Plane, base: This, overlay: Option<This>) -> [crate::compose::Placement; 2] {
    [
        placement(parameters, 0, base),
        overlay.map_or(crate::compose::Placement::WHOLE, |o| placement(parameters, 1, o)),
    ]
}

/// Shows `texture` (with optional `overlay` plane blended over it) in our window.
#[cfg(windows)]
pub(crate) fn show_planes(
    texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    state: u32,
    overlay: Option<(&windows::Win32::Graphics::Direct3D12::ID3D12Resource, u32)>,
    what: Shown,
) {
    let Some(host) = crate::host::host() else {
        return;
    };
    if held(what.frame) {
        return;
    }
    let shown = host.present_placed(texture, state, overlay, what.placement, what.frame, what.video);
    #[cfg(feature = "diagnostics")]
    blinks(what.frame, what.resource as This, state, shown);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (shown, what.resource);
}

/// Whether frame `frame` is not shown, so the last frame shown stays on
/// screen: draws were dropped since then (their pipelines not made yet) and
/// that frame had none. On a library that lacks the title's pipelines such
/// frames came out black. At most
/// `VICTORY_HOLD_DROPPED_MS` (2 s) of frames in a row are held; after that
/// they are shown with what they have, as before, until a whole one comes.
/// A run that drops no draw shows every frame as before.
/// Counted since the last frame shown, not per frame: with `VICTORY_THIN`
/// the next frame's lists can be translated before this one is shown, so
/// their drops may hold a whole frame, but a frame with drops is never
/// taken for a whole one. A dispatch the title runs once stays dropped
/// (`VICTORY_PIPELINE_COMPUTE_WAIT`). `VICTORY_HOLD_DROPPED=1`: on.
#[cfg(windows)]
pub(crate) fn held(frame: u64) -> bool {
    use std::time::{Duration, Instant};
    static MOST: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    let most = *MOST.get_or_init(|| {
        std::env::var_os("VICTORY_HOLD_DROPPED").is_some_and(|v| v == "1").then(|| {
            let millis = std::env::var("VICTORY_HOLD_DROPPED_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(2_000);
            tracing::info!(millis, "frames with dropped draws are held after a whole one");
            Duration::from_millis(millis)
        })
    });
    let Some(most) = most else {
        return false;
    };
    // Drops counted so far, whether the last frame shown had none, and
    // when the frames held in a row began and how many.
    static LAST: std::sync::Mutex<(u64, bool, Option<(Instant, u64)>)> = std::sync::Mutex::new((0, false, None));
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let all = crate::draw::dropped_all();
    let dropped = all - last.0;
    last.0 = all;
    if dropped == 0 || !last.1 {
        if let Some((began, frames)) = last.2.take() {
            tracing::info!(frame, frames, ms = began.elapsed().as_millis() as u64, whole = dropped == 0, "frames with dropped draws held");
        }
        last.1 = dropped == 0;
        return false;
    }
    let (began, frames) = last.2.get_or_insert((Instant::now(), 0));
    if began.elapsed() < most {
        *frames += 1;
        return true;
    }
    tracing::info!(frame, frames = *frames, ms = began.elapsed().as_millis() as u64, "frames with dropped draws held to the limit; shown again as they are");
    last.2 = None;
    last.1 = false;
    false
}


impl Written {
/// Stores the low `bytes` (4 or 8) of the value at `at` (for
/// [`Written::From`], `bytes` bytes from there).
pub(crate) fn write(self, at: *mut u8, bytes: usize) {
    let value = match self {
        Written::From(src) => {
            // As a copy at submission is done (`Step::Copy`): pages that
            // are not there are skipped, written pages are told.
            #[cfg(windows)]
            crate::host::copy_mapped(at, src as *const u8, bytes, true);
            // SAFETY: without a host GPU nothing else maps title memory;
            // both ranges were checked against their buffers when recorded.
            #[cfg(not(windows))]
            unsafe {
                std::ptr::copy(src as *const u8, at, bytes)
            };
            return;
        }
        Written::Value(v) => v,
        #[cfg(windows)]
        Written::OcclusionFallback(v) => {
            crate::query::note_result(false);
            v
        }
        #[cfg(windows)]
        Written::InvalidateOcclusion => {
            // SAFETY: this list retains the slot until its completion writes run.
            unsafe { &*at.cast::<crate::query::Slot>() }.invalidate();
            return;
        }
        #[cfg(windows)]
        Written::PublishOcclusion { address, kind } => {
            let healthy = crate::host::host_made().is_some_and(|host| {
                // SAFETY: read-only status query on our live device.
                unsafe { host.device.GetDeviceRemovedReason() }.is_ok()
            });
            if healthy {
                // SAFETY: the submission has completed and its list owns the mapped slot.
                let value = unsafe { (address as *const u64).read() };
                // SAFETY: the list retains the result slot through completion as well.
                unsafe { &*at.cast::<crate::query::Slot>() }.publish(kind, value);
            }
            return;
        }
        #[cfg(windows)]
        Written::ResolveOcclusion { slot, kind, visible } => {
            // SAFETY: the resolving list retains the slot through completion.
            let measured = unsafe { &*(slot as *const crate::query::Slot) }.result(kind);
            crate::query::note_result(measured.is_some());
            measured.unwrap_or(visible)
        }
        Written::GpuTimestamp => {
            let now = gpu_clock();
            #[cfg(all(windows, feature = "diagnostics"))]
            crate::host::spans::stamped(at as usize, now);
            as_loaded(now, at as usize, gpu_load())
        }
        Written::SystemTimestamp => system_timestamp(),
    };
    #[cfg(all(windows, feature = "diagnostics"))]
    crate::timeline::told("written when its list had run", at as usize, value);
    // SAFETY: the title names writable GPU memory (unified with ours).
    unsafe {
        if bytes == 4 {
            at.cast::<u32>().write_unaligned(value as u32);
        } else {
            at.cast::<u64>().write_unaligned(value);
        }
        #[cfg(windows)]
        windows_sys::Win32::System::Threading::WakeByAddressAll(at.cast());
    }
    // A fence's value: the events waiting for it are set.
    crate::fence::written(at as usize, bytes);
}
}
