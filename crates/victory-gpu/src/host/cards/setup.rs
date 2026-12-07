use super::super::*;

impl Host {
/// The driver's version, as the system counts it (0: not known).
pub(crate) fn driver(&self) -> i64 {
    let adapter = self.adapter.as_ref();
    // SAFETY: a plain query.
    adapter.map_or(0, |a| unsafe { a.CheckInterfaceSupport(&IDXGIDevice::IID) }.unwrap_or(0))
}

/// Whether the host runs mesh shaders at shader model 6.6 (translated
/// mesh shaders need both); logged once.
pub(crate) fn mesh_shaders(&self) -> bool {
    static MESH: OnceLock<bool> = OnceLock::new();
    *MESH.get_or_init(|| {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
        let mut model = D3D12_FEATURE_DATA_SHADER_MODEL {
            HighestShaderModel: D3D_SHADER_MODEL_6_6,
        };
        // SAFETY: each query writes its own structure of the given size.
        let ok = unsafe {
            self.device
                .CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS7,
                    (&raw mut options).cast(),
                    size_of_val(&options) as u32,
                )
                .is_ok()
                && self
                    .device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_SHADER_MODEL,
                        (&raw mut model).cast(),
                        size_of_val(&model) as u32,
                    )
                    .is_ok()
        };
        let mesh = ok
            && options.MeshShaderTier != D3D12_MESH_SHADER_TIER_NOT_SUPPORTED
            && model.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0;
        tracing::info!(mesh, "host mesh shader support");
        mesh
    })
}

/// Whether the host GPU supports the depth bounds test; logged once.
pub(crate) fn depth_bounds(&self) -> bool {
    static BOUNDS: OnceLock<bool> = OnceLock::new();
    *BOUNDS.get_or_init(|| {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS2::default();
        // SAFETY: writes `options` of the given size.
        let ok = unsafe {
            self.device
                .CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS2,
                    (&raw mut options).cast(),
                    size_of_val(&options) as u32,
                )
                .is_ok()
        };
        let supported = ok && options.DepthBoundsTestSupported.as_bool();
        tracing::info!(supported, "host depth bounds support");
        supported
    })
}

/// A new list, open for recording.
pub(crate) fn new_list(&self) -> windows::core::Result<HostList> {
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    #[cfg(feature = "diagnostics")]
    let before = private_bytes();
    let list = self.make_list();
    LISTS[0].fetch_add(1, Ordering::Relaxed);
    // (May shrink while a list is made, on another thread's account:
    // added as it is, the sum is what counts.)
    #[cfg(feature = "diagnostics")]
    LISTS[2].fetch_add(private_bytes().wrapping_sub(before), Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    {
        use crate::copystat::{C, add};
        add(C::HostLists, 1);
        add(C::HostListNs, started.elapsed().as_nanos() as u64);
    }
    list
}

/// An allocator and a closed list for a prelude.
pub(crate) fn make_prelude(&self) -> Option<Prelude> {
    // SAFETY: plain object creation.
    let made: windows::core::Result<Prelude> = unsafe {
        (|| {
            let allocator: ID3D12CommandAllocator =
                self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList =
                self.device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            Ok((allocator, list))
        })()
    };
    LISTS[1].fetch_add(1, Ordering::Relaxed);
    match made {
        Ok(prelude) => {
            PRELUDES_ALIVE.fetch_add(1, Ordering::Relaxed);
            Some(prelude)
        }
        Err(e) => {
            tracing::warn!(error = %e, "no host list for a prelude");
            None
        }
    }
}

pub(crate) fn make_list(&self) -> windows::core::Result<HostList> {
    // SAFETY: plain object creation.
    unsafe {
        let allocator: ID3D12CommandAllocator = self
            .device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
        let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            &allocator,
            None,
        )?;
        let prelude = Mutex::new(None);
        if !lazy_prelude() {
            *prelude.lock().unwrap_or_else(|e| e.into_inner()) = self.make_prelude().map(|p| (p, now_ms()));
        }
        #[cfg(feature = "diagnostics")]
        let notes = std::sync::Arc::<Mutex<Vec<Note>>>::default();
        let pipelines = std::sync::Arc::<Mutex<std::collections::BTreeSet<String>>>::default();
        #[cfg(feature = "diagnostics")]
        let indirects = indirects::Shared::default();
        #[cfg(feature = "diagnostics")]
        if dred_on() || dred_light() {
            static NUMBER: AtomicU32 = AtomicU32::new(0);
            let number = NUMBER.fetch_add(1, Ordering::Relaxed);
            name(&list, || format!("victory host list {number}"));
            let mut all = LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner());
            if number.is_multiple_of(256) {
                all.retain(|_, l| l.0.strong_count() > 0);
            }
            all.insert(
                number,
                (
                    std::sync::Arc::downgrade(&notes),
                    std::sync::Arc::downgrade(&pipelines),
                    std::sync::Arc::downgrade(&indirects),
                ),
            );
        }
        // The list is open and empty: its run is timed from here.
        let meter = crate::cardmeter::begin(&list, crate::cardmeter::Kind::Lists).raw();
        Ok(HostList {
            allocator: Mutex::new((allocator, now_ms())),
            list7: list.cast::<ID3D12GraphicsCommandList7>().ok(),
            list,
            deferred: Mutex::default(),
            scratch: Mutex::default(),
            shared_scratch: Mutex::new(Scratch::shared()),
            states: Mutex::default(),
            twins: Mutex::default(),
            alias_tracker: Mutex::default(),
            has_prelude_uploads: std::sync::atomic::AtomicBool::new(false),
            has_twins: std::sync::atomic::AtomicBool::new(false),
            prelude,
            pipelines,
            #[cfg(feature = "diagnostics")]
            indirects,
            budget: OnceLock::new(),
            card_budget: OnceLock::new(),
            queries: Mutex::default(),
            query_readback: OnceLock::new(),
            indirect_args: Mutex::default(),
            batch_args: Mutex::default(),
            coming: Mutex::default(),
            epoch: std::sync::atomic::AtomicU64::new(next_epoch()),
            title_calls: std::sync::atomic::AtomicU64::new(0),
            indirect_run: Mutex::default(),
            holding: std::sync::atomic::AtomicBool::new(false),
            has_placed: std::sync::atomic::AtomicBool::new(false),
            upscale: std::sync::atomic::AtomicU64::new(0),
            hudless: std::sync::atomic::AtomicU64::new(0),
            left_open: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
            mesh_bound: std::sync::atomic::AtomicBool::new(false),
            rests: std::sync::atomic::AtomicU64::new(0),
            _alive: Counted::new(),
            meter: AtomicU32::new(meter),
            pipeline_meter: AtomicU32::new(u32::MAX),
            #[cfg(feature = "diagnostics")]
            notes,
            #[cfg(feature = "diagnostics")]
            stamps: OnceLock::new(),
        })
    }
}

/// The card's clock ([`CARD_CLOCK_US`]), made at the first send.
pub(crate) fn card_clock(&self) -> Option<&'static CardClock> {
    static CLOCK: OnceLock<Option<CardClock>> = OnceLock::new();
    static WATCH: std::sync::Once = std::sync::Once::new();
    let clock = CLOCK
        .get_or_init(|| {
            // SAFETY: a plain fence on our device.
            let fence = unsafe { self.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
            Some(CardClock {
                fence,
                state: Mutex::new((0, None)),
                sent: std::sync::Condvar::new(),
            })
        })
        .as_ref()?;
    WATCH.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-card-clock".into()).spawn(move || card_clock_watch(clock)) {
            tracing::warn!(error = %e, "no thread for the card's clock: the frame line's idle times stay 0");
        }
    });
    Some(clock)
}

/// Lists of ours just went to the queue: the clock's signal goes
/// behind them, and an idle stretch of the card, if one was under way,
/// ends here ([`CARD_CLOCK_US`]).
pub(crate) fn card_sent(&self) {
    let Some(clock) = self.card_clock() else {
        return;
    };
    let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
    // Invalidate an older observation even if the new signal fails. The watcher can
    // only open the next gap after observing this value with no later send.
    state.0 += 1;
    let target = state.0;
    // SAFETY: our queue and the clock's fence.
    let _ = unsafe { self.queue.Signal(&clock.fence, target) };
    if let Some((since, worked_then)) = state.1.take() {
        gaps::change(gaps::Change::Empty(false));
        crate::timeline::point("queue empty interval ends", target);
        CARD_CLOCK_US[0].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
        CARD_CLOCK_US[1].fetch_add(worked().saturating_sub(worked_then), Ordering::Relaxed);
    }
    drop(state);
    clock.sent.notify_one();
}

/// Whether the host has what copies in the card's memory need (three
/// lists and the compare); made aside ([`made_aside`]) at the first ask.
/// A copy goes to the card's memory only if it has: a buffer made before
/// then keeps its copy in the PC's memory.
pub(crate) fn card_ready(&self) -> bool {
    static READY: OnceLock<Option<()>> = OnceLock::new();
    static ASKED: std::sync::Once = std::sync::Once::new();
    made_aside(&READY, &ASKED, "victory-card-compare", || match host()?.make_card_work() {
        Ok((shared, work)) => {
            let _ = CARD_SHARED.set(shared);
            *CARD_WORK.lock().unwrap_or_else(|e| e.into_inner()) = Some(work);
            Some(())
        }
        Err(e) => {
            tracing::warn!(error = %e, "no host copies in the card's memory: the compare could not be made");
            None
        }
    })
    .is_some()
}
}
