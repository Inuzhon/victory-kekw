use super::*;

pub(crate) fn make_swap_chain(
    ffx: &Ffx,
    factory: &IDXGIFactory2,
    queue: &ID3D12CommandQueue,
    hwnd: HWND,
    desc: &DXGI_SWAP_CHAIN_DESC1,
    ml: Option<MlProviders>,
) -> Option<IDXGISwapChain3> {
    let mut made: *mut c_void = std::ptr::null_mut();
    let mut version = Version { header: Header::new(CREATE_SWAPCHAIN_VERSION_DX12), version: SWAPCHAIN_VERSION };
    let mut create = CreateSwapChainForHwnd {
        header: Header::new(CREATE_SWAPCHAIN_FOR_HWND_DX12),
        swap_chain: &mut made,
        hwnd,
        desc,
        fullscreen: std::ptr::null(),
        factory: factory.as_raw(),
        queue: queue.as_raw(),
    };
    let mut selected = ProviderOverride {
        header: Header { kind: OVERRIDE_VERSION, next: &raw mut version.header },
        id: ml.map_or(0, |providers| providers.swap_chain),
    };
    create.header.next = if ml.is_some() { &raw mut selected.header } else { &raw mut version.header };
    let mut context: Box<Context> = Box::new(std::ptr::null_mut());
    // SAFETY: filled descriptions that live through the call.
    let code = unsafe { (ffx.create)(&mut *context, (&raw mut create).cast(), std::ptr::null()) };
    if code != OK {
        tracing::warn!(code, "FSR 3 frame generation: FidelityFX swap chain creation failed");
        return None;
    }
    if made.is_null() {
        // SAFETY: creation succeeded, so the context must be retired before retrying.
        unsafe { (ffx.destroy)(&mut *context, std::ptr::null()) };
        return None;
    }
    // SAFETY: the swap chain FidelityFX made, with the reference it gave us.
    let swap_chain = unsafe { IDXGISwapChain4::from_raw(made) };
    let swap_chain = match swap_chain.cast::<IDXGISwapChain3>() {
        Ok(s) => s,
        Err(e) => {
            // SAFETY: the context just created and an interpolation swap chain still held here.
            unsafe { (ffx.destroy)(&mut *context, std::ptr::null()) };
            tracing::warn!(error = %e, "FSR 3 frame generation: the swap chain has no IDXGISwapChain3");
            return None;
        }
    };
    if let Some(ml) = ml {
        let valid = ffx.query.is_some_and(|query| active_provider(query, &mut context, ml.swap_chain, b"4.0.0"));
        if !valid {
            tracing::warn!("FSR 4 frame generation: the created proxy did not confirm provider 4.0.0; using ordinary presents");
            // SAFETY: the just-created proxy has no presents or callbacks queued.
            unsafe { (ffx.destroy)(&mut *context, std::ptr::null()) };
            return None;
        }
        tracing::info!("FSR 4 frame generation: FidelityFX confirmed swap-chain provider 4.0.0");
    }
    camera::clear();
    // Prevent DXGI's exclusive fullscreen Alt+Enter transition, which freezes
    // FidelityFX's frame interpolation swap chain (same rule as Streamline).
    // SAFETY: valid factory and HWND from swap chain creation.
    unsafe {
        let _ = factory.MakeWindowAssociation(hwnd, windows::Win32::Graphics::Dxgi::DXGI_MWA_NO_ALT_ENTER);
    }
    *live() = Some(Live {
        swap_chain_context: context, swap_chain: swap_chain.as_raw(), framegen: None,
        frame_id: 0, refused: None, ml, missing_camera: Default::default(), reset_history: true,
        first_present_count: None, generated_start: 0, prepare_start: 0, reported_presents: false,
        bars: super::super::fg_rect::Bars::new(),
    });
    ML_ACTIVE.store(ml.is_some(), Release);
    SWAP_CHAIN.store(true, Release);
    // The colour without the interface is copied in front of the title's interface composite, as for DLSS
    // Frame Generation (`VICTORY_FRAMEGEN_HUDLESS=0`: not).
    let hudless = std::env::var("VICTORY_FRAMEGEN_HUDLESS").map_or(true, |v| v.trim() != "0");
    super::super::HUDLESS_WANTED.store(hudless, Release);
    tracing::info!(
        width = desc.Width,
        height = desc.Height,
        format = desc.Format.0,
        "FSR 3 frame generation: our swap chain is FidelityFX's frame interpolation swap chain"
    );
    Some(swap_chain)
}

/// The swap chain's buffers are about to be made again (everything sent has
/// run): the frame generation context goes, and is made again for the new
/// size at the next present with an upscaling.
pub(crate) fn resizing() {
    camera::clear();
    let Some(ffx) = FFX.get() else { return };
    let mut live = live();
    if let Some(live) = live.as_mut()
        && retire(ffx, live)
    {
        tracing::info!("FSR 3 frame generation: its context goes with the swap chain's buffers");
    }
}

/// Shut down the diagnostic's FidelityFX contexts while the host still
/// owns the interpolation swap chain and before Streamline shuts down.
pub(crate) fn drop_swap_chain() {
    let Some(ffx) = FFX.get() else { return };
    let Some(mut live) = live().take() else { return };
    retire(ffx, &mut live);
    // SAFETY: all presents have settled, and frame generation has retired.
    let code = unsafe { (ffx.destroy)(&mut *live.swap_chain_context, std::ptr::null()) };
    tracing::info!(code, "FSR 3 frame generation: destroyed the diagnostic's swap chain context");
    SWAP_CHAIN.store(false, Release);
}

/// The frame generation context goes: the swap chain is told to stop calling
/// it and its presents in flight are waited for first. Whether there was one.
pub(crate) fn retire(ffx: &Ffx, live: &mut Live) -> bool {
    live.reset_history = true;
    live.first_present_count = None;
    let Some((context, ..)) = live.framegen.as_mut() else { return false };
    live.frame_id += 1;
    let off = ConfigureFrameGeneration {
        header: Header::new(CONFIGURE_FRAMEGENERATION),
        swap_chain: live.swap_chain,
        present_callback: std::ptr::null(),
        present_callback_user: std::ptr::null_mut(),
        frame_generation_callback: None,
        frame_generation_callback_user: std::ptr::null_mut(),
        frame_generation_enabled: false,
        allow_async_workloads: false,
        hudless_color: Resource::NONE,
        flags: 0,
        only_present_generated: false,
        generation_rect: Rect::default(),
        frame_id: live.frame_id,
    };
    let mut wait = Header::new(DISPATCH_WAIT_FOR_PRESENTS_DX12);
    // SAFETY: our contexts and filled descriptions; nothing of ours uses the
    // frame generation context after this.
    let (disabled, drained) = unsafe {
        ((ffx.configure)(&mut **context, &off.header),
         (ffx.dispatch)(&mut *live.swap_chain_context, &raw mut wait))
    };
    if disabled != OK || drained != OK {
        tracing::warn!(disabled, drained, "FidelityFX could not drain generation; keeping its context alive");
        return false;
    }
    // SAFETY: the proxy has disabled generation and drained every queued present.
    unsafe { (ffx.destroy)(&mut **context, std::ptr::null()) };
    live.framegen = None;
    live.refused = None;
    ON.store(false, Relaxed);
    true
}

pub(crate) extern "C" fn generate(params: *mut Header, user: *mut c_void) -> u32 {
    let Some(ffx) = FFX.get() else { return 1 };
    // SAFETY: `user` is the boxed frame generation context the configuration
    // named; `params` the swap chain's dispatch description.
    let code = unsafe { (ffx.dispatch)(user.cast(), params) };
    if code == OK && ml_active() {
        GENERATED_DISPATCHES.fetch_add(1, Relaxed);
    }
    code
}
