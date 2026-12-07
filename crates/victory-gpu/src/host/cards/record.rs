use super::super::*;

impl Host {
pub(crate) fn make_card_work(&self) -> windows::core::Result<(CardShared, CardWork)> {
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
pub(crate) fn card_before(&self, declared: &[Declared], picked: &crate::picked::Ranges, flown: bool) -> Option<CardPlan> {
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
pub(crate) fn card_take(&self, declared: &[Declared], picked: &crate::picked::Ranges, order: Option<&mut u64>) -> Option<CardTake<'static>> {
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

pub(crate) fn card_take_prepared<'a>(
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
pub(crate) fn card_record(&self, take: CardTake<'_>, order: Option<std::sync::MutexGuard<'_, u64>>, flown: bool) -> Option<CardPlan> {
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
pub(crate) unsafe fn snapshot_private_ranges(&self, list: &ID3D12GraphicsCommandList, destination: &ID3D12Resource,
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
}
