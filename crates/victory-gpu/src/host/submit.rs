use super::*;

impl Host {
/// Runs closed lists and waits for them, and with [`late`] for
/// everything sent to the card before them, which is settled first.
pub(crate) fn execute(&self, runs: &[&HostList]) {
    // Behind what the title's queues were given before it.
    crate::queue::before_sync();
    let _ = self.submit(runs, &[], false, false);
}

/// Runs a closed internal upload-only host list synchronously without
/// draining title queues (`queue::before_sync`), so it is deadlock-safe
/// when invoked from `VICTORY_THIN=1` worker threads. Settles in-flight
/// GPU work and waits for the upload list's fence before returning.
pub(crate) fn execute_sync_internal(&self, list: &HostList) {
    let _ = self.submit(&[list], &[], false, false);
}

/// Probe only (`upscaler-check --combined`, `VICTORY_CHECK_SR_ASYNC=1`):
/// a closed list of raw barriers and SDK calls goes to the direct queue
/// behind everything sent before it and is not waited for; `fence` is
/// signalled with `value` once it has run. No host state tracking or
/// settling applies: the caller keeps the list's resources alive and
/// waits for `value` before resetting the list or releasing them. Later
/// work on the same queue (the compositor's present) runs after it.
pub(crate) fn execute_unwaited(&self, list: &HostList, fence: &ID3D12Fence, value: u64) -> windows::core::Result<()> {
    // One sender at a time, as for every other submission to this queue.
    let _order = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: a closed list on our queue; the caller keeps it and what it names alive until `value`.
    unsafe {
        self.queue.ExecuteCommandLists(&[Some(list.list.cast()?)]);
        // Execution has already been submitted. Returning an error here
        // would let the caller release resources without a completion
        // marker. Use the host's fatal GPU path; do not unwind teardown.
        if let Err(e) = self.queue.Signal(fence, value) {
            fail(format_args!("combined SR: queue Signal({value}) failed after submission: {e}"));
        }
        Ok(())
    }
}

/// A queue's submission with [`late`]: the host lists `lists`, taken
/// from the title's, go to the card in `order` and are not waited for.
/// They join the line of flights and are settled, with the others in
/// the air, at the next point where what they do can be observed
/// ([`late`] lists those points); their host lists are reset and kept
/// for reuse then, as a queue does for the lists it ran.
pub(crate) fn execute_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>) {
    self.execute_parts(lists, order, &[]);
}

/// [`Host::execute_late`] of parts of submissions in one: another begins
/// at each place of `order` in `parts` ([`joins`]).
pub(crate) fn execute_parts(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>, parts: &[usize]) {
    if order.is_empty() {
        crate::list::recycle(lists, &order);
        return;
    }
    let _zone = victory_trace::tracy_zone!("Prepare D3D12 submission");
    late_threads();
    if let Some(cut) = {
        let runs: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
        card_steps::cut_for(&runs).or_else(|| free_cut(&runs)).or_else(|| cut_waiting(&runs, parts))
    } {
        match split(lists, order, cut) {
            Ok([(lists, order), (more, behind)]) => {
                let first: Vec<usize> = parts.iter().copied().filter(|&p| p < cut).collect();
                let second: Vec<usize> = parts.iter().filter(|&&p| p > cut).map(|p| p - cut).collect();
                self.execute_parts(lists, order, &first);
                self.execute_parts(more, behind, &second);
            }
            Err((lists, order)) => self.send_late(lists, order, parts),
        }
        return;
    }
    self.send_late(lists, order, parts);
}

pub(super) fn send_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>, parts: &[usize]) {
    let apart = split_send();
    let sent = {
        let runs: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
        self.submit(&runs, parts, true, apart)
    };
    let Some((mut submitted, sent)) = sent else {
        // (Not reached: a submission sent ahead always comes back.)
        crate::list::recycle(lists, &order);
        return;
    };
    let after = std::time::Instant::now();
    let told = !sent.writes.is_empty();
    let sizes = crate::memory::asked_sizes(order.iter().map(|&i| lists[i].host()));
    let most = {
        let mut line = line();
        line.joined(&sent.back, &sent.texture_back_ranges);
        let Line { line: items, lists: flying, target, .. } = &mut *line;
        *flying += order.len();
        *target = *submitted;
        items.push(Late::Run(Flight {
            number: sent.number,
            fence: *target,
            lists,
            order,
            card: sent.card,
            back: sent.back,
            own: sent.own,
            texture_back_ranges: sent.texture_back_ranges,
        }));
        items.extend(sent.writes.into_iter().map(|(at, what, bytes)| Late::Write(at, what, bytes)));
        *flying >= late_most()
    };
    // Published: in the air from here on; the sender sends it.
    if let Some(handoff) = sent.handoff {
        publish(handoff);
    }
    LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
    RELAY_MOVED.notify_one();
    if told && !late_writes() {
        self.settle(&mut submitted, WHY_WRITES);
    } else if sizes {
        self.settle(&mut submitted, WHY_READ);
    } else if most && relay_exact() {
        // Until there are fewer, not until there are none.
        relay_wait(WHY_MOST, |line| line.lists < late_most());
    } else if most {
        self.settle(&mut submitted, WHY_MOST);
    } else {
        LINE_MOVED.notify_one();
    }
    drop(submitted);
    // Published: the helper thread does it, poked by every landing
    // ([`late_helper`]), and this one goes on to the next submission.
    if !apart {
        let _landing = crate::timeline::span("landed lists reset and given back");
        land();
        bury(FINISHED.load(Ordering::Acquire));
    }
    AFTER_SEND.fetch_add(after.elapsed().as_nanos() as u64, Ordering::Relaxed);
}

/// Sends `list`, a closed list of ours (the present's copy), as a
/// flight ([`late_free_present`]): not waited for, settled with the
/// others. The caller keeps the list and does not reset it before the
/// submission whose number comes back has finished ([`FINISHED`]); 0 if
/// it ran and was waited for after all.
pub(super) fn execute_own(&self, list: &HostList) -> u64 {
    late_threads();
    let Some((submitted, sent)) = self.submit(&[list], &[], true, false) else {
        return 0;
    };
    let number = sent.number;
    {
        let mut line = line();
        line.joined(&sent.back, &sent.texture_back_ranges);
        let Line { line: items, lists: flying, target, .. } = &mut *line;
        *flying += 1;
        *target = *submitted;
        items.push(Late::Run(Flight {
            number,
            fence: *target,
            lists: Vec::new(),
            order: Vec::new(),
            card: sent.card,
            back: sent.back,
            own: sent.own,
            texture_back_ranges: sent.texture_back_ranges,
        }));
        items.extend(sent.writes.into_iter().map(|(at, what, bytes)| Late::Write(at, what, bytes)));
    }
    LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
    drop(submitted);
    number
}

/// [`sender`]: the rest of [`Host::submit`] for a published submission
/// ([`split_send`]), without the submission lock.
pub(super) fn send_published(&self, mut h: Handoff) {
    let _zone = victory_trace::tracy_zone!("Send D3D12 submission");
    let began = std::time::Instant::now();
    let split = Split::begin_sending();
    let mut stage = crate::timeline::span("sending: copies in the card's memory");
    // The compare's results start from the beginning only when no plan
    // is out: until every flight ahead of this one has landed (those
    // published behind it have no plan yet, and only this thread sends
    // them). Ahead of it is every flight with a lower fence value, and
    // each has been sent by now, so the wait ends: the values are given
    // under the submission lock in the order of publishing, this thread
    // sends the published ones in that order, and one sent under the
    // lock (the present's copy, a submission from before the split was
    // switched on) was on the queue before the lock was let go, which is
    // before this one was published. Those hold plans too: left out,
    // their plans stayed out and the results never started again.
    if h.flown && self.card_results_low() {
        let waiting = std::time::Instant::now();
        sender_wait(|line| !line.settling && !line.line.iter().any(|l| matches!(l, Late::Run(f) if f.fence < h.fence)));
        SEND_STATS[2].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
    let card = h.take.take().and_then(|take| self.card_record(take, None, h.flown));
    if let Some(check) = card.as_ref().and_then(|c| c.check.clone()) {
        h.lists.push(Some(check));
    }
    // The plan goes with its flight before the card can reach it.
    if let Some(card) = card {
        let mut line = line();
        match line.line.iter_mut().find_map(|l| match l {
            Late::Run(f) if f.number == h.number => Some(f),
            _ => None,
        }) {
            Some(flight) => flight.card = Some(card),
            None => fail(format_args!("a published submission is not in the line (VICTORY_SUBMIT_SPLIT)")),
        }
    }
    split.part(4);
    stage.next("sending: waiting for the heaps' records");
    let heaps_began = std::time::Instant::now();
    drop(h.heaps);
    if crate::heap_marks::on() {
        crate::heap_marks::heaps_waited(heaps_began.elapsed().as_nanos() as u64);
    }
    // The slots that waited for a texture's host copy, before the
    // lists that may read them run.
    crate::descriptor::make_waiting();
    // The slots its steps on the card fill, after the records.
    if let Some(slots) = h.slots.take() {
        stage.next("sending: the slots steps on the card fill");
        slots.write();
    }
    split.part(15);
    stage.next("sending: the lists");
    // When it runs on the card, for the timeline.
    #[cfg(feature = "diagnostics")]
    let stamp = stamps::take();
    #[cfg(feature = "diagnostics")]
    if let Some((ahead, behind)) = stamp.and_then(stamps::lists) {
        h.lists.insert(0, Some(ahead));
        h.lists.push(Some(behind));
        h.firsts.iter_mut().for_each(|first| *first += 1);
    }
    #[cfg(feature = "diagnostics")]
    let sending = crate::timeline::ticks();
    #[cfg(feature = "diagnostics")]
    if let Some([front, behind]) = self.span_lists(h.fence) {
        h.lists.insert(0, Some(front));
        h.lists.push(Some(behind));
        h.firsts.iter_mut().for_each(|first| *first += 1);
    }
    let cuts: Vec<usize> = h.parts.iter().filter_map(|&n| h.firsts.get(n).copied()).collect();
    if let Some(mappings) = h.mappings.take() {
        crate::tilepool::apply(&self.queue, mappings);
    }
    // SAFETY: closed lists; the fence is ours, and its value was given
    // under the submission lock, in the order of this thread's sends.
    let signalled = unsafe {
        let mut from = 0;
        for to in cuts.into_iter().chain([h.lists.len()]) {
            self.queue.ExecuteCommandLists(&h.lists[from..to]);
            from = to;
        }
        self.queue.Signal(&self.fence, h.fence)
    };
    awake::sent(&self.device);
    #[cfg(feature = "diagnostics")]
    crate::timeline::sent(sending, h.fence, stamp, two_queues::title_kind() == Some(two_queues::COMPUTE));
    self.card_sent();
    if let Err(e) = signalled {
        fail(format_args!("a submission sent ahead could not be followed by a signal ({e})"));
    }
    split.part(5);
    SEND_STATS[0].fetch_add(1, Ordering::Relaxed);
    SEND_STATS[1].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// Waits for the card to run every flight in the air ([`late`]) and
/// does what they left to do, as [`Host::execute`] does for one
/// submission after its wait: the pieces their shaders wrote in copies
/// in the card's memory are fetched and merged (each once), the ranges
/// they declared in the other copies are compared and copied back
/// (each byte once, whichever flights declared it), and then, in the
/// order they were given: their bottom-of-pipe writes and the fence
/// signals behind them. `submitted` is the submission lock's value;
/// `why` one of the `WHY_` places. Nothing happens if nothing flies.
///
/// Everything in the air is settled, never the first flights alone:
/// the merge writes the copies' CPU side, which a flight still on the
/// card may be writing too.
pub(super) fn settle(&self, submitted: &mut u64, why: usize) {
    if !late() {
        return;
    }
    if relay() {
        // Nothing is settled here: the thread that lands flights does
        // it, in order, and this waits until nothing is in the air and
        // nothing is being landed. Every point that settled before
        // comes here, so each still sees title memory, fences and
        // bottom-of-pipe values as after a settle.
        relay_wait(why, |line| line.line.is_empty() && !line.settling);
        bury(FINISHED.load(Ordering::Acquire));
        return;
    }
    let was_working = working(true);
    let _settling = crate::timeline::span("settling flights");
    let mut counted = false;
    loop {
        let items = {
            let mut line = line();
            if line.line.is_empty() {
                line.settling = false;
                break;
            }
            line.settling = true;
            line.written.clear();
            line.narrow.clear();
            line.lists = 0;
            std::mem::take(&mut line.line)
        };
        let flights = items.iter().filter(|i| matches!(i, Late::Run(_))).count();
        if !counted {
            counted = true;
            LATE_STATS[1].fetch_add(1, Ordering::Relaxed);
            LATE_STATS[why].fetch_add(1, Ordering::Relaxed);
        }
        LATE_STATS[11].fetch_add(flights as u64, Ordering::Relaxed);
        if flights > 0 {
            submitting(2, flights);
            let waiting = std::time::Instant::now();
            // SAFETY: the fence and event are ours, under the
            // submission lock; `submitted` is the last value signalled.
            unsafe {
                match self.fence.SetEventOnCompletion(*submitted, self.event) {
                    Ok(()) => {
                        working(false);
                        #[cfg(feature = "diagnostics")]
                        let _card = crate::timeline::card_wait(Some(*submitted));
                        WaitForSingleObject(self.event, INFINITE);
                        stood(waiting);
                        working(true);
                    }
                    Err(e) => tracing::warn!(error = %e, "submissions sent ahead not waited for"),
                }
            }
            let gpu = waiting.elapsed();
            LATE_STATS[12].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
            LATE_WAITED[why.min(10)].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
            SUBMISSION_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::card_waited(gpu.as_micros() as u64, || {
                format!("{flights} submissions sent ahead, settled together")
            });
            // SAFETY: a plain query.
            if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                let runs: Vec<&HostList> = items
                    .iter()
                    .filter_map(|i| match i {
                        Late::Run(f) => Some(f),
                        _ => None,
                    })
                    .flat_map(|f| f.order.iter().map(|&i| f.lists[i].host()))
                    .collect();
                fail(format_args!(
                    "host GPU device removed after {flights} submissions sent ahead (VICTORY_LATE_WAIT=1) of {} lists{}{}",
                    runs.len(),
                    self.removal_data(&runs),
                    last_notes(&runs)
                ));
            }
            submitting(3, flights);
            let copying = std::time::Instant::now();
            let mut seen = std::collections::HashSet::new();
            let mut back: Vec<Declared> = Vec::new();
            for item in &items {
                let Late::Run(flight) = item else {
                    continue;
                };
                if let Some(card) = &flight.card {
                    self.card_back(card, submitted, &mut seen);
                }
                for (shadow, ranges) in &flight.back {
                    match back.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
                        Some((_, all)) => {
                            for range in ranges {
                                if !all.contains(range) {
                                    all.push(*range);
                                }
                            }
                        }
                        None => back.push((shadow.clone(), ranges.clone())),
                    }
                }
            }
            hand_back(&back);
            COPY_BACK[0].fetch_add(copying.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        // In the order given: what tells the title the card is done.
        let mut last = 0;
        let mut landed = Vec::new();
        for item in items {
            match item {
                Late::Run(mut flight) => {
                    last = flight.number;
                    for &i in &flight.order {
                        read_backs(flight.lists[i].host());
                    }
                    if let Some(card) = flight.card {
                        self.card_done(card);
                    }
                    for detached in &mut flight.lists {
                        detached.release_tables();
                        detached.release_scratch();
                    }
                    landed.push((flight.lists, flight.order));
                }
                Late::Write(at, what, bytes) => what.write(at as *mut u8, bytes),
                Late::Signal(fence, value) => crate::fence::set(fence.as_this(), value),
            }
        }
        if last > 0 {
            FINISHED.store(last, Ordering::Release);
            bury(last);
        }
        line().landed.extend(landed);
    }
    if counted {
        self.log_messages();
        submitting(0, 0);
        // What was settled may be what a queue stands at, and the
        // caller may not be one that looks (a read-back, a present).
        if why != WHY_CARD_DONE {
            line().poke = true;
            LINE_MOVED.notify_one();
        }
    }
    working(was_working);
}

/// For a submission of `runs` that refreshes the ranges `stale` of host
/// copies, which flights may be writing and the title wrote too
/// ([`stale_under_flights`]): the flights land first. `ranges` are
/// those of the submission's one asking, which is made again.
///
/// With [`card_steps`] only the flights that declared them: a range of
/// a copy nobody declared any more is refreshed like any other. What
/// they landed is title memory written, so everything is asked and
/// looked at again; what is left after three times waits as before.
pub(super) fn settle_stale(
    &self,
    submitted: &mut u64,
    runs: &[&HostList],
    mut stale: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    ranges: &[(usize, usize)],
) {
    if relay_exact() && card_steps::stage() > 0 {
        for _ in 0..3 {
            #[cfg(feature = "diagnostics")]
            blame_stale(&stale);
            relay_wait(WHY_STALE, |_| stale.iter().all(|(shadow, from, to)| !shadow.writes_pending_in(*from, *to)));
            crate::watch::ask_once(ranges);
            stale = stale_under_flights(runs);
            if stale.is_empty() {
                return;
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    blame_stale(&stale);
    self.settle(submitted, WHY_STALE);
    crate::watch::ask_once(ranges);
}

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
pub(super) fn submit<'a>(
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

/// With `VICTORY_D3D12_DRED`: the faulting address and the allocations
/// it lies in (by the names we give them) or the title memory copy just
/// below it; for each list that did not finish, the command it stopped
/// at and what the draws and dispatches in flight there run (or, in
/// lists that never started, the pipelines they bind).
pub(super) fn removal_data(&self, runs: &[&HostList]) -> String {
    let Ok(dred) = self.device.cast::<ID3D12DeviceRemovedExtendedData1>() else {
        return String::new();
    };
    let mut text = String::new();
    let mut fault_va = None;
    // SAFETY: the outputs are the runtime's, valid while the device
    // lives; nodes are walked as linked, histories have their counts.
    unsafe {
        if let Ok(fault) = dred.GetPageFaultAllocationOutput1()
            && fault.PageFaultVA != 0
        {
            let va = fault.PageFaultVA;
            fault_va = Some(va);
            text.push_str(&format!("; page fault at {va:#x}"));
            for (what, head) in [
                ("inside", fault.pHeadExistingAllocationNode),
                ("inside freed", fault.pHeadRecentFreedAllocationNode),
            ] {
                let mut names = Vec::new();
                let mut node = head;
                while let Some(n) = node.as_ref()
                    && names.len() < 8
                {
                    let name = if n.ObjectNameW.is_null() {
                        "unnamed".to_owned()
                    } else {
                        n.ObjectNameW.to_string().unwrap_or_default()
                    };
                    names.push(format!("{name} (type {})", n.AllocationType.0));
                    node = n.pNext;
                }
                if !names.is_empty() {
                    text.push_str(&format!("; {what} {names:?}"));
                }
            }
            text.push_str(&crate::shadow::near(va));
            text.push_str(&crate::descriptor::host::near_heaps(va));
            #[cfg(feature = "diagnostics")]
            text.push_str(&crate::book::at_loss(va));
        }
        // The plain output: the extended one (with marker texts) came
        // back without stopped lists on this host.
        if dred_faults() {
            return text;
        }
        let crumbs = match dred.GetAutoBreadcrumbsOutput() {
            Ok(crumbs) => crumbs,
            Err(e) => {
                text.push_str(&format!("; no breadcrumbs ({e})"));
                return text;
            }
        };
        // Every list's progress (done/count), in the runtime's order.
        let mut progress = Vec::new();
        let mut node = crumbs.pHeadAutoBreadcrumbNode;
        while let Some(p) = node.as_ref() {
            let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
            let ours = p.pCommandList.as_ref().map(|l| l.as_raw());
            let index = runs.iter().position(|r| Some(r.list.as_raw()) == ours);
            progress.push(format!("{done}/{} {index:?}", p.BreadcrumbCount));
            node = p.pNext;
        }
        text.push_str(&format!("; breadcrumbs (done/count, list) {progress:?}"));
        let mut plain = crumbs.pHeadAutoBreadcrumbNode;
        while let Some(p) = plain.as_ref() {
            let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
            if done < p.BreadcrumbCount && !p.pCommandHistory.is_null() {
                let history =
                    std::slice::from_raw_parts(p.pCommandHistory, p.BreadcrumbCount as usize);
                text.push_str(&format!(
                    "; a list stopped at command {done} of {} (op {})",
                    p.BreadcrumbCount, history[done as usize].0
                ));
                let list = p.pCommandList.as_ref().map(|l| l.as_raw());
                let run = runs.iter().find(|r| Some(r.list.as_raw()) == list);
                let named = [
                    (!p.pCommandListDebugNameW.is_null()).then(|| p.pCommandListDebugNameW.to_string().unwrap_or_default()),
                    (!p.pCommandListDebugNameA.is_null()).then(|| {
                        std::ffi::CStr::from_ptr(p.pCommandListDebugNameA.cast()).to_string_lossy().into_owned()
                    }),
                ]
                .into_iter()
                .flatten()
                .next()
                .unwrap_or_default();
                text.push_str(&format!(" of \"{named}\""));
                // Not one of the caller's: by the name.
                #[cfg(feature = "diagnostics")]
                let by_name = list_number(&named).and_then(|n| {
                    let all = LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner());
                    all.get(&n).map(|(notes, pipelines, _)| (notes.upgrade(), pipelines.upgrade()))
                });
                #[cfg(feature = "diagnostics")]
                let indirects = run.map(|r| r.indirects.clone()).or_else(|| {
                    let n = list_number(&named)?;
                    LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner()).get(&n)?.2.upgrade()
                });
                #[cfg(not(feature = "diagnostics"))]
                #[allow(clippy::type_complexity)]
                let by_name: Option<(Option<()>, Option<std::sync::Arc<Mutex<std::collections::BTreeSet<String>>>>)> = None;
                #[cfg(feature = "diagnostics")]
                let noted = run.map(|r| r.notes.clone()).or_else(|| by_name.as_ref().and_then(|b| b.0.clone()));
                let bound = run.map(|r| r.pipelines.clone()).or_else(|| by_name.as_ref().and_then(|b| b.1.clone()));
                // The k-th marker command is the k-th note.
                #[cfg(feature = "diagnostics")]
                let markers: Vec<(u32, String)> = noted.map_or_else(Vec::new, |notes| {
                    let notes = notes.lock().unwrap_or_else(|e| e.into_inner());
                    history
                        .iter()
                        .enumerate()
                        .filter(|(_, op)| **op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
                        .zip(notes.iter())
                        .map(|((at, _), (note, range))| {
                            let place = fault_va.zip(*range).map(|(va, r)| fault_in(va, r));
                            (at as u32, format!("{note}{}", place.unwrap_or_default()))
                        })
                        .collect()
                });
                #[cfg(not(feature = "diagnostics"))]
                let markers: Vec<(u32, String)> = Vec::new();
                #[cfg(not(feature = "diagnostics"))]
                let _ = fault_va;
                if done > 0 {
                    text.push_str(&in_flight(history, &markers, done as usize));
                }
                #[cfg(feature = "diagnostics")]
                if let Some(indirects) = indirects {
                    text.push_str(&indirects_around(history, done as usize, &indirects));
                }
                // (Without markers a list that stopped midway says what
                // it may have been at only by what it binds.)
                if (done == 0 || markers.is_empty())
                    && let Some(bound) = bound
                {
                    let pipelines = bound.lock().unwrap_or_else(|e| e.into_inner());
                    text.push_str(&format!(", its pipelines {pipelines:?}"));
                }
            }
            plain = p.pNext;
        }
    }
    text
}

/// Ticks a second of the queue's timestamps; 0 if it has none
/// (`crate::cardmeter`).
pub(crate) fn timestamp_frequency(&self) -> u64 {
    // SAFETY: a plain query.
    unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(0)
}

#[cfg(feature = "tracy")]
pub(crate) fn calibrated_gpu_tick(&self) -> Option<u64> {
    let (mut gpu, mut cpu) = (0, 0);
    // SAFETY: both timestamp out parameters are live for the query.
    unsafe { self.queue.GetClockCalibration(&mut gpu, &mut cpu) }.ok()?;
    Some(gpu)
}

/// Moves the debug layer's messages into our log; returns the first
/// error among them.
pub(crate) fn log_messages(&self) -> Option<String> {
    let Some(queue) = &self.messages else {
        return None;
    };
    let mut first_error = None;
    // SAFETY: each message is read into a buffer of the size the queue
    // reports, then the queue is emptied.
    unsafe {
        for i in 0..queue.GetNumStoredMessages() {
            let mut size = 0;
            if queue.GetMessage(i, None, &mut size).is_err() || size == 0 {
                continue;
            }
            let mut buffer = vec![0u64; size.div_ceil(8)];
            let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
            if queue.GetMessage(i, Some(message), &mut size).is_ok() {
                let m = &*message;
                let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                let text = String::from_utf8_lossy(text);
                let text = text.trim_end_matches('\0');
                tracing::warn!(id = m.ID.0, severity = m.Severity.0, "D3D12: {text}");
                if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 && first_error.is_none() {
                    first_error = Some(text.to_owned());
                }
            }
        }
        queue.ClearStoredMessages();
    }
    first_error
}

/// A host render target view of `resource`, valid until it is recorded.
pub(crate) fn rtv(
    &self,
    resource: Option<&ID3D12Resource>,
    desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    let slot = self.next_rtv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
    if let (Some(r), Some(d)) = (resource, desc) {
        // SAFETY: a live resource.
        let own = unsafe { r.GetDesc() }.Format.0 as u32;
        crate::resource::note_cast("render target", own, d.Format.0 as u32);
    }
    // SAFETY: a slot of our heap and a live resource, or none with a
    // description (a typed null view).
    unsafe {
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.rtv_start + (slot * self.rtv_size) as usize,
        };
        self.device
            .CreateRenderTargetView(resource, desc.map(|d| d as *const _), handle);
        handle
    }
}

/// A host depth view of `resource`, valid until it is recorded.
pub(crate) fn dsv(
    &self,
    resource: &ID3D12Resource,
    desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>,
) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    let slot = self.next_dsv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
    // SAFETY: a slot of our heap and a live resource.
    unsafe {
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.dsv_start + (slot * self.dsv_size) as usize,
        };
        self.device
            .CreateDepthStencilView(resource, desc.map(|d| d as *const _), handle);
        handle
    }
}

/// 1-descriptor shader-visible CBV/SRV/UAV fallback heap for directly-indexed root signatures.
pub(crate) fn fallback_view_heap(&self) -> Option<&ID3D12DescriptorHeap> {
    self.fallback_view
        .get_or_init(|| {
            // SAFETY: plain 1-descriptor shader-visible heap + null SRV initialization.
            unsafe {
                let heap: ID3D12DescriptorHeap = self
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .ok()?;
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV::default(),
                    },
                };
                self.device.CreateShaderResourceView(
                    None,
                    Some(&desc),
                    heap.GetCPUDescriptorHandleForHeapStart(),
                );
                Some(heap)
            }
        })
        .as_ref()
}

/// 1-descriptor shader-visible Sampler fallback heap for directly-indexed root signatures.
pub(crate) fn fallback_sampler_heap(&self) -> Option<&ID3D12DescriptorHeap> {
    self.fallback_sampler
        .get_or_init(|| {
            // SAFETY: plain 1-descriptor shader-visible sampler heap initialization.
            unsafe {
                let heap: ID3D12DescriptorHeap = self
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .ok()?;
                let desc = D3D12_SAMPLER_DESC {
                    Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                };
                self.device
                    .CreateSampler(&desc, heap.GetCPUDescriptorHandleForHeapStart());
                Some(heap)
            }
        })
        .as_ref()
}
}
