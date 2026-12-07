use super::*;

impl Host {
pub(crate) fn send_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>, parts: &[usize]) {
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
pub(crate) fn execute_own(&self, list: &HostList) -> u64 {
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
pub(crate) fn send_published(&self, mut h: Handoff) {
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
}
