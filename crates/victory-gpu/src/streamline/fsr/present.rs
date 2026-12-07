use super::*;

/// Into `list` (the last list before our Present, on the same queue): with a
/// fresh upscaling, the frame's prepare dispatch from its depth and motion
/// vectors, and the frame's configuration (frame generation on or off), for
/// the back buffer of `size` and `format`.
///
/// `base` is the texture presented and its state; `two_planes`: the interface
/// is a plane of its own composed over it (Series S), so `base` is the colour
/// without the interface. Otherwise (Series X) that is the copy taken in front
/// of the title's interface composite. FidelityFX tells the interface (and our
/// panel and menu, drawn after) from the scene by it and does not move it with
/// the scene. A movie class is still taken and logged at the title's Present,
/// but FSR 3 is deliberately not gated on it: retiring the context at every
/// cutscene and re-arming it later cost frames and often left generation off
/// for the rest of the run. The letterbox borders are accepted for now.
#[allow(clippy::too_many_arguments)]
pub(crate) fn before_present(
    device: &ID3D12Device,
    swap_chain: &IDXGISwapChain3,
    list: &ID3D12GraphicsCommandList,
    size: [u32; 2],
    format: DXGI_FORMAT,
    base: (&ID3D12Resource, u32),
    two_planes: bool,
    _video: bool,
) {
    // Always generate: no movie retire, no held-off presents.
    let video = false;
    if !SWAP_CHAIN.load(Acquire) {
        return;
    }
    let Some(ffx) = FFX.get() else { return };
    // (Taken at every present: the copies of a texture not presented go.)
    let hudless: Option<(ID3D12Resource, u32)> = if two_planes {
        Some((base.0.clone(), base.1))
    } else if super::super::hudless_wanted() {
        super::super::hudless_for(base.0).map(|copy| (copy, D3D12_RESOURCE_STATE_COPY_DEST.0 as u32))
    } else {
        None
    };
    // Of the back buffer's size only (FidelityFX compares the two pixel by pixel).
    let hudless = hudless.filter(|(t, _)| {
        // SAFETY: a live texture.
        let desc = unsafe { t.GetDesc() };
        let same = [desc.Width as u32, desc.Height] == size;
        if !same {
            once!(warn, hudless = ?[desc.Width as u32, desc.Height], back_buffer = ?size, "FSR 3 frame generation: the colour without the interface is not the back buffer's size; the interface moves with the scene");
        }
        same
    });
    let hudless_format = hudless.as_ref().map_or(DXGI_FORMAT_UNKNOWN, |(t, _)| {
        // SAFETY: a live texture.
        unsafe { t.GetDesc() }.Format
    });
    let was_video = LAST_VIDEO.swap(video, Relaxed);
    let mut guard = live();
    let Some(live) = guard.as_mut() else { return };
    if video && !was_video && live.framegen.is_some() {
        // Everything sent so far has run before the swap chain is told to
        // stop calling the old context; the first movie frame is then shown
        // without a generated frame from the game frame before it.
        crate::host::settle_now(crate::host::WHY_SYNC);
        if retire(ffx, live) {
            tracing::info!(frame_id = live.frame_id, "FSR 3 frame generation: its context was retired for a movie present");
        }
    }
    // The textures' states are those the submissions before this present
    // left: only the line of submissions orders the two.
    let line = crate::queue::line_on() || super::super::CHECKING.load(Relaxed);
    if !line {
        once!(warn, "FSR 3 frame generation: the line of submissions did not start; frame generation stays off");
    }
    if video && line && super::super::framegen_wanted() != 0 {
        once!(info, "FSR 3 frame generation: held off for a movie plane letterbox");
    }
    let wanted = super::super::framegen_wanted() != 0 && line && !video;
    // Take the newest inputs even while held off: leaving them queued would
    // let the first present after the movie generate from stale movie frames.
    let mut fresh = super::super::fresh_inputs().filter(|_| wanted);
    if live.ml.is_some() {
        if let Some(inputs) = &fresh {
            once!(info, pose = inputs.pose.is_some(), view_space_to_meters = inputs.view_space_to_meters,
                "FSR 4: first submitted upscale reached the presenter");
        }
        if let Some(inputs) = &fresh
            && live.missing_camera.observe(inputs.pose.is_some())
        {
            tracing::warn!("FSR 4 frame generation: no matching velocity-pass camera; using ordinary presents");
        }
        fresh = fresh.filter(|inputs| inputs.pose.is_some());
        if fresh.is_none() {
            camera::clear();
            live.reset_history = true;
            live.first_present_count = None;
        }
    }
    // The context, made at the first upscaling (its sizes are the title's)
    // and again when they change.
    if let Some(inputs) = &fresh {
        let render = inputs.camera.render;
        let made_for = live.framegen.as_ref().map(|(_, s, r, f, flags, h)| (*s, *r, *f, *flags, *h));
        let flags = create_flags(&inputs.camera, format);
        // (A frame without its copy keeps the context as it is.)
        let stale = made_for.is_some_and(|(s, r, f, fl, h)| {
            s != size || r[0] < render[0] || r[1] < render[1] || f != format || fl != flags || (hudless_format != DXGI_FORMAT_UNKNOWN && h != hudless_format)
        });
        if stale {
            // (Everything sent so far is waited for: what was recorded with
            // the old context has run.)
            crate::host::settle_now(crate::host::WHY_SYNC);
            if !retire(ffx, live) {
                return;
            }
            tracing::info!(display = ?size, max_render = ?render, "FSR 3 frame generation: its context is made again for other sizes");
        }
        if live.framegen.is_none() && live.refused != Some((size, render)) {
            match create_context(ffx, device, size, render, (format, hudless_format), flags, live.ml) {
                Some(context) => {
                    tracing::info!(
                        display = ?size,
                        max_render = ?render,
                        format = format.0,
                        hudless_format = hudless_format.0,
                        flags = format_args!("{flags:#x}"),
                        "FSR 3 frame generation: its context was made"
                    );
                    live.framegen = Some((context, size, render, format, flags, hudless_format));
                    live.refused = None;
                }
                None => live.refused = Some((size, render)),
            }
        }
    }
    let Some((context, ..)) = live.framegen.as_mut() else {
        PRESENTS_OFF.fetch_add(1, Relaxed);
        return;
    };
    live.frame_id += 1;
    let frame_id = live.frame_id;
    let debug = debug_flags();
    let mut prepared = false;
    if let Some(inputs) = &fresh {
        let camera = inputs.camera;
        let pose = if live.ml.is_some() {
            inputs.pose.expect("ML inputs were filtered for a matched pose")
        } else {
            camera::Pose::LEGACY
        };
        let depth = Resource::texture(&inputs.depth.0, inputs.depth.1);
        let motion = Resource::texture(&inputs.motion.0, inputs.motion.1);
        live.bars.before_prepare(list, &camera, size, (&inputs.depth.0, inputs.depth.1), (&inputs.motion.0, inputs.motion.1));
        // SAFETY: live textures.
        let (depth_desc, motion_desc) = unsafe { (inputs.depth.0.GetDesc(), inputs.motion.0.GetDesc()) };
        live.bars.note(size, [depth_desc.Width as u32, depth_desc.Height], [motion_desc.Width as u32, motion_desc.Height]);
        let mut prepare = PrepareV2 {
            header: Header::new(DISPATCH_PREPARE_V2),
            frame_id,
            flags: debug,
            command_list: list.as_raw(),
            render_size: camera.render.into(),
            jitter_offset: Floats { x: camera.jitter[0], y: camera.jitter[1] },
            motion_vector_scale: Floats { x: camera.motion_scale[0], y: camera.motion_scale[1] },
            frame_time_delta: inputs.frame_ms,
            reset: camera.reset || (live.ml.is_some() && live.reset_history),
            // As the title gives them to its upscaler (FidelityFX's terms).
            camera_near: camera.near,
            camera_far: camera.far,
            camera_fov_angle_vertical: camera.fov_y,
            view_space_to_meters_factor: if live.ml.is_some() { view_scale(inputs.view_space_to_meters) } else { 1.0 },
            depth,
            motion_vectors: motion,
            camera_position: pose.position,
            camera_up: pose.up,
            camera_right: pose.right,
            camera_forward: pose.forward,
        };
        // SAFETY: our context and a filled description of live textures in
        // the states they are in when `list` runs.
        let code = unsafe { (ffx.dispatch)(&mut **context, (&raw mut prepare).cast()) };
        if code == OK {
            prepared = true;
            once!(
                info,
                render = ?camera.render,
                output = ?camera.output,
                back_buffer = ?size,
                depth_size = ?[depth_desc.Width as u32, depth_desc.Height],
                motion_size = ?[motion_desc.Width as u32, motion_desc.Height],
                generation_rect = ?live.bars.band(),
                depth_state = format_args!("{:#x}", inputs.depth.1),
                motion_state = format_args!("{:#x}", inputs.motion.1),
                near = camera.near,
                far = camera.far,
                fov = camera.fov_y,
                jitter = ?camera.jitter,
                mvec_scale = ?camera.motion_scale,
                frame_ms = inputs.frame_ms,
                "FSR 3 frame generation: first frame prepared from depth and motion vectors"
            );
        } else {
            FAILED.fetch_add(1, Relaxed);
            once!(warn, code, "FSR 3 frame generation: the prepare dispatch failed");
        }
    }
    let on = prepared && wanted;
    let mut configure = ConfigureFrameGeneration {
        header: Header::new(CONFIGURE_FRAMEGENERATION),
        swap_chain: swap_chain.as_raw(),
        present_callback: std::ptr::null(),
        present_callback_user: std::ptr::null_mut(),
        frame_generation_callback: Some(generate),
        frame_generation_callback_user: (&raw mut **context).cast(),
        frame_generation_enabled: on,
        allow_async_workloads: false,
        hudless_color: match (&hudless, on) {
            (Some((texture, state)), true) => Resource::texture(texture, *state),
            _ => Resource::NONE,
        },
        flags: debug,
        only_present_generated: false,
        generation_rect: {
            let (top, bottom) = live.bars.band().unwrap_or((0, size[1]));
            Rect { left: 0, top: top as i32, width: size[0] as i32, height: (bottom - top) as i32 }
        },
        frame_id,
    };
    // SAFETY: our context and a filled description.
    let code = unsafe { (ffx.configure)(&mut **context, (&raw mut configure).cast()) };
    if code != OK {
        once!(warn, code, "FSR 3 frame generation: the configuration failed");
    }
    let on = on && code == OK;
    if live.ml.is_some() {
        live.reset_history = !on;
        if on && live.first_present_count.is_none() && !live.reported_presents {
            // SAFETY: this is the live swap chain and presents are serialized.
            live.first_present_count = unsafe { swap_chain.GetLastPresentCount() }.ok();
            live.generated_start = GENERATED_DISPATCHES.load(Relaxed);
            live.prepare_start = frame_id;
        }
    }
    if ON.swap(on, Relaxed) != on {
        tracing::info!(on, frame_id, "FSR 3 frame generation switched");
    }
    if on {
        PRESENTS_ON.fetch_add(1, Relaxed);
        if hudless.is_some() {
            HUDLESS_GIVEN.fetch_add(1, Relaxed);
            once!(info, two_planes, "FSR 3 frame generation: first frame with the colour without the interface");
        }
    } else {
        PRESENTS_OFF.fetch_add(1, Relaxed);
    }
}

/// Once the ML generation callback has run, log the proxy's completed present count too.
pub(crate) fn presented(swap_chain: &IDXGISwapChain3, frame: u64) {
    if !ml_active() { return; }
    let Some(ffx) = FFX.get() else { return };
    let mut guard = live();
    let Some(live) = guard.as_mut() else { return };
    let Some(baseline) = live.first_present_count else { return };
    let generated = GENERATED_DISPATCHES.load(Relaxed).saturating_sub(live.generated_start);
    if live.reported_presents || generated < 3 {
        return;
    }
    let wait = Header::new(DISPATCH_WAIT_FOR_PRESENTS_DX12);
    // SAFETY: this proxy belongs to the current presenter and the context is live.
    let code = unsafe { (ffx.dispatch)(&mut *live.swap_chain_context, &wait) };
    if code == OK {
        // SAFETY: this is the live proxy after waiting for its queued presents.
        if let Ok(presents) = unsafe { swap_chain.GetLastPresentCount() } {
            let generated_dispatches = GENERATED_DISPATCHES.load(Relaxed).saturating_sub(live.generated_start);
            let rendered = live.frame_id.saturating_sub(live.prepare_start) + 1;
            tracing::info!(frame, rendered, generated_dispatches, proxy_presents = presents.saturating_sub(baseline),
                "FSR 4 frame generation: proxy presentation counters");
            live.reported_presents = true;
        }
    }
}
