use super::*;

impl RelayBack {
/// Looks the ranges through, once; its time counts as `stat`.
pub(super) fn look(&mut self, stat: usize) {
    if self.work.is_empty() || self.found.is_some() {
        return;
    }
    let scanning = std::time::Instant::now();
    // Looked through without a lock: a piece that changes meanwhile (a
    // later flight writing, the title's bytes going in) is found now or
    // by that flight's landing, and the merge looks again under the
    // lock.
    self.found = Some(crate::shadow::find_all(&self.work));
    crate::land::spent(stat, scanning);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
}

/// What differs goes into title memory.
pub(super) fn merge(mut self) {
    use crate::land;
    self.look(land::stat::SCAN);
    let Some(found) = self.found else {
        return;
    };
    let merging = std::time::Instant::now();
    let mut written: Vec<u64> = Vec::new();
    if land::on() {
        // Pieces in the same block of title memory in one job, in order.
        let pieces: Vec<(usize, usize, usize)> =
            found.iter().enumerate().flat_map(|(i, found)| found.iter().map(move |&(at, n)| (i, at, n))).collect();
        let start = |i: usize| self.work[i].0.span().0 as usize;
        let mut order: Vec<usize> = (0..pieces.len()).collect();
        order.sort_by_key(|&p| (start(pieces[p].0) + pieces[p].1) / crate::land::BLOCK);
        let cut: Vec<(usize, usize)> = order.iter().map(|&p| (start(pieces[p].0) + pieces[p].1, pieces[p].2)).collect();
        let jobs = land::jobs(&cut);
        let put: Vec<std::sync::atomic::AtomicU64> = self.work.iter().map(|_| Default::default()).collect();
        let job_notes: Vec<Mutex<land::Notes>> = (0..jobs.len()).map(|_| Default::default()).collect();
        land::each(jobs.len(), &|j| {
            let working = std::time::Instant::now();
            let mut notes = land::Notes::default();
            for &p in &order[jobs[j].clone()] {
                let (i, at, n) = pieces[p];
                put[i].fetch_add(self.work[i].0.land_back(at, n, &mut notes), Ordering::Relaxed);
            }
            *job_notes[j].lock().unwrap_or_else(|e| e.into_inner()) = notes;
            land::spent(land::stat::BACK_ALL, working);
        });
        let mut all_notes: Vec<land::Notes> =
            job_notes.into_iter().map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner())).collect();
        land::Notes::flush_all(&mut all_notes);
        land::count(land::stat::JOBS, jobs.len() as u64);
        written.extend(put.iter().map(|p| p.load(Ordering::Relaxed)));
    } else {
        let (mut now, mut title) = (Vec::new(), Vec::new());
        for ((shadow, ..), found) in self.work.iter().zip(found) {
            let merge = |(at, n)| shadow.relay_merge(at, n, &mut now, &mut title) as u64;
            written.push(found.into_iter().map(merge).sum());
        }
    }
    land::spent(land::stat::BACK, merging);
    for ((_, from, to), written) in self.work.iter().zip(written) {
        COPY_BACK[1].fetch_add(written, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::compared(*from, to - from, written as usize);
        let _ = (from, to);
    }
}
}


impl Line {
/// What steps of a submission wait for (or are done on the card for):
/// `written`, or with [`lazy::narrow`] its narrowed form.
pub(super) fn blocking(&self) -> &Vec<(usize, usize)> {
    if lazy::narrow() { &self.narrow } else { &self.written }
}

/// A flight's declared writes and texture read-backs join `written` (and
/// `narrow`).
pub(super) fn joined(&mut self, back: &[Declared], textures: &[(usize, usize)]) {
    join_ranges(&mut self.written, back.iter().flat_map(|(_, r)| r.iter().copied()).chain(textures.iter().copied()));
    if lazy::narrow() {
        let mut more: Vec<(usize, usize)> = textures.to_vec();
        for (shadow, ranges) in back {
            if lazy::on(shadow) {
                for &(from, to) in ranges {
                    lazy::hot_within(shadow, from, to, &mut more);
                }
            } else {
                more.extend(ranges.iter().copied());
            }
        }
        join_ranges(&mut self.narrow, more);
    }
}
}


impl Split {
pub(super) fn begin() -> Split {
    Split(std::cell::Cell::new(std::time::Instant::now()), &SPLIT)
}

/// On the thread that sends published submissions.
pub(super) fn begin_sending() -> Split {
    Split(std::cell::Cell::new(std::time::Instant::now()), &SEND_SPLIT)
}

/// Nanoseconds since the last part.
pub(super) fn so_far(&self) -> u64 {
    self.0.get().elapsed().as_nanos() as u64
}

/// What came since the last part was part `i`.
pub(super) fn part(&self, i: usize) {
    let now = std::time::Instant::now();
    self.1[i].fetch_add((now - self.0.replace(now)).as_nanos() as u64, Ordering::Relaxed);
}
}


impl CardDeclared<'_> {
pub(super) fn is_empty(&self) -> bool {
    match self {
        Self::Borrowed(slice) => !slice.iter().any(|(shadow, _)| shadow.carded()),
        Self::Owned(vec) => vec.is_empty(),
    }
}

pub(super) fn iter(&self) -> impl Iterator<Item = &Declared> {
    let (slice, filter_carded) = match self {
        Self::Borrowed(slice) => (*slice, true),
        Self::Owned(vec) => (vec.as_slice(), false),
    };
    slice.iter().filter(move |(shadow, _)| !filter_carded || shadow.carded())
}

pub(super) fn contains_shadow(&self, target: &std::sync::Arc<crate::shadow::Shadow>) -> bool {
    self.iter().any(|(s, _)| std::sync::Arc::ptr_eq(s, target))
}
}


/// As [`relay_wait`], for [`sender`], which does not hold the submission
/// lock: the wait alone. None of that thread's counts are touched, which are
/// the lock holder's and may be moving on its thread at this moment: whether
/// it works or stands ([`WORKING`], the card's clock), the settles and their
/// waits by reason ([`LATE_STATS`], `LATE_WAITED`), the frame line's wait for
/// the card (`SUBMISSION_US`), and what the lock holder last named as the
/// memory it waits for (`blamed`). The sender's wait has its own count
/// ([`SEND_STATS`]).
pub(crate) fn sender_wait(done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    let _waiting = crate::timeline::span("waiting for landings: lists in the air");
    while !done(&line) {
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
}

pub(crate) fn relay_timing() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("VICTORY_RELAY_TIMING").is_some_and(|v| v == "1")
    });
    *ON
}

/// The thread that lands flights ([`relay`]): as soon as the card has run
/// the first flights of the line it takes them, with what follows them,
/// and does what they left to do ([`Host::relay_land`]); else it waits for
/// the card, or for a flight. It takes neither the submission lock nor
/// anything a caller of [`Host::settle`] may hold: resetting the landed
/// lists and looking at what queues hold are left to [`late_helper`].
pub(crate) fn relay_worker() {
    crate::cores::keep_on_fast_cores("victory-relay");
    let Some(host) = host() else {
        return;
    };
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        fail(format_args!("no event for the thread that lands submissions sent ahead (VICTORY_RELAY=1)"));
    };
    let mut fetch: Option<RelayFetch> = None;
    loop {
        let next = {
            let mut line = line();
            loop {
                if line.line.is_empty() {
                    line = RELAY_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let fences: Vec<Option<u64>> = line
                    .line
                    .iter()
                    .map(|l| match l {
                        Late::Run(flight) => Some(flight.fence),
                        _ => None,
                    })
                    .collect();
                // SAFETY: a plain query.
                let completed = unsafe { host.fence.GetCompletedValue() };
                if completed == u64::MAX {
                    break Err(u64::MAX);
                }
                let n = landable(&fences, completed);
                if n == 0 {
                    // The first thing is a flight the card has not run.
                    break Err(fences[0].unwrap_or(0));
                }
                line.settling = true;
                let items: Vec<Late> = line.line.drain(..n).collect();
                line.taking = n as u64;
                line.in_hand = items
                    .iter()
                    .filter_map(|l| match l {
                        Late::Write(at, what, bytes) => Some((*at, *what, *bytes)),
                        _ => None,
                    })
                    .collect();
                if card_steps::stage() > 0 {
                    line.landing = card_steps::writers(&items);
                }
                break Ok(items);
            }
        };
        match next {
            Ok(items) => host.relay_land(items, &mut fetch),
            Err(u64::MAX) => fail(format_args!("relay: device lost before publishing queued GPU work")),
            Err(target) => {
                let waiting = std::time::Instant::now();
                #[cfg(feature = "diagnostics")]
                let _card = crate::timeline::card_wait(Some(target));
                // SAFETY: the host's fence and this thread's event.
                unsafe { wait_host_fence(&host.fence, target, event, "relay") };
                let fence_us = waiting.elapsed().as_micros() as u64;
                RELAY_STATS[2].fetch_add(fence_us, Ordering::Relaxed);
                if fence_us >= 5_000 && relay_timing() {
                    tracing::info!(target, fence_us, "slow relay fence wait");
                }
            }
        }
    }
}

pub(crate) fn relay_hand_back(back: &[Declared]) -> RelayBack {
    let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    for (shadow, declared) in back {
        if shadow.carded() {
            continue;
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        join_ranges(&mut spans, declared.iter().copied());
        for &(from, to) in &spans {
            shadow.relay_compared(from, to - from);
        }
        work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
    }
    RelayBack { work, found: None }
}

/// For the frame-rate line, with [`late`]: what the line of flights did
/// per frame since the last one.
pub(crate) fn late_line(frames: f64) {
    if !late() {
        return;
    }
    let sends: Vec<f64> = SEND_STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if sends[0] > 0.0 || split_send() {
        tracing::info!(
            "the thread that sends prepared submissions, per frame (VICTORY_SUBMIT_SPLIT): {:.1} sent, it worked {:.1} ms, \
             {:.1} of them waiting for landings; other submissions waited {:.1} ms for it",
            sends[0],
            sends[1] / 1000.0,
            sends[2] / 1000.0,
            sends[3] / 1000.0
        );
    }
    let s: Vec<f64> = LATE_STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "submissions sent ahead per frame: {:.1} in {:.1} settles ({:.1} flights each time), {:.1} ms waiting for the card in them; \
         settled for: a synchronous submission or present {:.1} (pages remapped under flights' writes {:.1}), the card had run them {:.1}, a wait for a memory value {:.1}, \
         title memory changed under shader writes {:.1}, title memory read {:.1} (by a buffer copy {:.1}, a fill of upload memory {:.1}, \
         a texture {:.1}), a step of ours {:.1}, {} lists in the air {:.1}, \
         bottom-of-pipe writes (VICTORY_LATE_WAIT_WRITES=0) {:.1}, a blocking fence wait {:.1}; \
         {:.1} waits for memory values met by a flight's bottom-of-pipe write, {:.1} fence signals set behind flights",
        s[0],
        s[1],
        if s[1] > 0.0 { s[11] / s[1] } else { 0.0 },
        s[12] / 1000.0,
        s[WHY_SYNC],
        s[18],
        s[WHY_CARD_DONE],
        s[WHY_VALUE],
        s[WHY_STALE],
        s[WHY_READ],
        s[15],
        s[16],
        s[17],
        s[WHY_RUN],
        late_most(),
        s[WHY_MOST],
        s[WHY_WRITES],
        s[WHY_FENCE],
        s[13],
        s[14],
    );
    if send_free_first() {
        let f: Vec<f64> = FREE_FIRST.iter().map(|f| f.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::info!(
            "submissions cut in front of their first list that waits for flights, per frame (VICTORY_SEND_FREE_FIRST=1): {:.1},              {:.1} lists sent in front of {:.1}",
            f[0],
            f[1],
            f[2]
        );
    }
    if cut_waiting_on() {
        tracing::info!("joined submissions cut before a part that waits for flights, per frame (VICTORY_CUT_WAITING=1): {:.1}", s[19]);
    }
    {
        let w: Vec<f64> = LATE_WAITED.iter().map(|w| w.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames).collect();
        tracing::info!(
            "of the waiting for the card in settles, per frame, by what settled: a synchronous submission or present {:.1} ms, \
             the card had run them {:.1}, a wait for a memory value {:.1}, title memory changed under shader writes {:.1}, \
             title memory read {:.1}, a step of ours {:.1}, lists in the air {:.1}, bottom-of-pipe writes {:.1}, a blocking fence wait {:.1}, \
             a reason with no place of its own: {:.1} and {:.1} (a wait that landed outside the WHY_ places above; \
             they were counted in the total but never named until now)",
            w[WHY_SYNC],
            w[WHY_CARD_DONE],
            w[WHY_VALUE],
            w[WHY_STALE],
            w[WHY_READ],
            w[WHY_RUN],
            w[WHY_MOST],
            w[WHY_WRITES],
            w[WHY_FENCE],
            w[0],
            w[1],
        );
        let reads: Vec<f64> = READ_WAITED.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames).collect();
        let named: f64 = reads.iter().sum();
        tracing::info!(
            "of the title memory read wait, per frame, by what was read: {} ({} in all, against {:.1} ms for why read)",
            READ_KINDS
                .iter()
                .zip(&reads)
                .map(|(name, ms)| format!("{name} {ms:.1} ms"))
                .collect::<Vec<_>>()
                .join(", "),
            format!("{named:.1} ms"),
            w[WHY_READ],
        );
    }
    if relay() {
        let r: Vec<f64> = RELAY_STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::info!(
            "the relay per frame (VICTORY_RELAY=1): {:.1} flights landed in {:.1} landings by the thread that copies back, \
             beside the submitting thread; that thread waited {:.1} ms for the card with nothing to land and {:.1} ms for \
             fetches of card copies' pieces, and was {:.1} ms landing in all (the frame line's \"copying back\" is its time; \
             \"settles\" above are waits of other threads for it)",
            r[1],
            r[0],
            r[2] / 1000.0,
            r[3] / 1000.0,
            r[4] / 1000.0,
        );
        let idle = RELAY_IDLE_WAITS.load(Ordering::Relaxed);
        if idle > 0 {
            tracing::info!("waits for landings given up with nothing left to land: {idle} since the start");
        }
        if land_capture() {
            let c: Vec<f64> = CAPTURE_STATS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
            tracing::info!(
                "pieces captured by the compares per frame (VICTORY_LAND_CAPTURE=1): {:.1} merged without a fetch, {:.1} MB; \
                 {:.1} found differing by a plan with slots and fetched all the same",
                c[0],
                c[1] / 1e6,
                c[2],
            );
        }
        if send::own() {
            let private_mib = crate::shadow::PRIVATE_CPU_BYTES.load(Ordering::Relaxed) >> 20;
            if private_mib != 0 {
                tracing::info!(private_mib, "CPU mirrors in pageable process memory");
            }
            let file_mib = crate::shadow::FILE_CPU_BYTES.load(Ordering::Relaxed) >> 20;
            if file_mib != 0 {
                tracing::info!(file_mib, "CPU mirrors in temporary file-backed memory");
            }
            let t: Vec<f64> = send::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
            tracing::info!(
                "bytes of submissions' own sent up per frame (VICTORY_SEND_OWN): {:.1} MB in {:.0} runs, {:.0} words in scatters; {:.2} ms \
                 taking them out of the CPU sides",
                t[0] / (1 << 20) as f64,
                t[1],
                t[2],
                t[3] / 1000.0,
            );
        }
        let t: Vec<f64> = torn::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        if t[0] > 0.0 {
            tracing::info!(
                "fetched pieces checked per frame (VICTORY_FETCH_CHECK): {:.1}, of which {:.2} were not what their flight ended                  with (caught while a later flight was at them, or title bytes went up meanwhile); {:.2} were found whole when                  fetched again",
                t[0],
                t[1],
                t[2],
            );
        }
    }
    crate::land::log(frames);
    if place::on() {
        let t: Vec<f64> = place::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        let constants = place::CONSTANTS.swap(0, Ordering::Relaxed) as f64 / frames;
        tracing::info!(
            "title buffer copies at their place in the lists, per frame (VICTORY_COPIES_IN_PLACE): {:.1} of {:.1} KB, {:.1} of them out \
             of what shaders wrote; {:.2} copies into textures out of what shaders wrote; {:.1} constants read in place; {:.2} fills \
             that took a copy's bytes (VICTORY_FORWARD_PLACED={})",
            t[0],
            t[1] / 1024.0,
            t[2],
            t[3],
            constants,
            t[4],
            u8::from(place::forward_on()),
        );
    }
    place::log_narrow(frames);
    card_steps::log(frames);
    crate::barstat::log(frames);
    crate::port::log(frames);
    crate::port_cbv::log(frames);
    crate::picked::log(frames);
    #[cfg(feature = "diagnostics")]
    log_blame(frames);
    #[cfg(feature = "diagnostics")]
    fill_wait::log(frames);
    if late_exact() {
        let [pages, runs, bytes] = crate::shadow::merged_stats().map(|n| n as f64 / frames);
        tracing::info!(
            "title bytes put in under flights' shader writes per frame (VICTORY_LATE_WAIT=2): {pages:.0} pages looked at, \
             {runs:.0} changed runs, {:.2} MB",
            bytes / (1 << 20) as f64
        );
    }
}
