use super::super::*;

impl Host {
/// With [`relay_copy`]: the card's copy queue and the list that goes to
/// it, for the fetches of [`Host::relay_card_back`]; `None` if they could
/// not be made (said once), and the fetches go to the drawing queue.
/// Made once, by whoever asks first: the thread that lands flights at
/// its first fetch, as before, or [`split_send`] before anything is
/// published, which must know that the fetches will not be on the
/// drawing queue. Only the thread that lands flights uses the list.
pub(crate) fn relay_copying(&self) -> Option<&(Prelude, ID3D12CommandQueue)> {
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
pub(crate) fn make_relay_fetch(&self) -> Option<RelayFetch> {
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
pub(crate) fn resize_fetch(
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
pub(crate) fn land_captured(&self, taken: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, u64)>) {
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
pub(crate) fn relay_card_back(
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
pub(crate) fn relay_land(&self, mut items: Vec<Late>, fetch: &mut Option<RelayFetch>) {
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
}
