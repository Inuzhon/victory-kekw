use super::*;

impl Host {
/// Shows `texture`, which is in `state` (a host state) and stays in it,
/// as frame `frame` (saved if captures are on). `None` if nothing was
/// shown; else, in diagnostics builds, whether the frame was black.
#[allow(dead_code)]
pub(crate) fn present(&self, texture: &ID3D12Resource, state: u32, frame: u64) -> Option<bool> {
    self.present_planes(texture, state, None, frame, false)
}

/// Shows `texture`, optionally alpha-compositing a second `overlay` plane
/// over it (Series S two-plane presentation), and returns them to their
/// states. Each is shown whole over the whole screen. `video` is the movie
/// class decided at the title's Present; it travels through composer
/// fallbacks and frame generation unchanged.
pub(crate) fn present_planes(
    &self,
    texture: &ID3D12Resource,
    state: u32,
    overlay: Option<(&ID3D12Resource, u32)>,
    frame: u64,
    video: bool,
) -> Option<bool> {
    self.present_placed(texture, state, overlay, [crate::compose::Placement::WHOLE; 2], frame, video)
}

/// [`Host::present_planes`] with each plane's source rectangle and place
/// on the screen (`placement`: the base plane's, the overlay's). A base
/// plane shown whole with no overlay is copied as it is; anything else
/// is drawn by the composer.
pub(crate) fn present_placed(
    &self,
    texture: &ID3D12Resource,
    state: u32,
    overlay: Option<(&ID3D12Resource, u32)>,
    placement: [crate::compose::Placement; 2],
    frame: u64,
    video: bool,
) -> Option<bool> {
    let _zone = victory_trace::tracy_zone!("Present frame");
    // SAFETY: a live resource.
    let desc = unsafe { texture.GetDesc() };
    let base_view = crate::compose::view(&desc);
    let over = overlay.and_then(|(over, over_state)| {
        // SAFETY: a live overlay resource.
        let over_desc = unsafe { over.GetDesc() };
        Some((over, D3D12_RESOURCE_STATES(over_state as i32), crate::compose::view(&over_desc)?))
    });
    // The composer's work: the base plane's view format, and the overlay
    // if there is one (both must be views a shader can read).
    let planes = match (base_view, over) {
        (Some(base_fmt), Some(over)) => Some((base_fmt, Some(over))),
        (Some(base_fmt), None) if !placement[0].is_whole(desc.Width, desc.Height) => Some((base_fmt, None)),
        _ => None,
    };
    // A single plane the swap chain cannot take as it is (a sampleable
    // R11G11B10_FLOAT or R9G9B9E5) is drawn by the compositor, alone, in
    // its view format.
    let single = (planes.is_none() && swap_format(desc.Format).is_none())
        .then(|| crate::compose::view(&desc))
        .flatten();
    // The scene's own format, with or without the interface over it: an
    // 8-bit back buffer under a 10-bit or float scene bands its gradients.
    // A scene the swap chain cannot take as it is (R9G9B9E5) still composes,
    // into half floats.
    let format = swap_format(desc.Format)
        .or((planes.is_some() || single.is_some()).then_some(DXGI_FORMAT_R16G16B16A16_FLOAT));
    let Some(format) = format else {
        tracing::warn!(format = desc.Format.0, "cannot present this format");
        return None;
    };
    let (width, height) = (desc.Width as u32, desc.Height);
    let mut presentation = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
    let Presentation { presenter, retry } = &mut *presentation;
    if presenter.is_none() {
        *presenter = match retry.attempt(Instant::now(), || self.presenter(width, height, format))? {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!(error = %e, width, height, format = format.0, "no swap chain");
                return None;
            }
        };
    }
    let state_u32 = state;
    let p = presenter.as_mut()?;
    // The present handed to its own thread has returned before the swap chain is touched again.
    if present_aside::on() && present_aside::wait() {
        p.presents_tearing = false;
    }
    if planes.is_some() && p.composer.as_ref().is_none_or(|c| c.format() != format) {
        let made = if composer_aside_on() {
            let Some(made) = composer_aside(format) else {
                drop(presentation);
                return self.present_planes(texture, state_u32, None, frame, video);
            };
            made
        } else {
            crate::compose::Composer::new(self, format).map_err(|e| e.to_string())
        };
        match made {
            Ok(c) => p.composer = Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "two-plane composer not made; showing base plane only");
                // The mutex goes back first: the fallback present locks it again.
                drop(presentation);
                return self.present_planes(texture, state_u32, None, frame, video);
            }
        }
    }
    if (p.width, p.height, p.format) != (width, height, format) {
        // Presents sent ahead hold back buffers until they have run.
        settle_now(WHY_SYNC);
        crate::streamline::resizing();
        crate::streamline::fsr::resizing();
        let resized = retry.attempt(Instant::now(), || {
            // SAFETY: no back buffer is held; every submission was waited for.
            unsafe {
                p.swap_chain
                    .ResizeBuffers(BUFFERS, width, height, format, chain_flags(p.tearing))
            }
        })?;
        match resized {
            Ok(()) => {
                if p.format != format {
                    p.composer = None;
                }
                (p.width, p.height, p.format) = (width, height, format);
                tracing::info!(
                    width,
                    height,
                    format = format.0,
                    frame,
                    "the swap chain's buffers were made again for another size or format"
                );
                self.log_video_memory("right after the swap chain's buffers were made again");
            }
            Err(e) => {
                tracing::warn!(error = %e, width, height, "swap chain not resized");
                return None;
            }
        }
    }
    if planes.is_some() && p.composer.is_none() {
        match crate::compose::Composer::new(self, format) {
            Ok(c) => p.composer = Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "two-plane composer not made after resize; showing base plane only");
                // The mutex goes back first: the fallback present locks it again.
                drop(presentation);
                return self.present_planes(texture, state_u32, None, frame, video);
            }
        }
    }
    if single.is_some() && p.single.is_none() {
        match crate::compose::Composer::single(self, format) {
            Ok(c) => p.single = Some(c),
            // The plane cannot be copied into this swap chain.
            Err(e) => {
                tracing::warn!(error = %e, format = desc.Format.0, "cannot present this format without the compositor");
                return None;
            }
        }
    }
    let state = D3D12_RESOURCE_STATES(state_u32 as i32);
    // SAFETY: our swap chain, list and live source texture(s).
    unsafe {
        // (With a queue of the swap chain's own: the frame's stand-in, copied to the back
        // buffer on that queue.)
        let back = match p.own.as_mut() {
            Some(own) => own.stand_in(&self.device, width, height, format)?,
            None => {
                let index = p.swap_chain.GetCurrentBackBufferIndex();
                let Ok(back) = p.swap_chain.GetBuffer::<ID3D12Resource>(index) else {
                    return None;
                };
                back
            }
        };
        // Sent ahead ([`late_free_present`]) unless the frame is to be
        // read back at once (a saved or listed frame): then a list of
        // its own, one whose last flight has finished or a new one.
        #[cfg(feature = "diagnostics")]
        let read_now = (crate::capture::wanted(frame) && !crate::capture::ahead()) || crate::capture::listed(frame);
        #[cfg(not(feature = "diagnostics"))]
        let read_now = false;
        #[cfg(test)]
        let read_now = read_now || present_seen::wanted();
        // A requested screenshot is read back at once too.
        let shot = crate::screenshot::take();
        let read_now = read_now || shot.is_some();
        let slot = if late_free_present() && !read_now {
            let finished = FINISHED.load(Ordering::Acquire);
            p.ahead.iter().position(|(_, flown)| *flown <= finished).or_else(|| {
                let list = self.new_list().ok()?;
                list.close();
                p.ahead.push((list, 0));
                Some(p.ahead.len() - 1)
            })
        } else {
            None
        };
        let copy = match slot {
            Some(i) => &p.ahead[i].0,
            None => &p.copy,
        };
        copy.reset();
        copy.keep(texture);
        let list = &copy.list;
        let composed = if let Some((base_fmt, over)) = planes {
            if let Some((over, ..)) = over {
                copy.keep(over);
            }
            if let Some(composer) = p.composer.as_mut() {
                let mut pre = Vec::with_capacity(3);
                if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                    pre.push(transition(texture, state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                }
                if let Some((over, over_state, _)) = over
                    && over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                {
                    pre.push(transition(over, over_state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                }
                pre.push(transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET));
                crate::barstat::rb(list, &pre);
                let compose_slot = slot.map_or(0, |i| i + 1);
                if let Err(err) = composer.record(
                    self,
                    compose_slot,
                    list,
                    (texture, base_fmt, placement[0]),
                    over.map(|(over, _, over_fmt)| (over, over_fmt, placement[1])),
                    &back,
                    (width, height),
                ) {
                    copy.close();
                    drop(back);
                    // The mutex goes back first: the fallback present locks it again.
                    drop(presentation);
                    tracing::warn!(%err, "could not record display composite; presenting the base plane");
                    return self.present_planes(texture, state_u32, None, frame, video);
                }
                // Once for two planes, once for one plane placed.
                static ONCE: [std::sync::atomic::AtomicBool; 2] = [const { std::sync::atomic::AtomicBool::new(false) }; 2];
                if !ONCE[usize::from(over.is_none())].swap(true, Ordering::Relaxed) {
                    tracing::info!(
                        frame,
                        width,
                        height,
                        base_format = base_fmt.0,
                        overlay_format = over.map(|(_, _, f)| f.0),
                        ?placement,
                        "display output: compositing the planes (an overlay, or part of a plane or a place on the screen)"
                    );
                }
                let mut post = Vec::with_capacity(3);
                if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                    post.push(transition(texture, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, state));
                }
                if let Some((over, over_state, _)) = over
                    && over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                {
                    post.push(transition(over, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, over_state));
                }
                post.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                ));
                crate::barstat::rb(list, &post);
                true
            } else {
                false
            }
        } else if let (Some(view), Some(composer)) = (single, p.single.as_mut()) {
            let mut pre = Vec::with_capacity(2);
            if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                pre.push(transition(texture, state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
            }
            pre.push(transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET));
            list.ResourceBarrier(&pre);
            if let Err(err) = composer.record(
                self,
                slot.map_or(0, |i| i + 1),
                list,
                (texture, view, crate::compose::Placement::WHOLE),
                None,
                &back,
                (width, height),
            ) {
                copy.close();
                tracing::warn!(%err, format = desc.Format.0, "could not record the single-plane draw; frame not shown");
                return None;
            }
            let mut post = Vec::with_capacity(2);
            if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                post.push(transition(texture, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, state));
            }
            post.push(transition(&back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST));
            list.ResourceBarrier(&post);
            true
        } else {
            false
        };
        if !composed {
            let mut pre = Vec::with_capacity(2);
            if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                pre.push(transition(texture, state, D3D12_RESOURCE_STATE_COPY_SOURCE));
            }
            pre.push(transition(
                &back,
                D3D12_RESOURCE_STATE_PRESENT,
                D3D12_RESOURCE_STATE_COPY_DEST,
            ));
            crate::barstat::rb(list, &pre);
            list.CopyResource(&back, texture);
        }
        // (`read_now`: asked once per frame; a `now` file landing between two asks
        // must not send a read-back of a list that was sent ahead.)
        #[cfg(feature = "diagnostics")]
        let capture = read_now
            .then(|| {
                if composed {
                    crate::barstat::rb(list, &[transition(
                        &back,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    let res = crate::capture::read_back(&self.device, list, &back);
                    crate::barstat::rb(list, &[transition(
                        &back,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                    res
                } else {
                    crate::capture::read_back(&self.device, list, texture)
                }
            })
            .flatten();
        // What is shown: the composed back buffer, or the texture just
        // copied into it whole.
        let shot = shot.and_then(|request| {
            let read = if composed {
                list.ResourceBarrier(&[transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                let read = crate::screenshot::read_back(&self.device, list, &back, 0);
                list.ResourceBarrier(&[transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
                read
            } else {
                crate::screenshot::read_back(&self.device, list, texture, 0)
            };
            match read {
                Some((buffer, footprint)) => Some((request, buffer, footprint)),
                None => {
                    request.fail("The renderer could not allocate a screenshot read-back buffer.");
                    None
                }
            }
        });
        #[cfg(feature = "diagnostics")]
        let probe = if slot.is_some() || composed {
            None
        } else {
            crate::capture::probe(&self.device, list, texture)
        };
        #[cfg(feature = "diagnostics")]
        let watched = if composed {
            None
        } else {
            crate::popwatch::take(&self.device, list, texture)
        };
        #[cfg(test)]
        present_seen::read(&self.device, list, &back);
        // (The panel's middle offset is for a notice drawn before it; the
        // host's layering keeps the panel under the mods and notices.)
        p.panel.draw(self, copy, &back, (width, height), format, None);
        modlayer::draw(&mut p.mods, self, copy, &back, (width, height), format);
        p.notice.draw(self, copy, &back, (width, height), format);
        p.advisor.draw(self, copy, &back, (width, height), format);
        p.menu.draw(self, copy, &back, (width, height), format);
        #[cfg(not(feature = "diagnostics"))]
        let _ = frame;
        if composed {
            crate::barstat::rb(list, &[transition(
                &back,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_PRESENT,
            )]);
        } else {
            let mut post = Vec::with_capacity(2);
            if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                post.push(transition(texture, D3D12_RESOURCE_STATE_COPY_SOURCE, state));
            }
            post.push(transition(
                &back,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_PRESENT,
            ));
            crate::barstat::rb(list, &post);
        }
        // Sampled-slot bitmask readback + GPU clear (once every SWEEP_EVERY frames).
        let sampled_copied = crate::sampled::on_present(self, list, frame);
        // FSR 3 frame generation: this frame's prepare dispatch, last in
        // the list before the Present (its own descriptor heaps). `video`
        // is the class decided at this title present, not one sampled
        // again here or by the async present worker.
        crate::streamline::fsr::before_present(
            &self.device,
            &p.swap_chain,
            list,
            [width, height],
            format,
            (texture, state_u32),
            composed && overlay.is_some(),
            video,
        );
        copy.close();
        let flown = match slot {
            Some(i) => {
                let flown = self.execute_own(copy);
                p.ahead[i].1 = flown;
                flown
            }
            None => {
                self.execute(&[copy]);
                0
            }
        };
        if sampled_copied {
            crate::sampled::sent(flown, frame);
        }
        #[cfg(feature = "diagnostics")]
        if let Some(taken) = watched {
            crate::popwatch::sent(taken, flown, frame);
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = flown;
        // The list was run and waited for (`read_now`): the rows are there.
        if let Some((request, buffer, footprint)) = shot {
            crate::screenshot::save(request, &buffer, &footprint, frame);
        }
        #[cfg(feature = "diagnostics")]
        if let Some((buffer, footprint)) = capture {
            if slot.is_some() {
                crate::capture::save_after(frame, buffer, footprint, flown);
            } else {
                crate::capture::save_read_back(frame, &buffer, &footprint);
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::replay::record::present(texture, state);
        let mut showing = crate::timeline::span("the host's Present");
        // Diagnostics: where this thread is inside the Present (frame
        // generation's pacing, the swap chain) is sampled too.
        #[cfg(all(windows, feature = "diagnostics"))]
        crate::timeline::title_thread();
        // Frame generation: the frame's markers, constants and tags.
        let presenting = crate::streamline::present_begins(
            frame,
            crate::streamline::Planes {
                base: (texture, state_u32),
                overlay: overlay.filter(|_| composed),
                size: [width, height],
            },
            video,
        );
        let called = crate::streamline::present_called(&presenting);
        #[cfg(feature = "diagnostics")]
        {
            let last_submission = STARTED.load(Ordering::Acquire);
            let queue = self.queue.as_raw() as usize;
            crate::capture::dlss::present_boundary(frame, last_submission, queue);
            crate::capture::material::present_boundary(frame, last_submission, queue);
        }
        let shown = if let Some(own) = p.own.as_mut() {
            own.hand(&self.queue, &p.swap_chain, &back, p.presents_tearing, frame);
            windows::core::HRESULT(0)
        } else if present_aside::on() {
            present_aside::hand(p.swap_chain.clone(), p.presents_tearing, frame);
            windows::core::HRESULT(0)
        } else {
            p.swap_chain.Present(0, if p.presents_tearing { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) })
        };
        let mut retry = None;
        if shown.is_err() && p.presents_tearing {
            // A white window on an RTX 5070 at 1440p (2026-11-28): presents that may tear
            // were not shown. The rest of the run presents at the next refresh.
            tracing::warn!(code = %shown, frame, "a present shown at once was refused; presenting at the next refresh for the rest of the run");
            p.presents_tearing = false;
            retry = Some(p.swap_chain.Present(0, DXGI_PRESENT(0)).0);
        } else if shown.is_err() && !p.present_refused {
            p.present_refused = true;
            tracing::warn!(code = %shown, frame, "a present was refused (logged once)");
        }
        crate::streamline::present_returned(called);
        crate::streamline::present_ends(presenting);
        crate::streamline::fsr::presented(&p.swap_chain, frame);
        showing.next("the frame meter");
        panel::check_flush_keys();
        p.advisor.frame();
        p.menu.frame(p.hwnd);
        p.meter.frame(p.hwnd, shown.0, retry, (width, height), &mut p.panel);
        showing.end();
        #[cfg(feature = "diagnostics")]
        let black = probe.is_some_and(|b| crate::capture::black(&b));
        crate::sampled::wake_pending();
        #[cfg(feature = "diagnostics")]
        return Some(black);
        #[cfg(not(feature = "diagnostics"))]
        Some(false)
    }
}

/// Lets the swap chain and what presents with it go, once everything
/// sent has run (`victory upscaler-check`: before Streamline is shut
/// down; nothing presents afterwards).
pub(crate) fn drop_presenter(&self) {
    settle_now(WHY_SYNC);
    if present_aside::on() {
        present_aside::wait();
    }
    *self.presenter.lock().unwrap_or_else(|e| e.into_inner()) = Presentation::default();
}

/// DXGI's own present counters for the live swap chain (`victory
/// upscaler-check --validate-framegen`): `GetLastPresentCount`, and
/// `GetFrameStatistics`' present and refresh counts when DXGI has them.
/// Through Streamline's proxy these are the native swap chain's, so they
/// include presents frame generation made, unlike the SDK's own count.
pub(crate) fn present_counts(&self) -> Option<(u32, Option<(u32, u32)>)> {
    let presentation = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
    let p = presentation.presenter.as_ref()?;
    // SAFETY: plain queries on our live swap chain.
    unsafe {
        let last = p.swap_chain.GetLastPresentCount().ok()?;
        let mut stats = DXGI_FRAME_STATISTICS::default();
        let frame = p.swap_chain.GetFrameStatistics(&mut stats).ok().map(|()| (stats.PresentCount, stats.PresentRefreshCount));
        Some((last, frame))
    }
}

/// Whether the window we present to is the foreground window. DLSS
/// Frame Generation makes no frames while it is not ("DLSS-G disabled:
/// window not focused" in Streamline's log), with status 0.
pub(crate) fn present_window_focused(&self) -> Option<bool> {
    let presentation = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
    let hwnd = presentation.presenter.as_ref()?.hwnd;
    // SAFETY: a plain query.
    Some(unsafe { GetForegroundWindow() } == hwnd)
}

/// The foreground window's process id and class, and ours, for the FG
/// probe's report of where focus went.
pub(crate) fn foreground_owner(&self) -> String {
    let ours = self.presenter.lock().unwrap_or_else(|e| e.into_inner()).presenter.as_ref().map(|p| p.hwnd);
    // SAFETY: plain queries; the buffer outlives the call.
    unsafe {
        let front = GetForegroundWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(front, Some(&mut pid));
        let mut class = [0u16; 128];
        let n = GetClassNameW(front, &mut class).max(0) as usize;
        format!(
            "foreground={front:?} pid={pid} class={} ours={ours:?} our_pid={}",
            String::from_utf16_lossy(&class[..n]),
            std::process::id()
        )
    }
}

/// Brings the window we present to to the foreground (`victory
/// upscaler-check --validate-framegen` only). Windows grants this only
/// to a process allowed the foreground (started from the foreground
/// window, or after the user's input); otherwise the taskbar button
/// flashes and the user clicks the window. Says whether it is in front.
pub(crate) fn focus_present_window(&self) -> Option<bool> {
    let hwnd = self.presenter.lock().unwrap_or_else(|e| e.into_inner()).presenter.as_ref()?.hwnd;
    // SAFETY: plain calls on our own live window.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
        Some(GetForegroundWindow() == hwnd)
    }
}

pub(super) fn presenter(
    &self,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> windows::core::Result<Presenter> {
    let hwnd = match title_window() {
        Some(hwnd) => hwnd,
        None => window(width, height)?,
    };
    self.log_video_memory("right before the swap chain is made");
    // SAFETY: plain object creation for our window.
    unsafe {
        let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let tearing = tearing(&factory);
        tracing::info!(tearing, "swap chain: frames shown as soon as presented (VICTORY_TEARING=0: at the next refresh)");
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: BUFFERS,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            Flags: chain_flags(tearing).0 as u32,
            ..Default::default()
        };
        // FSR 3 frame generation (where DLSS Frame Generation does not
        // run): FidelityFX's frame interpolation swap chain.
        let fsr = crate::streamline::fsr::swap_chain(&factory, &self.device, &self.queue, hwnd, &desc);
        // A queue of the swap chain's own (`VICTORY_PRESENT_QUEUE=1`), where no frame
        // generation takes the swap chain.
        let mut own = None;
        // With frame generation, through Streamline's factory proxy and
        // on its queue proxy: the swap chain is its proxy.
        let proxied = if fsr.is_some() { None } else { crate::streamline::swap_chain_factory(&factory) }.map(|(proxy, queue)| {
            proxy
                .CreateSwapChainForHwnd(&queue, hwnd, &desc, None, None)
                .and_then(|s| s.cast::<IDXGISwapChain3>())
        });
        let swap_chain = if let Some(swap_chain) = fsr { swap_chain } else { match proxied {
            Some(Ok(swap_chain)) => {
                crate::streamline::swap_chain_made(true, None);
                swap_chain
            }
            Some(Err(e)) => {
                crate::streamline::swap_chain_made(false, Some(&e));
                factory.CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)?.cast::<IDXGISwapChain3>()?
            }
            // (`VICTORY_STREAMLINE_PRESENT=1`, DLSS without frame
            // generation: Streamline's proxy of it, for its present hook.)
            None => {
                if present_aside::own_queue() {
                    match present_aside::Own::new(&self.device) {
                        Ok(made) => own = Some(made),
                        Err(e) => tracing::warn!(error = %e, "no queue of the swap chain's own (VICTORY_PRESENT_QUEUE=1): it is made on the main queue"),
                    }
                }
                match &own {
                    Some(own) => factory.CreateSwapChainForHwnd(&own.queue, hwnd, &desc, None, None)?.cast::<IDXGISwapChain3>()?,
                    None => crate::streamline::present_hooked(
                        factory.CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)?.cast::<IDXGISwapChain3>()?,
                    ),
                }
            }
        } };
        no_alt_enter(&swap_chain, hwnd);
        let copy = self.new_list()?;
        copy.close();
        tracing::info!(width, height, format = format.0, "presenting to a window");
        self.log_video_memory("right after the swap chain is made");
        Ok(Presenter {
            swap_chain,
            width,
            height,
            format,
            copy,
            ahead: Vec::new(),
            hwnd,
            meter: Meter::new(),
            composer: None,
            single: None,
            panel: panel::Panel::new(),
            mods: victory_mods_hud::ModLayer::new(),
            notice: panel::Notice::new(),
            advisor: panel::Advisor::new(),
            menu: menu::Menu::new(),
            tearing,
            presents_tearing: tearing,
            present_refused: false,
            own,
        })
    }
}
}
