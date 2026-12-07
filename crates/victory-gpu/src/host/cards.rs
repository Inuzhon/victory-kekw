use super::*;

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
pub(super) fn make_prelude(&self) -> Option<Prelude> {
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

pub(super) fn make_list(&self) -> windows::core::Result<HostList> {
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
pub(super) fn card_clock(&self) -> Option<&'static CardClock> {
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
pub(super) fn card_sent(&self) {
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

pub(super) fn make_card_work(&self) -> windows::core::Result<(CardShared, CardWork)> {
    // The system's compiler, then DXC (Wine's builtin refuses it).
    let code = crate::hlsl::compile_for("card compare", CARD_COMPARE, "main", "cs_5_1")?;
    let batch_code = crate::hlsl::compile_for("card compare batch", CARD_COMPARE_BATCH, "main", "cs_5_1")?;
    let list = || self.make_prelude().ok_or_else(windows::core::Error::empty);
    // A megabyte of results: 262,144 pieces, 16 GB of declared ranges
    // in one submission. Twice that for `[piece, out_at_bytes]` batch jobs.
    const RESULTS: u64 = 1 << 20;
    const JOBS: u64 = RESULTS * 2;
    let (differs, data) = self.shared_buffer(RESULTS).ok_or_else(windows::core::Error::empty)?;
    name(&differs, || "card compare results".into());
    let (jobs, jobs_data) = self.upload_buffer_own(JOBS).ok_or_else(windows::core::Error::empty)?;
    name(&jobs, || "card compare batch jobs".into());
    // (Bound for every single pass, as the root signature has it, with or
    // without the capture.)
    let slots_bytes = RESULTS + u64::from(CAPTURE_COUNTERS) * 4;
    let (slots, slots_data) = self.shared_buffer(slots_bytes).ok_or_else(windows::core::Error::empty)?;
    name(&slots, || "card compare capture slots".into());
    let capture = land_capture()
        .then(|| {
            let bytes = land_capture_bytes() / CAPTURE_SLOT * CAPTURE_SLOT;
            let made = self.shared_buffer(bytes);
            if made.is_none() {
                tracing::warn!(bytes, "no memory for the compare's capture (VICTORY_LAND_CAPTURE): pieces are fetched as before");
            }
            made.map(|(buffer, data)| {
                name(&buffer, || "card compare capture".into());
                (buffer, data as usize, bytes)
            })
        })
        .flatten();
    // SAFETY: the blobs' own bytes; each root signature is inside its
    // shader.
    unsafe {
        let bytes = code.as_slice();
        let root: ID3D12RootSignature = self.device.CreateRootSignature(0, bytes)?;
        let pso: ID3D12PipelineState = self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: bytes.as_ptr().cast(),
                BytecodeLength: bytes.len(),
            },
            ..Default::default()
        })?;
        let batch_bytes = batch_code.as_slice();
        let batch_root: ID3D12RootSignature = self.device.CreateRootSignature(0, batch_bytes)?;
        let batch_pso: ID3D12PipelineState = self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&batch_root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: batch_bytes.as_ptr().cast(),
                BytecodeLength: batch_bytes.len(),
            },
            ..Default::default()
        })?;
        #[cfg(feature = "diagnostics")]
        name(&pso, || crate::replay::play::COMPARE.into());
        #[cfg(feature = "diagnostics")]
        name(&batch_pso, || crate::replay::play::COMPARE_BATCH.into());
        Ok((
            CardShared {
                root,
                pso,
                batch_root,
                batch_pso,
                jobs: (jobs, jobs_data as usize, JOBS),
                differs: (differs, data as usize, RESULTS),
                slots: (slots, slots_data as usize, slots_bytes),
                capture,
            },
            CardWork {
                sync: vec![list()?],
                check: vec![list()?],
                fetch: list()?,
                fetched: None,
                fetched_large_at: 0,
                jobs_taken: 0,
                taken: 0,
                out: 0,
                ring: CaptureRing::default(),
                counter: 0,
            },
        ))
    }
}

/// Before a submission's lists run, for copies in the card's memory
/// ([`crate::shadow::cards`]): what changed on their CPU side since
/// the last submission goes to their card side (a list of ours, run
/// now; the submission's lists follow it on the queue), and the ranges
/// this submission's shaders may write get a compare to run after its
/// lists. `None` if there is nothing to do.
///
/// `flown`: the submission is sent ahead with [`relay`]. Its compare
/// then stores the hashes it makes (see [`flagged_pieces`] and
/// `relay`).
/// `picked`: ranges that may be written too, and ranges to look at
/// (`crate::picked`).
pub(super) fn card_before(&self, declared: &[Declared], picked: &crate::picked::Ranges, flown: bool) -> Option<CardPlan> {
    if !crate::shadow::cards() {
        return None;
    }
    // With the relay: the order of the queue is held from here until
    // what is taken is on the queue, and the taking is numbered.
    let mut order = relay().then(|| QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
    let card_declared = if crate::picked::lands() && !picked.written.is_empty() {
        let owned: Vec<Declared> = declared.iter().filter(|(shadow, _)| shadow.carded()).cloned().collect();
        CardDeclared::Owned(crate::picked::with(owned, &picked.written))
    } else {
        CardDeclared::Borrowed(declared)
    };
    let looked = CardLooked::Borrowed(&picked.looked);
    let take = self.card_take_prepared(card_declared, looked, order.as_deref_mut())?;
    self.card_record(take, order, flown)
}

/// [`Host::card_before`]'s first half: what changed on the copies' CPU
/// sides is taken, numbered with `order` (the order of the queue, which
/// the caller holds), with its bytes as they are now ([`send`]); copies
/// declared for the first time get the buffers of their hashes.
pub(super) fn card_take(&self, declared: &[Declared], picked: &crate::picked::Ranges, order: Option<&mut u64>) -> Option<CardTake<'static>> {
    if !crate::shadow::cards() {
        return None;
    }
    // The ranges this submission's shaders may write, per copy.
    let owned: Vec<Declared> = declared.iter().filter(|(shadow, _)| shadow.carded()).cloned().collect();
    let owned = if crate::picked::lands() && !picked.written.is_empty() {
        crate::picked::with(owned, &picked.written)
    } else {
        owned
    };
    let card_declared = CardDeclared::Owned(owned);
    // (Of a copy with a declared range here, that says it.)
    let looked = if picked.looked.is_empty() {
        CardLooked::Owned(Vec::new())
    } else {
        CardLooked::Owned(
            picked.looked.iter().filter(|l| !card_declared.contains_shadow(&l.0)).cloned().collect(),
        )
    };
    self.card_take_prepared(card_declared, looked, order)
}

pub(super) fn card_take_prepared<'a>(
    &self,
    declared: CardDeclared<'a>,
    looked: CardLooked<'a>,
    order: Option<&mut u64>,
) -> Option<CardTake<'a>> {
    use std::sync::Arc;
    let sent_as = match order {
        Some(order) => {
            *order += 1;
            *order
        }
        None => 0,
    };
    let gathering = crate::timeline::span("copies in the card's memory: what changed");
    let mut dirty = crate::shadow::card_dirty(sent_as);
    gathering.end();
    if declared.is_empty() && dirty.is_empty() && looked.is_empty(&declared) {
        return None;
    }
    // (Not under CARD_WORK's lock, which the thread that sends holds while
    // it records: the work is made once, before any copy is the card's.)
    if !self.card_ready() {
        return None;
    }
    // A copy whose shader writes are declared for the first time gets
    // its bytes from before, whole.
    let mut whole: Vec<Arc<crate::shadow::Shadow>> = Vec::new();
    for shadow in declared.iter().map(|d| &d.0).chain(looked.iter(&declared).map(|l| &l.0)) {
        if shadow.card_make_before(|size| {
            let before = self.uav_buffer(crate::shadow::card_hash_bytes(size))?;
            name(&before, || "title buffer on the card, hashes of its pieces".into());
            Some(before)
        }) {
            whole.push(shadow.clone());
            if !dirty.iter().any(|(s, _)| Arc::ptr_eq(s, shadow)) {
                dirty.push((shadow.clone(), Arc::new(Vec::new())));
            }
        }
    }
    // The bytes as they are now, whatever later submissions put there.
    let taking = crate::timeline::span("copies in the card's memory: taken");
    let own = if send::own() { send::take(self, &dirty) } else { None };
    taking.end();
    Some(CardTake {
        declared,
        looked,
        sent_as,
        dirty,
        whole,
        own,
    })
}

/// [`Host::card_before`]'s second half: the list that sends what was
/// taken goes to the queue (`order`, if held, is let go once it is
/// there), and the compare of the declared ranges is recorded.
pub(super) fn card_record(&self, take: CardTake<'_>, order: Option<std::sync::MutexGuard<'_, u64>>, flown: bool) -> Option<CardPlan> {
    use std::sync::Arc;
    let CardTake {
        declared,
        looked,
        sent_as,
        dirty,
        whole,
        own,
    } = take;
    let shared = CARD_SHARED.get()?;
    let mut used: Vec<(bool, Prelude)> = Vec::new();
    let mut looks = None;
    let mut upload_slot = None;
    // Whether this plan is counted out yet (`take_card_jobs`).
    let mut out_counted = false;
    let mut fallback_uploads = Vec::new();
    if !dirty.is_empty() {
        let sync = CARD_WORK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|w| w.sync.pop())
            .or_else(|| self.make_prelude());
        let Some(sync) = sync else {
            fail(format_args!("no host list to bring host copies in the card's memory up to date"));
        };
        let _recording = crate::timeline::span("copies in the card's memory: the list");
        let (allocator, list) = &sync;
        // SAFETY: the list's last run finished (it ran ahead of a
        // submission that was waited for, and came back after that);
        // live buffers, and the ranges lie in them.
        let recorded = unsafe {
            (|| -> windows::core::Result<()> {
                allocator.Reset()?;
                list.Reset(allocator, None)?;
                let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Sync);
                if upcheck::on() {
                    looks = upcheck::record(self, list, &dirty);
                }
                // Every copy first, then one barrier call, then every
                // pass: a wait between each copy and its pass had the
                // card do them one after the other.
                let mut sent = Vec::new();
                let mut transitioned = Vec::new();
                if let Some(own) = &own {
                    // Only the private snapshot is immutable for the entire
                    // asynchronous transfer. Keep shared staging on DIRECT.
                    if upq::on() && looks.is_none() {
                        let (source, used) = own.source();
                        if upq::wants(used) {
                            upload_slot = upq::send(self, &self.queue, source, used);
                            if upload_slot.is_none() && used != 0 {
                                upq::fallback();
                            }
                        }
                    }
                    own.record(self, list, &dirty, |shadow| looks.as_ref().is_some_and(|l| l.hold(shadow)),
                        upload_slot.as_ref().and_then(upq::Slot::bounce));
                }
                for (shadow, ranges) in &dirty {
                    let Some((staging, before, _)) = shadow.card_sides() else {
                        continue;
                    };
                    if own.is_none() && !ranges.is_empty() {
                        if let Some(staging) = staging {
                            for &(a, b) in ranges.iter() {
                                list.CopyBufferRegion(&shadow.buffer, a as u64, staging, a as u64, (b - a) as u64);
                            }
                        } else {
                            let upload = self.snapshot_private_ranges(list, &shadow.buffer, shadow.card_data(), ranges);
                            fallback_uploads.push(upload);
                        }
                    }
                    let bytes: u64 = ranges.iter().map(|&(a, b)| (b - a) as u64).sum();
                    crate::shadow::CARD_STATS[0].fetch_add(bytes, Ordering::Relaxed);
                    crate::shadow::CARD_STATS[1].fetch_add(ranges.len() as u64, Ordering::Relaxed);
                    #[cfg(feature = "diagnostics")]
                    traffic::moved(traffic::UP, shadow.span(), ranges.iter().copied());
                    if own.is_none() && before.is_some() && !ranges.is_empty() {
                        let raw = shadow.buffer.as_raw();
                        if !transitioned.contains(&raw) {
                            transitioned.push(raw);
                            sent.push(transition(
                                &shadow.buffer,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                            ));
                        }
                    }
                }
                if !sent.is_empty() {
                    crate::barstat::rb(list, &sent);
                }
                let mut bound_batch: Option<bool> = None;
                let batch_enabled = card_batch();
                let differs_gpu = shared.differs.0.GetGPUVirtualAddress();
                let jobs_gpu = shared.jobs.0.GetGPUVirtualAddress();
                let jobs_cap = (shared.jobs.2 / 8) as u32;
                for (shadow, ranges) in &dirty {
                    let (Some(before_gpu), size) = (shadow.card_before_gpu(), shadow.card_hash_size()) else {
                        continue;
                    };
                    // No twin (it cost the card the copy's size again,
                    // 399 MB in run 75): `before` holds a 128-bit hash
                    // of each 64 KiB piece. The pieces just sent up are
                    // hashed again, all of them the first time; the
                    // compare after the lists hashes the declared
                    // pieces and flags those whose hash is another.
                    let joins = rehash_runs() || own.is_some();
                    let is_whole = whole.iter().any(|s| Arc::ptr_eq(s, shadow));
                    let runs: Vec<crate::shadow::CardSpan> = if is_whole {
                        vec![shadow.card_run(0, usize::MAX)]
                    } else if joins {
                        // (The same pieces in fewer passes, `rehash_runs`: a
                        // bitset of the pieces the ranges touch.)
                        shadow.card_piece_runs(ranges)
                    } else {
                        ranges.iter().map(|&(a, b)| shadow.card_run(a, b)).collect()
                    };
                    // Pending pieces keep their hashes (`lazy`).
                    let runs = if lazy::on(shadow) && !is_whole { lazy::hold_back(shadow, runs) } else { runs };
                    if runs.is_empty() {
                        continue;
                    }
                    let total_pieces_u64: u64 = runs.iter().map(|r| u64::from(r.pieces)).sum();
                    if total_pieces_u64 == 0 {
                        continue;
                    }
                    CARD_PASSES[1].fetch_add(total_pieces_u64, Ordering::Relaxed);
                    let batch_pieces = (batch_enabled && runs.len() > 1)
                        .then(|| u32::try_from(total_pieces_u64).ok())
                        .flatten()
                        .and_then(|t| Some((t, take_card_jobs(t, jobs_cap, &mut out_counted)?)));
                    if let Some((total_pieces, first_job)) = batch_pieces {
                        if bound_batch != Some(true) {
                            list.SetComputeRootSignature(&shared.batch_root);
                            list.SetPipelineState(&shared.batch_pso);
                            list.SetComputeRootShaderResourceView(2, jobs_gpu);
                            list.SetComputeRootUnorderedAccessView(4, differs_gpu);
                            bound_batch = Some(true);
                        }
                        list.SetComputeRootShaderResourceView(1, shadow.buffer_gpu());
                        list.SetComputeRootUnorderedAccessView(3, before_gpu);
                        let mut out = (shared.jobs.1 as *mut [u32; 2]).add(first_job as usize);
                        for run in &runs {
                            for p in 0..run.pieces {
                                out.write([run.first + p, 0]);
                                out = out.add(1);
                            }
                        }
                        let dispatches = card_batch_pass(list, runs[0].skew, size as u32, first_job, total_pieces, 0);
                        CARD_PASSES[0].fetch_add(dispatches, Ordering::Relaxed);
                    } else {
                        if bound_batch != Some(false) {
                            list.SetComputeRootSignature(&shared.root);
                            list.SetPipelineState(&shared.pso);
                            list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                            shared.bind_capture(list);
                            bound_batch = Some(false);
                        }
                        list.SetComputeRootShaderResourceView(1, shadow.buffer_gpu());
                        list.SetComputeRootUnorderedAccessView(2, before_gpu);
                        CARD_PASSES[0].fetch_add(runs.len() as u64, Ordering::Relaxed);
                        for run in runs {
                            card_pass(list, &run, size as u32, 0, 0, [0; 3]);
                        }
                    }
                }
                crate::cardmeter::end(list, timed);
                list.Close()?;
                if let Some(own) = &own {
                    own.copied();
                }
                before_send(&self.queue);
                self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
                Ok(())
            })()
        };
        if let Err(e) = recorded {
            fail(format_args!("host copies in the card's memory could not be brought up to date ({e})"));
        }
        used.push((false, sync));
    }
    drop(order);
    let mut plan = CardPlan {
        ranges: Vec::new(),
        check: None,
        _synced: dirty.into_iter().map(|(shadow, _)| shadow).collect(),
        lists: used,
        sent_as,
        looks,
        sends: own.map(send::Own::memory),
        _fallback_uploads: fallback_uploads,
        upload_slot,
        capture: None,
    };
    // Each byte once, as the copy-back joins the declared ranges. Prepare
    // the merged spans outside `CARD_WORK` so the lock is held only to
    // reserve slots in `differs` and pop a pooled compare list.
    let mut scratch = CardRecordScratchGuard::take();
    for (shadow, ranges) in declared.iter() {
        if ranges.is_empty() {
            continue;
        }
        let twin = shadow.card_has_before();
        let lazy_copy = twin && lazy::on(shadow);
        let start = shadow.span().0 as usize;
        for &(from, to) in normalized_ranges(ranges, &mut scratch.0.ranges) {
            let Some(span) = shadow.card_span(from, to) else {
                continue;
            };
            if lazy_copy {
                // Only what `lazy` picks; the rest is left pending.
                for (i0, i1) in lazy::select(shadow, &span) {
                    let (lo, hi) = (shadow.card_piece(&span, i0).0, shadow.card_piece(&span, i1 - 1).1);
                    if lo >= hi {
                        continue;
                    }
                    let span = shadow.card_run(lo, hi);
                    scratch.0.prepared.push((shadow.clone(), start + lo, start + hi, span, true, false, true));
                }
                continue;
            }
            scratch.0.prepared.push((shadow.clone(), from, to, span, twin, false, false));
        }
    }
    // `lazy`: the pieces forced by a send and the sweep's next ones, of
    // the copies declared or sent up here.
    if lazy::min().is_some() {
        let mut copies: Vec<&Arc<crate::shadow::Shadow>> = Vec::new();
        for shadow in declared.iter().map(|d| &d.0).chain(plan._synced.iter()) {
            if lazy::on(shadow)
                && shadow.card_sides().is_some_and(|(_, before, _)| before.is_some())
                && !copies.iter().any(|s| Arc::ptr_eq(s, shadow))
            {
                copies.push(shadow);
            }
        }
        for shadow in copies {
            let start = shadow.span().0 as usize;
            for span in lazy::sweep(shadow) {
                let (from, to) = (start + span.from as usize, start + span.to as usize);
                scratch.0.prepared.push((shadow.clone(), from, to, span, true, false, true));
            }
        }
    }
    for (shadow, from, len) in looked.iter(&declared) {
        let twin = shadow.card_has_before();
        if twin && let Some(span) = shadow.card_span(*from, from + len) {
            scratch.0.prepared.push((shadow.clone(), *from, from + len, span, true, true, false));
        }
    }
    let check_prelude = {
        let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let work = work.as_mut()?;
        let mut at = work.taken;
        let mut any_compared = false;
        plan.ranges.reserve(scratch.0.prepared.len());
        for (shadow, from, to, span, twin, picked_range, lazy) in scratch.0.prepared.drain(..) {
            let fits = u64::from(at + span.pieces) * 4 <= shared.differs.2;
            if picked_range && !fits {
                continue;
            }
            let compared = twin && fits;
            plan.ranges.push(CardRange {
                shadow,
                declared: (from, to),
                span,
                at,
                compared,
                picked: picked_range,
                lazy,
            });
            if compared {
                at += span.pieces;
                any_compared = true;
            }
        }
        work.taken = at;
        // Slots for what the flown ranges' compares find differing
        // ([`land_capture`]); the counters are numbered with the plans out.
        if flown && any_compared && let Some((_, _, bytes)) = &shared.capture {
            let want: u32 = plan.ranges.iter().filter(|r| r.compared && !r.picked).map(|r| r.span.pieces).sum();
            let slots = (*bytes / CAPTURE_SLOT) as u32;
            if work.out < CAPTURE_COUNTERS
                && let Some(run) = work.ring.take(want.min(slots / 8), slots)
            {
                let counter = ((shared.differs.2 / 4) as u32 + work.counter) * 4;
                work.counter = (work.counter + 1) % CAPTURE_COUNTERS;
                // SAFETY: inside the slots buffer's mapping; the plan that
                // had this counter last is done with (fewer are ever out).
                unsafe { (shared.slots.1 as *mut u32).add(counter as usize / 4).write_volatile(0) };
                plan.capture = Some((Capture { counter, base: run.0, limit: run.1 }, run));
            }
        }
        if !out_counted {
            work.out += 1;
            out_counted = true;
        }
        any_compared.then(|| work.check.pop())
    };
    if let Some(cached_check) = check_prelude {
        let Some(check) = cached_check.or_else(|| self.make_prelude()) else {
            fail(format_args!("no host list for the compare of host copies in the card's memory"));
        };
        let (allocator, list) = &check;
        // SAFETY: the list's last run finished (its submission was
        // waited for, and it came back after that); live buffers; the
        // compare's own root signature.
        let recorded = unsafe {
            (|| -> windows::core::Result<ID3D12CommandList> {
                allocator.Reset()?;
                list.Reset(allocator, None)?;
                let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Check);
                // What the submission's shaders wrote to the compared copies,
                // plus the compare's hash and result buffers, first.
                let mut uav_targets: Vec<&ID3D12Resource> = Vec::new();
                for r in &plan.ranges {
                    if !r.compared || r.span.pieces == 0 {
                        continue;
                    }
                    let Some((_, Some(before), _)) = r.shadow.card_sides() else {
                        continue;
                    };
                    uav_targets.push(&r.shadow.buffer);
                    uav_targets.push(before);
                }
                if !uav_targets.is_empty() {
                    uav_targets.push(&shared.differs.0);
                    let uav = scoped_uav_barriers(uav_targets);
                    crate::barstat::rb(list, &uav);
                }
                let differs_gpu = shared.differs.0.GetGPUVirtualAddress();
                let capture = plan.capture.map(|(c, _)| c);
                // (A plan with slots of the capture is compared in single
                // passes, which capture: the batched compare does not.)
                if card_batch() && capture.is_none() {
                    // Group compared ranges by `(buf_gpu, before_gpu, skew, size, mode)`
                    // for one batched dispatch per copy and mode.
                    let batcher = &mut scratch.0.batcher;
                    for (idx, r) in plan.ranges.iter().enumerate() {
                        if !r.compared || r.span.pieces == 0 {
                            continue;
                        }
                        let (Some(before_gpu), size) = (r.shadow.card_before_gpu(), r.shadow.card_hash_size()) else {
                            continue;
                        };
                        // (What is only looked at keeps its hashes: what
                        // changed there is the next declared range's to land.)
                        // (`lazy`'s keep what they find: a piece left out
                        // keeps its old hashes, one compared takes new ones.)
                        let mode = if r.lazy || flown && !r.picked { 2 } else { 1 };
                        let key = CardBatchKey {
                            buf_gpu: r.shadow.buffer_gpu(),
                            before_gpu,
                            skew: r.span.skew,
                            size: size as u32,
                            mode,
                        };
                        batcher.push(key, idx, u64::from(r.span.pieces));
                    }
                    let jobs_gpu = shared.jobs.0.GetGPUVirtualAddress();
                    let jobs_cap = (shared.jobs.2 / 8) as u32;
                    let mut bound_batch: Option<bool> = None;
                    let mut last_bound = (0u64, 0u64);
                    for group in batcher.groups() {
                        let key = group.key;
                        let batch_pieces = (group.count > 1)
                            .then(|| u32::try_from(group.pieces).ok())
                            .flatten()
                            .and_then(|t| Some((t, take_card_jobs(t, jobs_cap, &mut out_counted)?)));
                        if let Some((total_pieces, first_job)) = batch_pieces {
                            if bound_batch != Some(true) {
                                list.SetComputeRootSignature(&shared.batch_root);
                                list.SetPipelineState(&shared.batch_pso);
                                list.SetComputeRootShaderResourceView(2, jobs_gpu);
                                list.SetComputeRootUnorderedAccessView(4, differs_gpu);
                                bound_batch = Some(true);
                                last_bound = (0, 0);
                            }
                            if last_bound != (key.buf_gpu, key.before_gpu) {
                                list.SetComputeRootShaderResourceView(1, key.buf_gpu);
                                list.SetComputeRootUnorderedAccessView(3, key.before_gpu);
                                last_bound = (key.buf_gpu, key.before_gpu);
                            }
                            let mut out = (shared.jobs.1 as *mut [u32; 2]).add(first_job as usize);
                            for idx in batcher.iter_group(group) {
                                let r = &plan.ranges[idx];
                                for p in 0..r.span.pieces {
                                    out.write([r.span.first + p, (r.at + p) * 4]);
                                    out = out.add(1);
                                }
                            }
                            let dispatches =
                                card_batch_pass(list, key.skew, key.size, first_job, total_pieces, key.mode);
                            CARD_PASSES[2].fetch_add(dispatches, Ordering::Relaxed);
                        } else {
                            if bound_batch != Some(false) {
                                list.SetComputeRootSignature(&shared.root);
                                list.SetPipelineState(&shared.pso);
                                list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                                shared.bind_capture(list);
                                bound_batch = Some(false);
                                last_bound = (0, 0);
                            }
                            if last_bound != (key.buf_gpu, key.before_gpu) {
                                list.SetComputeRootShaderResourceView(1, key.buf_gpu);
                                list.SetComputeRootUnorderedAccessView(2, key.before_gpu);
                                last_bound = (key.buf_gpu, key.before_gpu);
                            }
                            for idx in batcher.iter_group(group) {
                                let r = &plan.ranges[idx];
                                card_pass(list, &r.span, key.size, r.at, key.mode, [0; 3]);
                                CARD_PASSES[2].fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                } else {
                    list.SetComputeRootSignature(&shared.root);
                    list.SetPipelineState(&shared.pso);
                    list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                    shared.bind_capture(list);
                    let mut last_bound = (0u64, 0u64);
                    for r in plan.ranges.iter().filter(|r| r.compared) {
                        let (Some(before_gpu), size) = (r.shadow.card_before_gpu(), r.shadow.card_hash_size()) else {
                            continue;
                        };
                        let buf_gpu = r.shadow.buffer_gpu();
                        if last_bound != (buf_gpu, before_gpu) {
                            list.SetComputeRootShaderResourceView(1, buf_gpu);
                            list.SetComputeRootUnorderedAccessView(2, before_gpu);
                            last_bound = (buf_gpu, before_gpu);
                        }
                        // (`lazy`'s keep what they find: a piece left out
                        // keeps its old hashes, one compared takes new ones.)
                        // A flown range's pieces found differing are also
                        // captured into the plan's slots (4), while it has any.
                        let (mode, cap) = match (flown && !r.picked, capture) {
                            (true, Some(c)) => (6, c.constants()),
                            (true, None) => (2, [0; 3]),
                            (false, _) => (if r.lazy { 2 } else { 1 }, [0; 3]),
                        };
                        card_pass(list, &r.span, size as u32, r.at, mode, cap);
                        CARD_PASSES[2].fetch_add(1, Ordering::Relaxed);
                    }
                }
                crate::cardmeter::end(list, timed);
                list.Close()?;
                list.cast()
            })()
        };
        match recorded {
            Ok(list) => plan.check = Some(list),
            Err(e) => fail(format_args!("the compare of host copies in the card's memory could not be recorded ({e})")),
        }
        plan.lists.push((true, check));
    }
    Some(plan)
}

/// Fallback when the packed upload cannot be allocated. Snapshot only the dirty
/// bytes, so later CPU writes cannot change the source of an in-flight copy.
///
/// # Safety
/// The list is open, ranges are nonempty and within both buffers, and the
/// caller keeps the destination and the returned upload alive through retirement.
pub(super) unsafe fn snapshot_private_ranges(&self, list: &ID3D12GraphicsCommandList, destination: &ID3D12Resource,
    source: *const u8, ranges: &[(usize, usize)]) -> ID3D12Resource {
    let bytes = ranges.iter().map(|&(a, b)| b - a).sum::<usize>();
    let (upload, mapped) = self.upload_buffer(bytes as u64).unwrap_or_else(|| {
        fail(format_args!("could not snapshot {bytes} dirty bytes from a private CPU mirror"))
    });
    let mut offset = 0;
    for &(a, b) in ranges {
        // SAFETY: the ranges are inside the mirror and the new mapping fits their sum.
        unsafe {
            std::ptr::copy_nonoverlapping(source.add(a), mapped.add(offset), b - a);
            list.CopyBufferRegion(destination, a as u64, &upload, offset as u64, (b - a) as u64);
        }
        offset += b - a;
    }
    upload
}

/// With [`relay`]: whether the compare's result area is half taken by
/// plans in the air. It starts from the beginning only when no plan is
/// out, so the caller lets the flights land first.
pub(super) fn card_results_low(&self) -> bool {
    let Some(shared) = CARD_SHARED.get() else {
        return false;
    };
    CARD_WORK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|work| u64::from(work.taken) * 8 > shared.differs.2)
}

/// The plan's submission has run and its results were read
/// ([`Host::card_back`]): its lists are free for the next plan. Called
/// when nothing of ours is on the card, so the compare's results start
/// from the beginning again.
pub(super) fn card_done(&self, plan: CardPlan) {
    if let Some(slot) = plan.upload_slot {
        upq::give_back(slot);
    }
    if let Some(looks) = plan.looks {
        looks.read();
    }
    if let Some(memory) = plan.sends {
        send::give_back(memory);
    }
    let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(work) = work.as_mut() else {
        return;
    };
    for (check, list) in plan.lists {
        if check { work.check.push(list) } else { work.sync.push(list) }
    }
    // Its captured pieces are merged (or it never ran).
    if let Some((_, run)) = plan.capture {
        work.ring.give_back(run);
    }
    work.out = work.out.saturating_sub(1);
    // With the relay other plans may be on the card, their results
    // not read yet: the area starts again only when none is out.
    if !relay() || work.out == 0 {
        work.taken = 0;
        work.jobs_taken = 0;
    }
}

/// With [`relay_copy`]: the card's copy queue and the list that goes to
/// it, for the fetches of [`Host::relay_card_back`]; `None` if they could
/// not be made (said once), and the fetches go to the drawing queue.
/// Made once, by whoever asks first: the thread that lands flights at
/// its first fetch, as before, or [`split_send`] before anything is
/// published, which must know that the fetches will not be on the
/// drawing queue. Only the thread that lands flights uses the list.
pub(super) fn relay_copying(&self) -> Option<&(Prelude, ID3D12CommandQueue)> {
    self.relay_copying
        .get_or_init(|| {
            // SAFETY: plain object creation.
            let made = unsafe {
                (|| -> windows::core::Result<(Prelude, ID3D12CommandQueue)> {
                    let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
                    let list: ID3D12GraphicsCommandList =
                        self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
                    list.Close()?;
                    let queue: ID3D12CommandQueue = self.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_COPY,
                        Priority: D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0,
                        ..Default::default()
                    })?;
                    Ok(((allocator, list), queue))
                })()
            };
            made.inspect_err(|e| {
                tracing::warn!(error = %e, "no copy queue: what shaders wrote to the card's memory is fetched on the drawing queue");
            })
            .ok()
        })
        .as_ref()
}

/// The relay's own list, fence, event for [`Host::relay_card_back`].
pub(super) fn make_relay_fetch(&self) -> Option<RelayFetch> {
    let copying = if relay_copy() { self.relay_copying() } else { None };
    let (list, queue) = match copying {
        Some((list, queue)) => (list.clone(), Some(queue.clone())),
        None => (self.make_prelude()?, None),
    };
    // SAFETY: plain objects of our own.
    unsafe {
        let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
        let event = CreateEventW(None, false, false, None).ok()?;
        Some(RelayFetch {
            list,
            queue,
            fence,
            event,
            sent: 0,
            buffer: None,
            buffer_large_at: 0,
            suspects: torn::Suspects::default(),
            had: crate::land::Had::default(),
        })
    }
}

/// Reuse ordinary fetch capacity; release a peak only after two seconds
/// below that size and under memory pressure. Called between completed
/// fetch/merge operations, never while GPU or CPU users hold the mapping.
pub(super) fn resize_fetch(
    &self,
    buffer: &mut Option<(ID3D12Resource, usize, u64)>,
    large_at: &mut u64,
    needed: u64,
) {
    let now = now_ms();
    let capacity = buffer.as_ref().map_or(0, |b| b.2);
    let wanted = needed.next_multiple_of(16 << 20);
    let grow = needed > capacity;
    if wanted >= capacity {
        *large_at = now;
    }
    let shrink = idle_reclaim() && crate::residency::pressured()
        && wanted < capacity && now.saturating_sub(*large_at) >= 2_000;
    if grow || shrink {
        if wanted == 0 {
            *buffer = None;
        } else if grow {
            // The old one, too small, is let go first: its memory may be
            // what the new one needs (the last fetch on it was waited
            // for). The new one steps down when refused (`fetchmem`);
            // failed growth keeps the caller's allocation-failure path.
            *buffer = None;
            *buffer = self.fetch_buffer(needed);
        } else if let Some(replacement) = self.shared_buffer(wanted).map(|(b, p)| (b, p as usize, wanted)) {
            // Failed shrinking leaves a usable old allocation.
            *buffer = Some(replacement);
        }
        *large_at = now;
    }
}

/// [`land_capture`], in [`Host::relay_card_back`]: pieces the compares
/// captured (offsets in the copy, where their bytes are, the send their
/// flight ran behind) go into title memory as fetched pieces do, each as
/// of its own flight's send (`Shadow::card_merge_relay`).
pub(super) fn land_captured(&self, taken: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, u64)>) {
    use crate::land;
    let merging = std::time::Instant::now();
    let _merging = crate::timeline::span("landing: merging captured pieces");
    let bytes: u64 = taken.iter().map(|t| (t.2 - t.1) as u64).sum();
    CAPTURE_STATS[0].fetch_add(taken.len() as u64, Ordering::Relaxed);
    CAPTURE_STATS[1].fetch_add(bytes, Ordering::Relaxed);
    let mut written = 0;
    if land::on() {
        // In the order they are landed, each byte of a copy once.
        let keys: Vec<land::Piece> = taken.iter().map(|(s, lo, hi, _, _)| (s.id(), s.span().0 as usize + lo, hi - lo)).collect();
        let taken: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, u64)> = land::ordered(&keys)
            .into_iter()
            .map(|(i, title, len)| {
                let (shadow, lo, _, at, after) = &taken[i];
                let from = title - shadow.span().0 as usize;
                (shadow.clone(), from, from + len, at + (from - lo), *after)
            })
            .collect();
        let titles: Vec<(usize, usize)> = taken.iter().map(|(s, lo, hi, _, _)| (s.span().0 as usize + lo, hi - lo)).collect();
        let jobs = land::jobs(&titles);
        let put = std::sync::atomic::AtomicU64::new(0);
        land::each(jobs.len(), &|j| {
            let working = std::time::Instant::now();
            let mut notes = land::Notes::default();
            for run in taken[jobs[j].clone()].chunk_by(|a, b| std::sync::Arc::ptr_eq(&a.0, &b.0) && a.4 == b.4) {
                let addressed: Vec<(usize, usize, usize)> = run.iter().map(|(_, lo, hi, at, _)| (*lo, *hi, *at)).collect();
                // SAFETY: the capture's mapping; the compares that wrote
                // these slots have run (their flights are landing), and
                // the slots are no other plan's before `card_done`.
                let landed = unsafe { run[0].0.land_card(&addressed, run[0].4, &mut notes) };
                put.fetch_add(landed, Ordering::Relaxed);
            }
            notes.flush();
            land::spent(land::stat::CARD_ALL, working);
        });
        land::count(land::stat::JOBS, jobs.len() as u64);
        written = put.into_inner();
    } else {
        let mut title = Vec::new();
        for (shadow, lo, hi, at, after) in &taken {
            // SAFETY: as above.
            let gpu = unsafe { std::slice::from_raw_parts(*at as *const u8, hi - lo) };
            let merged = shadow.card_merge_relay(*lo, gpu, *after, &mut title);
            shadow.walls_merged(gpu.len(), merged);
            written += merged as u64;
        }
    }
    land::spent(land::stat::CARD, merging);
    COPY_BACK[1].fetch_add(written, Ordering::Relaxed);
}

/// [`relay`], on the thread that lands flights: for the plans of the
/// flights being landed (the card has run them), the pieces their
/// compares flagged are fetched, once each, with a list and a wait of
/// this thread's own, and what shaders wrote in them goes into title
/// memory (`Shadow::card_merge_relay`). As [`Host::card_back`], but:
/// no submission lock; a piece flagged under one range of a plan is
/// fetched under all ([`flagged_pieces`]); the fetch runs behind
/// whatever was sent meanwhile, so it may bring a later flight's
/// bytes, which that flight's landing then finds merged already; and
/// nothing is sent back up. `plans` come with the value signalled behind
/// their flight. `meanwhile` is called while the fetch is on its way, if
/// there is one.
pub(super) fn relay_card_back(
    &self,
    plans: &[(&CardPlan, u64)],
    fetch: &mut Option<RelayFetch>,
    meanwhile: &mut dyn FnMut(),
    fetch_fence_time: Option<&mut Duration>,
) {
    use crate::land;
    let gathering = std::time::Instant::now();
    let shared = CARD_SHARED.get();
    let differs = shared.map(|s| (s.differs.1, (s.differs.2 / 4) as usize));
    let slots = shared.map(|s| s.slots.1);
    let capture = shared.and_then(|s| s.capture.as_ref().map(|c| (c.1, c.2)));
    let mut pieces: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, u64)> = Vec::new();
    // Pieces the compares captured ([`land_capture`]): offsets in the
    // copy, where their bytes are, and the send they ran behind.
    let mut taken: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, u64)> = Vec::new();
    let mut total = 0u64;
    if let (Some(fetch), Some(first)) = (fetch.as_mut(), plans.iter().map(|p| p.1).min()) {
        fetch.had.landing(first);
    }
    // SAFETY: the mapping of the results. The compares of these plans
    // have run, and their dwords are given to no other plan before these
    // are done with (`card_done`).
    let differs = differs.map(|(differs, dwords)| unsafe { std::slice::from_raw_parts(differs as *const u32, dwords) });
    // SAFETY: as `differs` (the slots lie beside the results, dword for
    // dword).
    let slots = slots.zip(differs).map(|(slots, d)| unsafe { std::slice::from_raw_parts(slots as *const u32, d.len()) });
    // For each piece (copy, number) a plan of these found differing: where
    // the newest of them captured it, or `None` where it did not, and the
    // piece is fetched.
    let mut captured: std::collections::HashMap<(usize, u32), Option<(usize, u64)>> = std::collections::HashMap::new();
    if let (Some(differs), Some(slots), Some((data, bytes))) = (differs, slots, capture) {
        let at = |slot: u32| {
            let at = u64::from(slot.checked_sub(1)?) * CAPTURE_SLOT;
            (at + CAPTURE_SLOT <= bytes).then(|| data + at as usize)
        };
        for &(plan, _) in plans {
            let mut this: std::collections::HashMap<(usize, u32), Option<(usize, u64)>> = std::collections::HashMap::new();
            for r in plan.ranges.iter().filter(|r| !r.picked) {
                for p in 0..r.span.pieces {
                    let i = (r.at + p) as usize;
                    if r.compared && !differs.get(i).is_none_or(|&d| torn::flagged(d)) {
                        continue;
                    }
                    let slot = if r.compared && plan.capture.is_some() { slots.get(i).copied().unwrap_or(0) } else { 0 };
                    let found = at(slot).map(|a| (a, plan.sent_as));
                    let key = (std::sync::Arc::as_ptr(&r.shadow) as usize, r.span.first + p);
                    // (A piece in two passes of a plan is captured by the
                    // first; the second finds it hashed already.)
                    if !matches!(this.get(&key), Some(Some(_))) {
                        this.insert(key, found);
                    }
                    if plan.capture.is_some() && r.compared && found.is_none() {
                        CAPTURE_STATS[2].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            captured.extend(this);
        }
    }
    if let Some(differs) = differs {
        // Pieces caught while a later flight was at them (`torn`).
        let suspects = fetch.as_ref().map(|f| &f.suspects);
        let mut seen = std::collections::HashSet::new();
        let mut fetched: Vec<(usize, u32)> = Vec::new();
        for &(plan, behind) in plans {
            plan.picked_found(differs);
            plan.lazy_found(differs);
            plan.check_gpu_ro(differs);
            fetched.clear();
            for r in plan.ranges.iter().filter(|r| !r.picked) {
                collect_flagged_range(
                    &mut fetched,
                    FlaggedSpan {
                        copy: std::sync::Arc::as_ptr(&r.shadow) as usize,
                        id: r.shadow.id(),
                        first: r.span.first,
                        pieces: r.span.pieces,
                        at: r.at,
                        compared: r.compared,
                    },
                    differs,
                    suspects,
                );
            }
            fetched.sort_unstable();
            fetched.dedup();
            for r in plan.ranges.iter().filter(|r| !r.picked) {
                let copy = std::sync::Arc::as_ptr(&r.shadow) as usize;
                if upcheck::on() {
                    upcheck::declared(r.shadow.id(), r.span.from as usize, r.span.to as usize);
                }
                for &(_, piece) in flagged_in_range(&fetched, copy, r.span.first, r.span.pieces) {
                    let p = piece - r.span.first;
                    let (lo, hi) = r.shadow.card_piece(&r.span, p);
                    if lo < hi && !seen.contains(&(copy, lo, hi)) {
                        let key = (r.shadow.id(), r.shadow.span().0 as usize + lo, hi - lo);
                        if fetch.as_ref().is_some_and(|f| f.had.holds(behind, key)) {
                            land::count(land::stat::HAD, 1);
                            land::count(land::stat::HAD_BYTES, (hi - lo) as u64);
                            if land::skip_on() {
                                continue;
                            }
                        }
                        if land::leave::on() && land::leave::leaves(key.1, key.2) {
                            continue;
                        }
                        if upcheck::on() {
                            upcheck::fetched(r.shadow.id(), lo);
                        }
                        seen.insert((copy, lo, hi));
                        let piece = r.span.first + p;
                        let (from, to) = r.shadow.card_hashed(piece);
                        match captured.get(&(copy, piece)) {
                            Some(&Some((bytes, after))) if from <= lo && hi <= to => {
                                taken.push((r.shadow.clone(), lo, hi, bytes + (lo - from), after));
                            }
                            _ => {
                                pieces.push((r.shadow.clone(), lo, hi, total));
                                total += (hi - lo) as u64;
                            }
                        }
                    }
                }
                crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
            }
        }
    }
    if land::on() {
        // In the order they are landed, each byte of a copy once.
        let keys: Vec<land::Piece> =
            pieces.iter().map(|(shadow, lo, hi, _)| (shadow.id(), shadow.span().0 as usize + lo, hi - lo)).collect();
        total = 0;
        pieces = land::ordered(&keys)
            .into_iter()
            .map(|(i, title, len)| {
                let shadow = &pieces[i].0;
                let lo = title - shadow.span().0 as usize;
                let at = total;
                total += len as u64;
                (shadow.clone(), lo, lo + len, at)
            })
            .collect();
    }
    land::spent(land::stat::GATHER, gathering);
    // Captured pieces go in first, with no fetch; what is fetched below is
    // what the card holds now, as new as any of them or newer.
    if !taken.is_empty() {
        self.land_captured(taken);
    }
    if fetch.is_none() {
        *fetch = self.make_relay_fetch();
    }
    // On the copy queue a later flight may be at a piece while it is
    // fetched: the pieces come down whole, to be hashed.
    let check = (torn::on() && fetch.as_ref().is_some_and(|f| f.queue.is_some()))
        .then(|| torn::Check::new(plans.iter().map(|p| p.0), differs.unwrap_or_default(), &mut pieces));
    if let Some(check) = &check {
        total = check.total;
    }
    #[cfg(feature = "diagnostics")]
    for (shadow, lo, hi, _) in &pieces {
        traffic::moved(traffic::FETCHED, shadow.span(), std::iter::once((*lo, *hi)));
    }
    // The sends these flights ran behind, all a fetch on the copy queue
    // is known to have run behind.
    let behind = plans.iter().map(|p| p.0.sent_as).max().unwrap_or(0);
    // With captures a later flight's pieces are merged as of its own
    // send (its `sent_as`), which may be older than a fetch's: notes
    // of sends after these flights' stay for those merges.
    let noted = |after: u64| if land_capture() { after.min(behind) } else { after };
    if let Some(f) = fetch.as_mut() {
        // The preceding fetch and its CPU readers finished on this same
        // relay thread before this call; none refers to the old mapping now.
        self.resize_fetch(&mut f.buffer, &mut f.buffer_large_at, total);
        #[cfg(test)]
        membench::RELAY_FETCH.store(f.buffer.as_ref().map_or(0, |b| b.2), Ordering::Relaxed);
    }
    if pieces.is_empty() {
        // Nothing to fetch: every send so far is older than the next
        // fetch, if that goes to the queue the sends went to.
        let after = match fetch.as_ref().is_some_and(|f| f.queue.is_some()) {
            true => behind,
            false => *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()),
        };
        crate::shadow::relay_fetched(noted(after));
        return;
    }
    let Some(f) = fetch.as_mut() else {
        fail(format_args!("no list, fence or event to fetch what shaders wrote to the card's memory (VICTORY_RELAY=1)"));
    };
    let Some((buffer, data, _)) = f.buffer.clone() else {
        if !crate::fetchmem::on() {
            fail(format_args!("no memory to fetch what shaders wrote to the card's memory ({total} bytes, VICTORY_RELAY=1)"));
        }
        // Not fatal: the pieces stay as they
        // were in title memory until a later fetch of them, and the sends
        // so far are older than that fetch, as when there is nothing to
        // fetch.
        crate::fetchmem::skipped("relay", total, pieces.len());
        let after = match f.queue.is_some() {
            true => behind,
            false => *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()),
        };
        crate::shadow::relay_fetched(noted(after));
        return;
    };
    f.sent += 1;
    let ((allocator, list), fence, event, sent) = (f.list.clone(), f.fence.clone(), f.event, f.sent);
    let copy_queue = f.queue.clone();
    let waiting = std::time::Instant::now();
    // The flights the fetch runs behind: those in the line by now have
    // been given to the queue. On the copy queue, those landed here.
    let ahead = match copy_queue {
        Some(_) => 0,
        None => line().target,
    };
    let wait_for_fetch = || {
        let waiting = fetch_fence_time.is_some().then(Instant::now);
        // SAFETY: this thread owns the event and armed it for this fetch.
        unsafe { WaitForSingleObject(event, INFINITE) };
        if let (Some(waiting), Some(elapsed)) = (waiting, fetch_fence_time) {
            *elapsed = waiting.elapsed();
        }
    };
    // SAFETY: the list's last run was waited for by this thread; live
    // buffers (the copies are held by the plans); the fence and the
    // event are this thread's.
    let ran = unsafe {
        (|| -> windows::core::Result<u64> {
            allocator.Reset()?;
            list.Reset(&allocator, None)?;
            for (shadow, lo, hi, at) in check.as_ref().map_or(&pieces, |c| &c.copies) {
                list.CopyBufferRegion(&buffer, *at, &shadow.buffer, *lo as u64, (*hi - *lo) as u64);
            }
            list.Close()?;
            let lists = [Some(list.cast::<ID3D12CommandList>()?)];
            let _fetching = crate::timeline::span("landing: fetching pieces");
            if let Some(queue) = &copy_queue {
                before_send(queue);
                queue.ExecuteCommandLists(&lists);
                queue.Signal(&fence, sent)?;
                meanwhile();
                fence.SetEventOnCompletion(sent, event)?;
                #[cfg(feature = "diagnostics")]
                let _card = crate::timeline::card_wait(None);
                wait_for_fetch();
                return Ok(behind);
            }
            // In the order of the queue: the sends of title bytes so
            // far are ahead of this fetch, every later one behind it.
            let order = QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner());
            before_send(&self.queue);
            self.queue.ExecuteCommandLists(&lists);
            let after = *order;
            drop(order);
            self.card_sent();
            self.queue.Signal(&fence, sent)?;
            meanwhile();
            fence.SetEventOnCompletion(sent, event)?;
            #[cfg(feature = "diagnostics")]
            let _card = crate::timeline::card_wait(None);
            wait_for_fetch();
            Ok(after)
        })()
    };
    let after = match ran {
        Ok(after) => after,
        Err(e) => fail(format_args!("what shaders wrote to the card's memory could not be fetched ({e}, VICTORY_RELAY=1)")),
    };
    let us = waiting.elapsed().as_micros() as u64;
    RELAY_STATS[3].fetch_add(us, Ordering::Relaxed);
    {
        use crate::shadow::CARD_STATS;
        CARD_STATS[3].fetch_add(pieces.len() as u64, Ordering::Relaxed);
        CARD_STATS[4].fetch_add(total, Ordering::Relaxed);
        CARD_STATS[5].fetch_add(1, Ordering::Relaxed);
        CARD_STATS[6].fetch_add(us, Ordering::Relaxed);
    }
    let merging = std::time::Instant::now();
    let _merging = crate::timeline::span("landing: merging fetched pieces");
    let mut written = 0;
    if land::on() {
        let titles: Vec<(usize, usize)> =
            pieces.iter().map(|(shadow, lo, hi, _)| (shadow.span().0 as usize + lo, hi - lo)).collect();
        let jobs = land::jobs(&titles);
        let put = std::sync::atomic::AtomicU64::new(0);
        let job_notes: Vec<Mutex<land::Notes>> = (0..jobs.len()).map(|_| Default::default()).collect();
        land::each(jobs.len(), &|j| {
            let working = std::time::Instant::now();
            if let Some(check) = &check {
                for i in jobs[j].clone() {
                    // SAFETY: as below.
                    unsafe { check.look(i, data) };
                }
            }
            let mut notes = land::Notes::default();
            for run in pieces[jobs[j].clone()].chunk_by(|a, b| std::sync::Arc::ptr_eq(&a.0, &b.0)) {
                let addressed: Vec<(usize, usize, usize)> =
                    run.iter().map(|(_, lo, hi, at)| (*lo, *hi, data + *at as usize)).collect();
                // SAFETY: the mapping of the fetched bytes, `total` of
                // them; the copy into it has run, and the next waits
                // for this call.
                put.fetch_add(unsafe { run[0].0.land_card(&addressed, after, &mut notes) }, Ordering::Relaxed);
            }
            *job_notes[j].lock().unwrap_or_else(|e| e.into_inner()) = notes;
            land::spent(land::stat::CARD_ALL, working);
        });
        let mut all_notes: Vec<land::Notes> =
            job_notes.into_iter().map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner())).collect();
        land::Notes::flush_all(&mut all_notes);
        land::count(land::stat::JOBS, jobs.len() as u64);
        written = put.into_inner();
    } else {
        let mut title = Vec::new();
        for (i, (shadow, lo, hi, at)) in pieces.iter().enumerate() {
            if let Some(check) = &check {
                // SAFETY: as below.
                unsafe { check.look(i, data) };
            }
            // SAFETY: the mapping of the fetched bytes, `total` of them;
            // the copy into it has run.
            let gpu = unsafe { std::slice::from_raw_parts((data + *at as usize) as *const u8, hi - lo) };
            let merged = shadow.card_merge_relay(*lo, gpu, after, &mut title);
            shadow.walls_merged(gpu.len(), merged);
            written += merged as u64;
        }
    }
    land::spent(land::stat::CARD, merging);
    COPY_BACK[1].fetch_add(written, Ordering::Relaxed);
    if let Some(f) = fetch.as_mut() {
        if let Some(check) = &check {
            check.done(&mut f.suspects);
        }
        f.had.fetched(
            ahead,
            pieces.iter().map(|(shadow, lo, hi, _)| (shadow.id(), shadow.span().0 as usize + lo, hi - lo)),
        );
    }
    // Sends up to `after` are of no use to any later merge.
    crate::shadow::relay_fetched(noted(after));
}

/// [`relay`], on the thread that lands flights: `items` are the first
/// things of the line, flights the card has run and what follows them.
/// What their shaders wrote goes into title memory (copies in the
/// card's memory first, then the others, each byte once whichever
/// flights declared it); then every flight's ranges are done with;
/// then, in the line's order, each flight's read-backs, its
/// bottom-of-pipe writes and the fence signals behind it. Title memory
/// is complete before the title is told anything.
pub(super) fn relay_land(&self, mut items: Vec<Late>, fetch: &mut Option<RelayFetch>) {
    let landing = std::time::Instant::now();
    let trace = relay_timing();
    let mut fetch_fence_time = Duration::ZERO;
    let item_count = items.len();
    let mut stage = crate::timeline::span("landing: what is to be looked through");
    {
        let mut flights: Vec<&mut Flight> = items
            .iter_mut()
            .filter_map(|l| match l {
                Late::Run(flight) => Some(flight),
                _ => None,
            })
            .collect();
        if !flights.is_empty() {
            // SAFETY: a plain query.
            if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                let runs: Vec<&HostList> = flights.iter().flat_map(|f| f.order.iter().map(|&i| f.lists[i].host())).collect();
                fail(format_args!(
                    "host GPU device removed after {} submissions sent ahead (VICTORY_RELAY=1) of {} lists{}{}",
                    flights.len(),
                    runs.len(),
                    self.removal_data(&runs),
                    last_notes(&runs)
                ));
            }
            // relay_worker only hands over flights whose host fences
            // completed. Copy-back uses buffers owned by the flight;
            // its dynamic descriptor slots can already be reused.
            for flight in &mut flights {
                for detached in &mut flight.lists {
                    detached.release_landed_slots();
                }
            }
            let plans: Vec<(&CardPlan, u64)> = flights.iter().filter_map(|f| Some((f.card.as_ref()?, f.fence))).collect();
            // (Each byte once: the ranges are joined.)
            let mut back: Vec<Declared> = Vec::new();
            for flight in &flights {
                for (shadow, ranges) in flight.back.iter().filter(|(shadow, _)| !shadow.carded()) {
                    match back.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
                        Some((_, all)) => all.extend_from_slice(ranges),
                        None => back.push((shadow.clone(), ranges.clone())),
                    }
                }
            }
            let mut hand_back = relay_hand_back(&back);
            stage.next("landing: copies in the card's memory");
            self.relay_card_back(
                &plans,
                fetch,
                &mut || {
                    if crate::land::on() {
                        let _looking = crate::timeline::span("landing: looking through copies, beside the fetch");
                        hand_back.look(crate::land::stat::SCAN_BESIDE);
                    }
                },
                trace.then_some(&mut fetch_fence_time),
            );
            stage.next("landing: copies in the PC's memory");
            hand_back.merge();
            stage.next("landing: ranges done with");
            let finishing = std::time::Instant::now();
            // Only now, and flight by flight: a range another flight
            // in the air declared too stays closed to refreshes.
            for flight in &flights {
                for (shadow, ranges) in &flight.back {
                    shadow.copy_back_done(ranges);
                }
            }
            crate::land::spent(crate::land::stat::DONE, finishing);
            COPY_BACK[0].fetch_add(landing.elapsed().as_micros() as u64, Ordering::Relaxed);
            RELAY_STATS[0].fetch_add(1, Ordering::Relaxed);
            RELAY_STATS[1].fetch_add(flights.len() as u64, Ordering::Relaxed);
        }
    }
    // In the order given: what tells the title the card is done.
    stage.next("landing: read-backs, telling the title");
    let mut last = 0;
    let mut landed = Vec::new();
    let mut telling = std::time::Instant::now();
    let copy_back_time = trace.then(|| telling.duration_since(landing));
    for item in items {
        telling = match item {
            Late::Run(mut flight) => {
                last = flight.number;
                for &i in &flight.order {
                    read_backs(flight.lists[i].host());
                }
                if let Some(card) = flight.card {
                    self.card_done(card);
                }
                if let Some(own) = flight.own {
                    own.landed();
                }
                for detached in &mut flight.lists {
                    detached.release_tables();
                    detached.release_scratch();
                    detached.host().recycle_read_backs();
                }
                landed.push((flight.lists, flight.order));
                crate::land::spent(crate::land::stat::READ_BACKS, telling)
            }
            Late::Write(at, what, bytes) => {
                what.write(at as *mut u8, bytes);
                crate::land::spent(crate::land::stat::TOLD, telling)
            }
            Late::Signal(fence, value) => {
                crate::fence::set(fence.as_this(), value);
                crate::land::spent(crate::land::stat::TOLD, telling)
            }
        };
    }
    let retire_started = trace.then(Instant::now);
    if last > 0 {
        FINISHED.store(last, Ordering::Release);
        uav_pool::drain_retired_uavs(last);
    }
    let retire_time = retire_started.map(|start| start.elapsed());
    stage.next("landing: the rest");
    self.log_messages();
    crate::land::spent(crate::land::stat::REST, telling);
    RELAY_STATS[4].fetch_add(landing.elapsed().as_micros() as u64, Ordering::Relaxed);
    let line_started = trace.then(Instant::now);
    {
        let mut line = line();
        let Line {
            line: items,
            written,
            narrow,
            lists,
            settling,
            poke,
            landed: kept,
            in_hand,
            landing,
            landed_items,
            taking,
            ..
        } = &mut *line;
        kept.extend(landed);
        *landed_items += std::mem::take(taking);
        in_hand.clear();
        landing.clear();
        // What is still in the air, from the flights that are.
        written.clear();
        narrow.clear();
        *lists = 0;
        let mut ranges = Vec::new();
        let mut narrowed = Vec::new();
        for item in items.iter() {
            if let Late::Run(flight) = item {
                *lists += flight.order.len().max(1);
                ranges.extend(flight.back.iter().flat_map(|(_, r)| r.iter().copied()));
                ranges.extend(flight.texture_back_ranges.iter().copied());
                if lazy::narrow() {
                    narrowed.extend(flight.texture_back_ranges.iter().copied());
                    for (shadow, r) in &flight.back {
                        if lazy::on(shadow) {
                            for &(from, to) in r {
                                lazy::hot_within(shadow, from, to, &mut narrowed);
                            }
                        } else {
                            narrowed.extend(r.iter().copied());
                        }
                    }
                }
            }
        }
        join_ranges(written, ranges);
        join_ranges(narrow, narrowed);
        *settling = false;
        // The landed lists are reset, and what queues hold looked at,
        // by the helper thread (they take locks a waiter may hold).
        *poke = true;
    }
    LINE_MOVED.notify_all();
    LINE_LANDED.notify_all();
    if let (Some(copy_back_time), Some(retire_time), Some(line_started)) =
        (copy_back_time, retire_time, line_started)
    {
        let finished = Instant::now();
        let total = finished.duration_since(landing);
        if total >= Duration::from_millis(5) {
            tracing::info!(
                items = item_count,
                last_flight = last,
                total_us = total.as_micros() as u64,
                copy_back_cpu_us = copy_back_time.saturating_sub(fetch_fence_time).as_micros() as u64,
                fetch_fence_us = fetch_fence_time.as_micros() as u64,
                publish_us = total.saturating_sub(copy_back_time).as_micros() as u64,
                retire_us = retire_time.as_micros() as u64,
                line_update_us = finished.duration_since(line_started).as_micros() as u64,
                "slow relay landing"
            );
        }
    }
}

/// After a submission ran, for copies in the card's memory: the pieces
/// of the declared ranges that the compare found differing (all of a
/// range it did not compare) are fetched, with one more wait for the
/// card, and what shaders wrote in them goes into title memory.
/// `submitted` is the last value signalled on the fence. `seen` holds
/// the pieces fetched already since the card was last waited for
/// (several submissions settled together name the same ones).
pub(super) fn card_back(
    &self,
    plan: &CardPlan,
    submitted: &mut u64,
    seen: &mut std::collections::HashSet<(usize, usize, usize)>,
) {
    if plan.ranges.is_empty() {
        return;
    }
    let Some(shared) = CARD_SHARED.get() else {
        return;
    };
    let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(work) = work.as_mut() else {
        return;
    };
    // SAFETY: the mapping of the results, which the compare (it has
    // run) wrote.
    let differs = unsafe { std::slice::from_raw_parts(shared.differs.1 as *const u32, (shared.differs.2 / 4) as usize) };
    // The pieces to fetch: the range, the offsets in its copy, and
    // where the bytes come down.
    let mut pieces: Vec<(usize, usize, usize, u64)> = Vec::new();
    let mut total = 0u64;
    plan.picked_found(differs);
    plan.lazy_found(differs);
    plan.check_gpu_ro(differs);
    for (i, r) in plan.ranges.iter().enumerate().filter(|(_, r)| !r.picked) {
        for p in 0..r.span.pieces {
            if r.compared && !torn::flagged(differs[(r.at + p) as usize]) {
                continue;
            }
            let (lo, hi) = r.shadow.card_piece(&r.span, p);
            if lo < hi && seen.insert((std::sync::Arc::as_ptr(&r.shadow) as usize, lo, hi)) {
                pieces.push((i, lo, hi, total));
                total += (hi - lo) as u64;
            }
        }
        crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
    }
    let mut written = vec![0usize; plan.ranges.len()];
    // Serialized by CARD_WORK and the submission lock; the previous copy
    // fence and CPU merge were waited for before returning.
    self.resize_fetch(&mut work.fetched, &mut work.fetched_large_at, total);
    if !pieces.is_empty() {
        let Some((fetched, data, _)) = &work.fetched else {
            if !crate::fetchmem::on() {
                fail(format_args!("no memory to fetch what shaders wrote to the card's memory ({total} bytes)"));
            }
            // Not fatal: nothing is merged, and
            // the pieces stay as they were in title memory until a later
            // fetch of them.
            crate::fetchmem::skipped("card back", total, pieces.len());
            return;
        };
        let waiting = std::time::Instant::now();
        let (allocator, list) = &work.fetch;
        // SAFETY: the list's last run was waited for; live buffers; the
        // fence and event are ours, under the submission lock.
        let ran = unsafe {
            (|| -> windows::core::Result<()> {
                allocator.Reset()?;
                list.Reset(allocator, None)?;
                for &(i, lo, hi, at) in &pieces {
                    list.CopyBufferRegion(fetched, at, &plan.ranges[i].shadow.buffer, lo as u64, (hi - lo) as u64);
                }
                list.Close()?;
                before_send(&self.queue);
                self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
                self.card_sent();
                *submitted += 1;
                self.queue.Signal(&self.fence, *submitted)?;
                self.fence.SetEventOnCompletion(*submitted, self.event)?;
                let was_working = working(false);
                WaitForSingleObject(self.event, INFINITE);
                stood(waiting);
                working(was_working);
                Ok(())
            })()
        };
        if let Err(e) = ran {
            fail(format_args!("what shaders wrote to the card's memory could not be fetched ({e})"));
        }
        {
            use crate::shadow::CARD_STATS;
            CARD_STATS[3].fetch_add(pieces.len() as u64, Ordering::Relaxed);
            CARD_STATS[4].fetch_add(total, Ordering::Relaxed);
            CARD_STATS[5].fetch_add(1, Ordering::Relaxed);
            CARD_STATS[6].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        if wide_merge() && pieces.len() >= 8 {
            // The pieces are apart from one another (each its own bytes
            // of its copy and of title memory): several at a time.
            let fetched = *data;
            let counts: std::sync::Arc<Vec<std::sync::atomic::AtomicUsize>> =
                std::sync::Arc::new((0..plan.ranges.len()).map(|_| std::sync::atomic::AtomicUsize::new(0)).collect());
            let each = pieces.len().div_ceil(8);
            let jobs: Vec<Box<dyn FnOnce() + Send>> = pieces
                .chunks(each)
                .map(|chunk| {
                    let chunk: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, u64)> =
                        chunk.iter().map(|&(i, lo, hi, at)| (plan.ranges[i].shadow.clone(), i, lo, hi, at)).collect();
                    let counts = counts.clone();
                    Box::new(move || {
                        let mut title = Vec::new();
                        for (shadow, i, lo, hi, at) in chunk {
                            // SAFETY: the mapping of the fetched bytes;
                            // the copy into it has run, and the caller
                            // waits for this job.
                            let gpu = unsafe { std::slice::from_raw_parts((fetched + at as usize) as *const u8, hi - lo) };
                            let merged = shadow.card_merge(lo, gpu, &mut title);
                            shadow.walls_merged(gpu.len(), merged);
                            counts[i].fetch_add(merged, Ordering::Relaxed);
                        }
                    }) as Box<dyn FnOnce() + Send>
                })
                .collect();
            crate::shadow::wide_run(jobs);
            for (written, count) in written.iter_mut().zip(counts.iter()) {
                *written += count.load(Ordering::Relaxed);
            }
        } else {
            let mut title = Vec::new();
            for &(i, lo, hi, at) in &pieces {
                // SAFETY: the mapping of the fetched bytes, `total` of
                // them; the copy into it has run.
                let gpu = unsafe { std::slice::from_raw_parts((*data + at as usize) as *const u8, hi - lo) };
                let merged = plan.ranges[i].shadow.card_merge(lo, gpu, &mut title);
                plan.ranges[i].shadow.walls_merged(gpu.len(), merged);
                written[i] += merged;
            }
        }
    }
    for (r, written) in plan.ranges.iter().zip(written) {
        COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
        let (from, to) = r.declared;
        #[cfg(feature = "diagnostics")]
        crate::copystat::compared(from, to - from, written);
        let _ = (from, to);
    }
}
}
