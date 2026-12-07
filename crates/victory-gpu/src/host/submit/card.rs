use super::*;

impl Host {
/// [`Host::execute`], or with `late` the first half of
/// [`Host::execute_late`]: the lists are prepared and sent, and what is
/// to be done once they have run comes back with the submission lock
/// still held.
///
/// `parts`: the lists of `runs` at which another part begins
/// ([`joins`]): those go to the queue in calls of their own, one after the
/// other, as they would have.
///
/// `publish` ([`split_send`], with `late`): the submission is prepared and
/// published, and the thread that sends submissions sends it
/// (`Sent::handoff`); else it is sent here, after every one published.
pub(crate) fn submit<'a>(
    &'a self,
    runs: &[&HostList],
    parts: &[usize],
    late: bool,
    publish: bool,
) -> Option<(std::sync::MutexGuard<'a, u64>, Sent)> {
    // With `VICTORY_COMING_AT_SUBMIT=1`, what the heap pass beside the
    // recording finds is waited for here, ahead of the submission lock,
    // and not at the list's close, where a recording thread waited for
    // it with the title's Close call held. Nothing reads a list's
    // refreshes before this (`joinable` and `will_meet` pass them over),
    // and its descriptors are only read once it runs.
    if coming_at_submit() {
        for list in runs {
            list.take_coming();
        }
    }
    let called = std::time::Instant::now();
    #[cfg(feature = "diagnostics")]
    crate::copystat::submission_begins();
    // One submission at a time from preparation to copy-back: snapshots
    // and the ranges shaders write are per host copy, not per submission.
    let mut stage = crate::timeline::span("submit: the submission lock");
    let mut sub_timing = (late && submission_timing()).then(|| SubmissionTiming::new(called, runs.len(), parts.len() + 1));
    let mut next = |name| {
        stage.next(name);
        if let Some(timing) = &mut sub_timing {
            timing.next(name);
        }
    };
    let mut submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
    // What goes to the queue from here goes behind what was published
    // (with `VICTORY_SUBMIT_SPLIT` unset nothing ever is, and this
    // returns at once).
    if !publish {
        wait_sent();
    }
    next("submit: upscaling bookkeeping");
    // Upscalings these lists recorded, in submission order: the next
    // present tags the latest (frame generation).
    for run in runs {
        let id = run.take_upscale();
        if crate::streamline::fsr::ml_active() {
            let camera = std::mem::take(&mut run.deferred().framegen_camera);
            crate::streamline::submitted(id, Some(camera));
        } else if id != 0 {
            crate::streamline::submitted(id, None);
        }
        let id = run.take_hudless();
        if id != 0 {
            crate::streamline::hudless_submitted(id);
        }
    }
    let was_working = working(true);
    submitting(1, runs.len());
    // The round of the heaps' records asked for when the title submitted
    // these lists, if that is known (`crate::heap_marks`, 0: not).
    let heaps_mark = if late { crate::heap_marks::needed() } else { 0 };
    // Else with [`heap_sync_first`]: the heaps' records begun now, beside
    // the planning of steps done on the card and the look at flights.
    let first_heaps = (late && heaps_mark == 0 && heap_sync_first()).then(crate::descriptor::begin_sync_heaps);
    let ahead = Split::begin();
    SPLIT[11].fetch_add(called.elapsed().as_nanos() as u64, Ordering::Relaxed);
    let mut batch = Batch::reused();
    // `VICTORY_ASK_FIRST`: the submission's one asking begun now, on a
    // thread of its own, beside the planning and the look at flights
    // below; it is waited for where it was made before.
    let asked_first = (late && crate::watch::first() && !upcheck::on()).then(|| {
        batch.copy_spans(runs);
        let Batch { spans, ranges, .. } = &mut batch;
        ranges.clear();
        ranges.extend(spans.iter().filter(|s| s.0.asked_ahead()).map(|s| (s.1, s.2)));
        let first_ranges = ranges.clone();
        SPLIT[8].fetch_add(ahead.so_far(), Ordering::Relaxed);
        let first = crate::watch::ask_first(first_ranges);
        ahead.part(0);
        first
    });
    // Whether flights were settled for the sweep meanwhile.
    let mut settled_for_sweep = false;
    next("submit: steps given to the card");
    // Flights in the air ([`late`]): a submission that is waited for
    // settles them first, one sent ahead only if preparing it reads
    // what they write.
    // Or the reads are done on the card, behind the flights.
    let mut own = if late { self.card_steps(runs, publish && off_line()) } else { None };
    ahead.part(12);
    next("submit: waiting for flights it reads from");
    let mut waited_for_flights = false;
    // Fills left to [`beside`].
    let mut put_beside: Vec<(usize, usize)> = Vec::new();
    if !late {
        self.settle(&mut submitted, WHY_SYNC);
    } else if own.is_none()
        && let Some(why) = late_blocked(runs)
    {
        waited_for_flights = true;
        #[cfg(feature = "diagnostics")]
        let seen = if fill_wait::on() { fill_wait::before(&line().written.clone(), runs) } else { Vec::new() };
        if relay_exact()
            && why == WHY_READ
            && let Some(steps) = beside::steps(&self.device, runs)
        {
            put_beside = steps;
        } else if relay_exact() && why == WHY_READ {
            // Only until the flights that may write what is read have
            // landed: their copy-back's end, not the card's other work.
            relay_wait(why, |line| {
                blocked_by(line.blocking(), runs, false).is_none() && !card_steps::copied_read(&card_steps::copies(line), runs)
            });
        } else {
            self.settle(&mut submitted, why);
        }
        #[cfg(feature = "diagnostics")]
        fill_wait::after(seen);
        card_steps::waited(true);
    } else if own.is_none() {
        card_steps::waited(false);
    }
    ahead.part(13);
    // Descriptors the title copied into placed heaps directly, before
    // command lists that index those slots are submitted. (Begun first:
    // again after a wait for flights, whose landings wrote title memory,
    // as the round began here saw them; the first is not waited for.)
    // With a mark (`crate::heap_marks`): that round, unless the
    // submission waited for flights, whose landings came after it.
    let heaps_synced = match first_heaps {
        Some(first) if !waited_for_flights => {
            HEAP_SYNC_FIRST[0].fetch_add(1, Ordering::Relaxed);
            first
        }
        first => {
            if let Some(first) = first {
                HEAP_SYNC_FIRST[1].fetch_add(1, Ordering::Relaxed);
                std::mem::forget(first);
            }
            if heaps_mark != 0 && !waited_for_flights {
                crate::descriptor::begin_sync_heaps_after(heaps_mark)
            } else {
                crate::descriptor::begin_sync_heaps()
            }
        }
    };
    // That list runs first, and is one of the submission's from here on.
    let with: Vec<&HostList>;
    let runs = match &own {
        Some(own) => {
            with = std::iter::once(own.list()).chain(runs.iter().copied()).collect();
            &with[..]
        }
        None => runs,
    };
    let parts: Vec<usize> = parts.iter().map(|&n| n + usize::from(own.is_some())).collect();
    // The plan for two queues: the textures' states before the preludes
    // move them.
    let probe = two_queues::on().then(|| two_queues::probe(runs));
    next("submit: the sweep");
    let behind = late && flying();
    // Before this submission counts as started: what the sweep lets go
    // of is named by no list, and nothing runs now (behind flights the
    // sweep waits for a submission that finds none in the air: there is
    // one at every present).
    static SWEPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if !behind {
        if upcheck::on() {
            upcheck::at_rest(self);
        }
        sweep();
        SWEPT.store(now_ms(), Ordering::Relaxed);
    } else if late_free_present()
        && now_ms() > SWEPT.load(Ordering::Relaxed) + self.sweep_every_ms()
        && sweep_ahead()
        && !upcheck::on()
    {
        sweep();
        SWEPT.store(now_ms(), Ordering::Relaxed);
    } else if late_free_present() && now_ms() > SWEPT.load(Ordering::Relaxed) + self.sweep_every_ms() {
        // With the present sent ahead nothing else brings a moment
        // with nothing in the air: one is made for the sweep.
        self.settle(&mut submitted, WHY_SYNC);
        settled_for_sweep = true;
        if upcheck::on() {
            upcheck::at_rest(self);
        }
        sweep();
        SWEPT.store(now_ms(), Ordering::Relaxed);
    }
    let behind = late && flying();
    next("submit: gathering what to ask about");
    // The helpers awake from here to the end (`VICTORY_PASSES_HOT`,
    // `crate::shadow::passes_hot_us`): this submission's passes find
    // them so, the waking overlapping the asking below.
    let _hot = crate::shadow::hot();
    let this_submission = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
    #[cfg(feature = "diagnostics")]
    if crate::capture::dlss::track_submissions() || crate::capture::material::pending() {
        let queue = self.queue.as_raw() as usize;
        let selected_cbv_slots = own.as_ref().map(|plan| plan.selected_cbv_slots.as_slice()).unwrap_or_default();
        for (list, run) in runs.iter().enumerate() {
            let order = crate::capture::dlss::Submission { number: this_submission, list, queue };
            let mut deferred = run.deferred();
            for material in &mut deferred.material_probes {
                material.submitted(order);
            }
            for pair in &mut deferred.dlss_capture {
                pair.submitted(order);
            }
            for sample in &mut deferred.gbuffer_capture {
                sample.submitted(order);
            }
            if let Some(sample) = &mut deferred.gbuffer_depth {
                sample.submitted(order);
            }
            if let Some(sample) = &mut deferred.gbuffer_pre_resolve {
                sample.submitted(order);
            }
            if deferred.gbuffer_native_mesh_calls == 3 && deferred.gbuffer_third_draw.is_some() {
                let mark = crate::capture::dlss::early_rt1_mark(&deferred.gbuffer_cbv);
                if let Some(sample) = &mut deferred.gbuffer_third_draw {
                    sample.submitted(order, mark);
                }
            }
            for sample in &deferred.gbuffer_cbv {
                sample.submitted(order);
                sample.selected_slots(order, std::ptr::from_ref(*run) as usize, selected_cbv_slots);
            }
        }
    }
    // The ranges shaders write are counted for it (with the relay).
    crate::shadow::preparing(this_submission);
    let started = std::time::Instant::now();
    ahead.part(14);
    #[cfg(feature = "diagnostics")]
    let lock = (started - called).as_micros() as u64;
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::Submissions, 1);
    let mut lists: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(2 * runs.len());
    // Where each run's lists start in `lists`.
    let mut firsts = Vec::with_capacity(runs.len());
    let split = Split::begin();
    // The time a settle of flights takes inside this preparing: the
    // wait for the card and the copy-back have their own places on the
    // frame line (run 92 showed them twice, "preparing" 250 ms for 135).
    let mut settled = std::time::Duration::ZERO;
    // One write-watch asking for everything the submission refreshes
    // (`VICTORY_ASK_ONCE`): per copy, the span of its refreshed ranges.
    let ask_once = crate::watch::once();
    if ask_once {
        if asked_first.is_none() || own.is_some() {
            batch.copy_spans(runs);
            let Batch { spans, ranges, .. } = &mut batch;
            ranges.clear();
            ranges.extend(spans.iter().filter(|s| s.0.asked_ahead()).map(|s| (s.1, s.2)));
        }
        SPLIT[8].fetch_add(split.so_far(), Ordering::Relaxed);
        next("submit: asking the write watch");
        match asked_first {
            // Begun beside the first steps: waited for here. Made again,
            // whole, if flights were waited for or settled since (what
            // they landed is title memory written); else only what it
            // does not hold is asked: the ranges of the list of steps
            // done on the card, which was made after it.
            Some(first) => {
                first.wait();
                ASKED_FIRST[0].fetch_add(1, Ordering::Relaxed);
                if waited_for_flights || settled_for_sweep {
                    ASKED_FIRST[1].fetch_add(1, Ordering::Relaxed);
                    crate::watch::ask_once(&batch.ranges);
                } else if own.is_some() && crate::watch::ask_more(&batch.ranges) {
                    ASKED_FIRST[2].fetch_add(1, Ordering::Relaxed);
                }
            }
            None => crate::watch::ask_once(&batch.ranges),
        }
        split.part(0);
    }
    {
        let _zone = victory_trace::tracy_zone!("Synchronize title writes");
        if ask_once {
            next("submit: title bytes under flights' writes");
            // Behind flights: the title wrote memory that a flight's shaders
            // may write too, and this submission refreshes it. The flights
            // are settled, and the asking made again: the copy-back wrote
            // title memory, which other copies of it must see.
            if upcheck::on() {
                upcheck::order(runs);
                if behind {
                    upcheck::reads(runs);
                }
            }
            let stale = if behind { batch.stale_under_flights() } else { Vec::new() };
            if !stale.is_empty() {
                let settling = std::time::Instant::now();
                self.settle_stale(&mut submitted, runs, stale, &batch.ranges);
                settled += settling.elapsed();
            }
        } else if behind && !stale_under_flights(runs).is_empty() {
            let settling = std::time::Instant::now();
            self.settle(&mut submitted, WHY_STALE);
            settled += settling.elapsed();
        }
    }
    split.part(1);
    #[cfg(feature = "tracy")]
    let list_zone = victory_trace::tracy_zone!("Process D3D12 command lists");
    // What flights in the air may write.
    let air = line().written.clone();
    next("submit: refreshes ahead of writes");
    if refresh_front() {
        batch.refresh_front(runs, &parts);
    } else if ahead_of_writes() {
        batch.refresh_ahead(runs, |list, i| own.as_ref().is_some_and(|own| own.takes(list, i)));
    }
    next("submit: the lists' steps");
    batch.forwards = place::forwards(&air, runs);
    let mut pending_preludes: Vec<(usize, PreludeJob)> = Vec::new();
    for (run_idx, list) in runs.iter().enumerate() {
        let prelude_uploads = list.has_prelude_uploads.load(Ordering::Relaxed);
        if prelude_uploads {
            batch.flush_copy();
        }
        list.run_deferred(&mut batch, &air, run_idx, |i| {
            own.as_ref().is_some_and(|own| own.takes(list, i)) || beside::has(&put_beside, list, i)
        });
        if prelude_uploads {
            batch.flush_copy();
        }
        // (None unless `VICTORY_PRELUDE_UPLOADS=1`.)
        let uploads = list.prelude_uploads(&mut batch);
        if let Some(plan) = list.prepare_prelude(uploads, this_submission) {
            pending_preludes.push((run_idx, PreludeJob { list: *list, plan }));
        }
    }
    let recorded = record_preludes(&pending_preludes);
    let mut recorded_iter = pending_preludes.into_iter().zip(recorded).peekable();
    for (run_idx, list) in runs.iter().enumerate() {
        firsts.push(lists.len());
        if let Some((_, prelude)) = recorded_iter.next_if(|((idx, _), _)| *idx == run_idx)
            && let Some(prelude) = prelude
        {
            lists.push(Some(prelude));
        }
        lists.push(list.list.cast().ok());
    }
    batch.fill();
    next("submit: the last refreshes");
    batch.flush();
    crate::watch::ask_once_end();
    split.part(2);
    #[cfg(feature = "tracy")]
    drop(list_zone);
    next("submit: snapshots");
    // The snapshots of the ranges shaders may write, if they were left
    // for now (`crate::shadow::wide_back`): the refreshes are done, the
    // lists have not gone to the card.
    // (With `VICTORY_SNAP_BESIDE=1` on the kept threads, while this one
    // goes on to the copies in the card's memory.)
    #[cfg(feature = "diagnostics")]
    let snapshots = std::time::Instant::now();
    let mut snapping = None;
    if snap_beside() {
        snapping = Some(crate::shadow::snapshots_beside());
    } else {
        crate::shadow::take_snapshots();
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::SnapshotUs, snapshots.elapsed().as_micros() as u64);
    // Waits for the snapshots; its time is counted with theirs.
    let snapped = |snapping: &mut Option<crate::shadow::Beside>| {
        if let Some(snapping) = snapping.take() {
            #[cfg(feature = "diagnostics")]
            let waiting = std::time::Instant::now();
            snapping.join();
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::SnapshotUs, waiting.elapsed().as_micros() as u64);
        }
    };
    split.part(3);
    next("submit: copies in the card's memory");
    // Copies in the card's memory: what changed on their CPU side goes
    // up ahead of the lists, and a compare of what the shaders may
    // write follows them in the same submission.
    let flown = late && relay();
    // (Published: the thread that sends it waits, for the flights it sent.)
    if flown && !publish && self.card_results_low() {
        snapped(&mut snapping);
        let settling = std::time::Instant::now();
        self.settle(&mut submitted, WHY_MOST);
        settled += settling.elapsed();
    }
    // What shaders may write through views they pick: last, so that no
    // refresh of this submission leaves it alone.
    let picked = crate::picked::declare(runs);
    for (shadow, at, len) in &picked.written {
        shadow.writing(*at, *len);
    }
    let declared = batch.take_declared();
    // Published: what goes up is taken here, before the next
    // submission's steps and refreshes write the CPU sides ([`send`]);
    // the list that sends it is recorded by the thread that sends.
    let (card, take) = if publish {
        (None, self.card_take(&declared, &picked, Some(&mut *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()))))
    } else {
        (self.card_before(&declared, &picked, flown), None)
    };
    // (Before anything writes the copies again.)
    snapped(&mut snapping);
    // `VICTORY_SEND_BESIDE=1` copies `Shadow::data` asynchronously in `card_take`;
    // join it before `placed_copy` or the next submission mutates those CPU sides.
    if let Some(own) = take.as_ref().and_then(|t| t.own.as_ref()) {
        own.copied();
    }
    if let Some(probe) = probe {
        let finished = FINISHED.load(Ordering::Acquire);
        let carded = card.is_some() || take.is_some();
        two_queues::place(probe, this_submission, carded, own.is_some(), runs.len(), finished);
    }
    // The sends are taken: from here on the references hold what the
    // copies in the lists put.
    for (shadow, at, bytes) in batch.placed.drain(..) {
        shadow.placed_copy(at, &bytes);
    }
    if let Some(check) = card.as_ref().and_then(|c| c.check.clone()) {
        lists.push(Some(check));
    }
    split.part(4);
    if publish {
        // Its fence value now, under the lock: what is sent later, by
        // any thread, signals a higher one.
        *submitted += 1;
        let back = crate::picked::with(declared, &picked.written);
        let mut texture_back_ranges = Vec::new();
        for list in runs {
            texture_back_ranges.extend(list.deferred().texture_backs.iter().map(crate::texback::Back::range));
        }
        let writes = runs.iter().flat_map(|l| l.deferred().writes.clone()).collect();
        SUBMISSION_US[0].fetch_add(started.elapsed().saturating_sub(settled).as_micros() as u64, Ordering::Relaxed);
        submitting(0, 0);
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_ends(lock);
        let handoff = Handoff {
            number: this_submission,
            fence: *submitted,
            lists,
            mappings: crate::tilepool::take_mappings(),
            firsts,
            parts,
            take,
            flown,
            heaps: heaps_synced,
            slots: own.as_mut().and_then(card_steps::Taken::slots),
        };
        let sent = Sent {
            number: this_submission,
            card: None,
            back,
            own,
            texture_back_ranges,
            writes,
            handoff: Some(Box::new(handoff)),
        };
        batch.give_back();
        working(was_working);
        return Some((submitted, sent));
    }
    next("submit: waiting for the heaps' records");
    let heaps_began = std::time::Instant::now();
    drop(heaps_synced);
    if crate::heap_marks::on() {
        crate::heap_marks::heaps_waited(heaps_began.elapsed().as_nanos() as u64);
    }
    // The slots that waited for a texture's host copy, before the
    // lists that may read them run.
    crate::descriptor::make_waiting();
    if let Some(mappings) = crate::tilepool::take_mappings() {
        crate::tilepool::apply(&self.queue, mappings);
    }
    split.part(15);
    let prepared = std::time::Instant::now();
    next("submit: sending");
    // When it runs on the card, for the timeline.
    #[cfg(feature = "diagnostics")]
    let stamp = stamps::take();
    #[cfg(feature = "diagnostics")]
    if let Some((ahead, behind)) = stamp.and_then(stamps::lists) {
        lists.insert(0, Some(ahead));
        lists.push(Some(behind));
        firsts.iter_mut().for_each(|first| *first += 1);
    }
    #[cfg(feature = "diagnostics")]
    let sending = crate::timeline::ticks();
    if late {
        *submitted += 1;
        #[cfg(feature = "diagnostics")]
        if let Some([front, behind]) = self.span_lists(*submitted) {
            lists.insert(0, Some(front));
            lists.push(Some(behind));
            firsts.iter_mut().for_each(|first| *first += 1);
        }
        let cuts: Vec<usize> = parts.iter().filter_map(|&n| firsts.get(n).copied()).collect();
        // Fills on learned pages, done when the card gets here
        // ([`card_steps::put_off`]).
        if let Some(fills) = own.as_ref().map(|own| own.put_off()).filter(|fills| !fills.is_empty())
            && let Some((fence, value)) = card_steps::put_off::send(&self.device, &self.fence, *submitted - 1, fills)
        {
            // SAFETY: a live fence its thread always signals.
            let _ = unsafe { self.queue.Wait(&fence, value) };
        }
        if !put_beside.is_empty() {
            beside::send(&self.device, &self.queue, runs, &put_beside);
        }
        // SAFETY: closed lists; the fence is ours.
        let signalled = unsafe {
            let mut from = 0;
            for to in cuts.into_iter().chain([lists.len()]) {
                before_send(&self.queue);
                self.queue.ExecuteCommandLists(&lists[from..to]);
                from = to;
            }
            self.queue.Signal(&self.fence, *submitted)
        };
        awake::sent(&self.device);
        #[cfg(feature = "diagnostics")]
        crate::timeline::sent(sending, *submitted, stamp, two_queues::title_kind() == Some(two_queues::COMPUTE));
        self.card_sent();
        next("submit: noting what is in the air");
        if let Err(e) = signalled {
            fail(format_args!("a submission sent ahead could not be followed by a signal ({e})"));
        }
        split.part(5);
        let back = crate::picked::with(declared, &picked.written);
        let mut texture_back_ranges = Vec::new();
        for list in runs {
            texture_back_ranges.extend(list.deferred().texture_backs.iter().map(crate::texback::Back::range));
        }
        let writes = runs.iter().flat_map(|l| l.deferred().writes.clone()).collect();
        SUBMISSION_US[0].fetch_add((prepared - started).saturating_sub(settled).as_micros() as u64, Ordering::Relaxed);
        submitting(0, 0);
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_ends(lock);
        let sent = Sent {
            number: this_submission,
            card,
            back,
            own,
            texture_back_ranges,
            writes,
            handoff: None,
        };
        batch.give_back();
        working(was_working);
        return Some((submitted, sent));
    }
    // Diagnostics: each list on its own, timed (`VICTORY_GPU_TIMING`).
    #[cfg(feature = "diagnostics")]
    let groups: Vec<&[Option<ID3D12CommandList>]> = if self::timing() {
        firsts
            .iter()
            .zip(firsts.iter().skip(1).chain([&lists.len()]))
            .map(|(&a, &b)| &lists[a..b])
            .collect()
    } else {
        vec![&lists[..]]
    };
    #[cfg(not(feature = "diagnostics"))]
    let groups = [&lists[..]];
    submitting(2, runs.len());
    for (i, group) in groups.iter().enumerate() {
        *submitted += 1;
        let started = std::time::Instant::now();
        // SAFETY: closed lists; the fence and event are ours.
        unsafe {
            before_send(&self.queue);
            self.queue.ExecuteCommandLists(group);
            self.card_sent();
            if let Err(e) = self.queue.Signal(&self.fence, *submitted) {
                fail(format_args!("host submission could not be followed by a fence signal ({e})"));
            }
            #[cfg(feature = "diagnostics")]
            crate::timeline::sent(sending, *submitted, stamp, two_queues::title_kind() == Some(two_queues::COMPUTE));
            working(false);
            {
                #[cfg(feature = "diagnostics")]
                let _card = crate::timeline::card_wait(Some(*submitted));
                wait_host_fence(&self.fence, *submitted, self.event, "host submission");
            }
            stood(started);
            working(true);
        }
        // With timing on each group is one of `runs` (and the compare
        // of copies in the card's memory, with the last): every
        // command's time on the card goes to the sums by pipeline.
        #[cfg(feature = "diagnostics")]
        if self::timing() {
            // SAFETY: a plain query.
            let frequency = unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(1);
            for (ms, op) in runs[i].slowest(frequency, usize::MAX) {
                crate::copystat::command_took(&op, ms);
            }
        }
        // A submission of one list was never named here (`groups.len()
        // > 1` was the test): the two 50 ms lists of the gameplay
        // frame, each a submission of its own, printed nothing.
        #[cfg(feature = "diagnostics")]
        if self::timing() && started.elapsed() > std::time::Duration::from_millis(50) {
            // SAFETY: a plain query.
            let frequency = unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(1);
            let commands = runs[i].notes.lock().unwrap_or_else(|e| e.into_inner()).len();
            tracing::warn!(ms = started.elapsed().as_millis(), commands, "slow host list");
            for (ms, op) in runs[i].slowest(frequency, 6) {
                tracing::warn!("slow list command, {ms:.1} ms: {op}");
            }
        }
        let _ = (i, started);
    }
    let _ = &firsts;
    let gpu = prepared.elapsed();
    SUBMISSION_US[0].fetch_add((prepared - started).as_micros() as u64, Ordering::Relaxed);
    SUBMISSION_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    crate::copystat::card_waited(gpu.as_micros() as u64, || {
        let pipelines: std::collections::BTreeSet<String> = runs
            .iter()
            .flat_map(|l| l.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .collect();
        let text = format!("{} lists, pipelines {pipelines:?}", runs.len());
        text.chars().take(1200).collect()
    });
    // The host resets a device whose submission runs for about 2 s.
    if gpu > std::time::Duration::from_millis(250) {
        let pipelines: std::collections::BTreeSet<String> = runs
            .iter()
            .flat_map(|l| l.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .collect();
        tracing::warn!(ms = gpu.as_millis(), lists = runs.len(), ?pipelines, "slow host submission");
    }
    // SAFETY: a plain query.
    if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
        fail(format_args!(
            "host GPU device removed after a submission of {} lists{}{}",
            runs.len(),
            self.removal_data(runs),
            last_notes(runs)
        ));
    }
    FINISHED.store(this_submission, Ordering::Release);
    bury(this_submission);
    submitting(3, runs.len());
    next("submit: copying back");
    // What shaders wrote goes back before the bottom-of-pipe writes,
    // which tell the title the GPU is done; each range once per
    // submission, however many dispatches declared it (the world's
    // passes declare the same big ranges dozens of times).
    let copying = std::time::Instant::now();
    // For copies in the card's memory the compare has run there: the
    // pieces that differ are fetched and merged.
    if let Some(card) = &card {
        self.card_back(card, &mut submitted, &mut std::collections::HashSet::new());
    }
    let back = crate::picked::with(declared, &picked.written);
    hand_back(&back);
    if let Some(card) = card {
        self.card_done(card);
    }
    #[cfg(feature = "diagnostics")]
    if !back.is_empty() {
        crate::copystat::add(crate::copystat::C::BackSubmissions, 1);
    }
    // Nothing of this submission goes back to the title: no range of
    // shader writes, no value written when it is done. The wait for
    // such a one is only for order and for what the card still holds.
    #[cfg(feature = "diagnostics")]
    if back.is_empty() && runs.iter().all(|l| l.deferred().writes.is_empty()) {
        use crate::copystat::{C, add};
        add(C::NothingBack, 1);
        add(C::NothingBackUs, gpu.as_micros() as u64);
    }
    COPY_BACK[0].fetch_add(copying.elapsed().as_micros() as u64, Ordering::Relaxed);
    for list in runs {
        // Read backs first: a value written at the bottom of the pipe
        // may be what tells the title that they are there.
        read_backs(list);
        for &(at, what, bytes) in &list.deferred().writes {
            what.write(at as *mut u8, bytes);
        }
    }
    self.log_messages();
    submitting(0, 0);
    #[cfg(feature = "diagnostics")]
    crate::copystat::submission_ends(lock);
    // With the relay: nothing is in the air now, so no fetch still to
    // be merged is older than the sends to card copies so far, and
    // their notes can go.
    if relay() {
        crate::shadow::relay_fetched(*QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
    }
    batch.give_back();
    working(was_working);
    None
}
}
