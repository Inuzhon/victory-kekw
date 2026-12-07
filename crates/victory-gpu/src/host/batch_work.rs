use super::*;

impl Batch {
/// This thread's last one, emptied ([`SPARE_BATCH`]), or a new one.
pub(super) fn reused() -> Batch {
    SPARE_BATCH.take().unwrap_or_default()
}

/// Emptied (the room kept) for the thread's next submission.
pub(super) fn give_back(mut self) {
    self.flush_copy();
    self.refreshes.clear();
    self.index.clear();
    self.textures.clear();
    self.due.clear();
    self.placed.clear();
    self.forwards.clear();
    self.kept.clear();
    self.fills.clear();
    self.forwards.clear();
    self.kept.clear();
    self.ahead.clear();
    self.front = false;
    self.spans.clear();
    self.spans_at.clear();
    self.ranges.clear();
    self.touches.clear();
    self.front_at.clear();
    self.front_spans.clear();
    self.front_dirty.clear();
    self.front_given.clear();
    self.gpu_writes_seen.clear();
    self.declared.clear();
    self.declared_at.clear();
    SPARE_BATCH.set(Some(self));
}

pub(super) fn note_gpu_write(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) -> bool {
    let key = std::sync::Arc::as_ptr(shadow) as usize;
    if !self.gpu_writes_seen.insert((key, address, len)) {
        return false;
    }
    let i = *self.declared_at.entry(key).or_insert_with(|| {
        self.declared.push((shadow.clone(), Vec::new()));
        self.declared.len() - 1
    });
    self.declared[i].1.push((address, address + len));
    true
}

pub(super) fn take_declared(&mut self) -> Vec<Declared> {
    self.declared_at.clear();
    self.gpu_writes_seen.clear();
    std::mem::take(&mut self.declared)
}

/// Per copy that `runs` refresh, the span of all its refreshes, into
/// [`Batch::spans`]: the submission's one asking asks about those
/// ([`crate::watch::ask_once`]), and behind flights those of copies
/// shaders may be writing are looked at ([`Batch::stale_under_flights`]).
/// One walk over the steps for both, where there were two, each with a
/// table of its own.
pub(super) fn copy_spans(&mut self, runs: &[&HostList]) {
    self.spans.clear();
    self.spans_at.clear();
    // (Most come several times on end.)
    let mut last = (0, 0);
    for list in runs {
        for step in &list.deferred().copies {
            let Step::Refresh(shadow, address, len) = step else {
                continue;
            };
            let (from, to) = (*address, *address + *len);
            let key = std::sync::Arc::as_ptr(shadow) as usize;
            let at = if last.0 == key && key != 0 {
                last.1
            } else {
                match self.spans_at.entry(key) {
                    std::collections::hash_map::Entry::Occupied(at) => *at.get(),
                    std::collections::hash_map::Entry::Vacant(place) => {
                        place.insert(self.spans.len());
                        self.spans.push((shadow.clone(), from, to));
                        self.spans.len() - 1
                    }
                }
            };
            last = (key, at);
            let span = &mut self.spans[at];
            (span.1, span.2) = (span.1.min(from), span.2.max(to));
        }
    }
}

/// [`stale_under_flights`] of the submission's refreshes, from
/// [`Batch::copy_spans`]: the copies shaders may be writing now, in the
/// order they first come, with the span of all their refreshes.
pub(super) fn stale_under_flights(&self) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    stale_of(self.spans.iter().filter(|s| s.0.writes_pending()).cloned().collect())
}

pub(super) fn add(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) {
    let end = address + len;
    let key = std::sync::Arc::as_ptr(shadow) as usize;
    if self.ahead.get(&key).is_some_and(|&(from, to)| from <= address && end <= to) {
        return;
    }
    match self.index.get(&key) {
        Some(&at) => {
            let r = &mut self.refreshes[at];
            (r.1, r.2) = (r.1.min(address), r.2.max(end));
        }
        None => {
            self.index.insert(key, self.refreshes.len());
            self.refreshes.push((shadow.clone(), address, end));
        }
    }
}

/// Before shaders are given a range of `shadow`'s copy: its pending
/// refresh is done, the others stay pending.
pub(super) fn flush_one(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>) {
    // From here on it is refreshed around what the shaders write. (What
    // is in front of all the steps was, up to here.)
    if !self.front {
        self.ahead.remove(&(std::sync::Arc::as_ptr(shadow) as usize));
    }
    if self.refreshes.is_empty() {
        return;
    }
    let Some(at) = self.index.remove(&(std::sync::Arc::as_ptr(shadow) as usize)) else {
        return;
    };
    let (shadow, from, to) = self.refreshes.swap_remove(at);
    // The last entry took its place.
    if let Some(moved) = self.refreshes.get(at) {
        self.index.insert(std::sync::Arc::as_ptr(&moved.0) as usize, at);
    }
    let started = std::time::Instant::now();
    if !(crate::watch::light() && shadow.nothing_new(from, to - from)) {
        Self::update(&shadow, from, to);
    }
    let ns = started.elapsed().as_nanos() as u64;
    SPLIT[6].fetch_add(ns, Ordering::Relaxed);
    SPLIT[9].fetch_add(ns, Ordering::Relaxed);
    SPLIT[10].fetch_add(1, Ordering::Relaxed);
}

/// Brings `[from, to)` of a copy up to date, timed.
pub(super) fn update(shadow: &crate::shadow::Shadow, from: usize, to: usize) {
    let started = std::time::Instant::now();
    let _one = crate::timeline::span("a copy's refresh");
    let copied = shadow.update(from, to - from);
    let us = started.elapsed().as_micros() as u64;
    #[cfg(feature = "diagnostics")]
    crate::copystat::range(from, to - from, us, 0);
    PREPARING[0].fetch_add(us, Ordering::Relaxed);
    PREPARING[1].fetch_add(copied as u64, Ordering::Relaxed);
    crate::cores::log::note(crate::cores::log::COPIES, us);
}

/// Whether `staging` is still to be refreshed in this submission (and
/// notes it refreshed).
pub(super) fn texture_due<T>(&mut self, staging: &std::sync::Arc<T>) -> bool {
    self.textures.insert(std::sync::Arc::as_ptr(staging) as *const () as usize)
}

/// Before a step that writes title memory: pending refreshes are done
/// first, and textures are checked again after it.
pub(super) fn title_written(&mut self) {
    self.flush();
    self.ahead.clear();
    self.textures.clear();
}

/// Before the steps of `runs` ([`refresh_front`]), a new part of the
/// submission beginning at each of `parts`.
pub(super) fn refresh_front(&mut self, runs: &[&HostList], parts: &[usize]) {
    // The copies refreshed, by address: as the submission's one asking
    // found them, or found here.
    if self.spans.is_empty() {
        self.copy_spans(runs);
    }
    let mut due = Vec::new();
    self.touches.clear();
    for (n, list) in runs.iter().enumerate() {
        if parts.contains(&n) {
            self.touches.push(Touch::Part);
        }
        for step in &list.deferred().copies {
            match step {
                Step::Refresh(shadow, at, len) => {
                    self.touches.push(Touch::Refresh(std::sync::Arc::as_ptr(shadow) as usize, *at, *at + *len));
                }
                Step::GpuWrite(shadow, ..) => self.touches.push(Touch::Write(std::sync::Arc::as_ptr(shadow) as usize)),
                Step::Texture(staging) if wide_textures() => {
                    if self.texture_due(staging) {
                        due.push(staging.clone());
                    }
                }
                _ => {}
            }
        }
    }
    front_spans_into(
        self.touches.drain(..),
        &mut self.front_at,
        &mut self.front_spans,
        &mut self.front_given,
    );
    self.refresh_front_spans(&mut due, |staging| staging.memory().1, &|staging| staging.refresh());
}

/// Executes the span-filtering and parallel refresh portion of
/// [`Batch::refresh_front`] for `self.front_spans` and `due`.
pub(super) fn refresh_front_spans<T: Sync>(
    &mut self,
    due: &mut [T],
    due_bytes: impl Fn(&T) -> usize,
    refresh_due: &(dyn Fn(&T) + Sync),
) {
    self.front_dirty.clear();
    self.front = true;
    let _flush = crate::timeline::span("refreshes of copies");
    let started = std::time::Instant::now();
    let before = [0, 2].map(|i| PREPARING[i].load(Ordering::Relaxed));
    // Filter out spans known to copy nothing BEFORE `ask_ahead` and
    // `wide_each_scoped` so clean buffers never inflate `GetWriteWatch`
    // ranges, thread dispatch counts, `Arc<Shadow>` clones, or cross-core
    // atomic contention on `FLUSHES[2]`.
    let batch = crate::shadow::new_batch();
    let kept = crate::watch::is_kept();
    let mut lap = std::time::Instant::now();
    // Very many are sifted on all threads with `VICTORY_FRONT_SIFT`.
    const FEW: usize = 256;
    let parallel_sift = front_sift() && !batch && self.front_spans.len() > FEW;
    if !batch && !self.front_spans.is_empty() {
        crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
    }
    let mut all = 0usize;
    if !batch && !parallel_sift {
        // Fast path: resolve `(key, from, to)` -> `(span_idx, from, to)`,
        // record `self.ahead`, and filter lock-free in a single pass with
        // zero `Arc<Shadow>` clones and zero scratch `Vec` allocations.
        let ahead_snap = &self.ahead_snap;
        for (key, from, to) in self.front_spans.drain(..) {
            let Some(&span_idx) = self.spans_at.get(&key) else {
                continue;
            };
            let Some((shadow, _, _)) = self.spans.get(span_idx) else {
                continue;
            };
            all += 1;
            self.ahead.insert(key, (from, to));
            if !shadow.nothing_new_with(ahead_snap, from, to - from) {
                self.front_dirty.push((span_idx, from, to));
            }
        }
        let skipped = (all - self.front_dirty.len()) as u64;
        if skipped != 0 {
            FLUSHES[2].fetch_add(skipped, Ordering::Relaxed);
        }
    } else {
        for (key, from, to) in self.front_spans.drain(..) {
            let Some(&span_idx) = self.spans_at.get(&key) else {
                continue;
            };
            if span_idx >= self.spans.len() {
                continue;
            }
            all += 1;
            self.ahead.insert(key, (from, to));
            self.front_dirty.push((span_idx, from, to));
        }
        if parallel_sift {
            sift_indexed(&mut self.front_dirty, &self.spans, &self.ahead_snap);
        } else {
            let mut same = crate::shadow::nothing_new_all(
                self.front_dirty.iter().map(|&(idx, from, to)| (&*self.spans[idx].0, from, to)),
            )
            .into_iter();
            self.front_dirty.retain(|_| !same.next().unwrap_or(false));
            let skipped = (all - self.front_dirty.len()) as u64;
            if skipped != 0 {
                FLUSHES[2].fetch_add(skipped, Ordering::Relaxed);
            }
        }
    }
    FLUSHES[0].fetch_add(1, Ordering::Relaxed);
    FLUSHES[1].fetch_add(all as u64, Ordering::Relaxed);
    if self.front_dirty.is_empty() && due.is_empty() {
        SPLIT[6].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        return;
    }
    FRONT[0].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
    lap = std::time::Instant::now();
    let ahead = !kept && self.front_dirty.len() > 1;
    if ahead {
        let ranges: Vec<(usize, usize)> = self
            .front_dirty
            .iter()
            .filter(|&&(idx, _, _)| self.spans[idx].0.asked_ahead())
            .map(|&(_, from, to)| (from, to))
            .collect();
        FRONT[3].fetch_add(ranges.len() as u64, Ordering::Relaxed);
        if !ranges.is_empty() {
            crate::watch::ask_ahead(&ranges);
        }
    }
    FRONT[1].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
    lap = std::time::Instant::now();
    if due.len() > 1 && !self.front_dirty.is_empty() && crate::asked_for!("VICTORY_LARGE_TEXTURE_FIRST") {
        largest_first(due, due_bytes);
    }
    FLUSHES[3].fetch_add(self.front_dirty.len() as u64, Ordering::Relaxed);
    // (The textures one to a thread; the copies as `VICTORY_WIDE_CHUNK` says.)
    let chunk = crate::shadow::wide_chunk();
    let dirty = &self.front_dirty;
    let spans = &self.spans;
    let span_chunks = dirty.len().div_ceil(chunk);
    crate::shadow::wide_each_scoped(due.len() + span_chunks, 1, &|lo, hi| {
        for job in lo..hi {
            // The textures first: they are the longer pieces (one per claim).
            let Some(ci) = job.checked_sub(due.len()) else {
                refresh_due(&due[job]);
                continue;
            };
            let start = ci * chunk;
            let end = (start + chunk).min(dirty.len());
            for &(idx, from, to) in &dirty[start..end] {
                Self::update(&spans[idx].0, from, to);
            }
        }
    });
    FRONT[2].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
    if ahead {
        crate::watch::ask_ahead_done();
    }
    // The time counted is the time it took, not the threads' sum.
    let took = started.elapsed().as_micros() as u64;
    let summed = [0, 2].map(|i| PREPARING[i].load(Ordering::Relaxed)).iter().zip(before).map(|(now, was)| now.saturating_sub(was)).collect::<Vec<_>>();
    PREPARING[2].fetch_sub(summed[1], Ordering::Relaxed);
    PREPARING[0].fetch_sub(summed[0], Ordering::Relaxed);
    PREPARING[0].fetch_add(took, Ordering::Relaxed);
    SPLIT[6].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
}

/// Before the steps of `runs` ([`ahead_of_writes`]); copies and fills
/// that `taken` names are not done on the CPU.
pub(super) fn refresh_ahead(&mut self, runs: &[&HostList], taken: impl Fn(&HostList, usize) -> bool) {
    let mut copies: ByCopy<std::sync::Arc<crate::shadow::Shadow>> = ByCopy::default();
    let mut touches = Vec::new();
    'steps: for list in runs {
        for (i, step) in list.deferred().copies.iter().enumerate() {
            touches.push(match step {
                Step::Refresh(shadow, at, len) => {
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    copies.entry(key).or_insert_with(|| shadow.clone());
                    Touch::Refresh(key, *at, *at + *len)
                }
                Step::GpuWrite(shadow, ..) => Touch::Write(std::sync::Arc::as_ptr(shadow) as usize),
                Step::Copy(..) if taken(list, i) => Touch::Nothing,
                Step::Copy(..) | Step::Run(_) | Step::Placed(_) => break 'steps,
                _ => Touch::Nothing,
            });
        }
    }
    let mut due: Vec<_> = written_spans(touches.into_iter())
        .into_iter()
        .filter_map(|(key, from, to)| Some((copies.get(&key)?.clone(), from, to)))
        .collect();
    for (shadow, from, to) in &due {
        self.ahead.insert(std::sync::Arc::as_ptr(shadow) as usize, (*from, *to));
    }
    let started = std::time::Instant::now();
    if !due.is_empty() {
        crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
        let ahead_snap = &self.ahead_snap;
        due.retain(|(shadow, from, to)| !shadow.nothing_new_with(ahead_snap, *from, *to - *from));
    }
    if due.is_empty() {
        let ns = started.elapsed().as_nanos() as u64;
        SPLIT[6].fetch_add(ns, Ordering::Relaxed);
        SPLIT[9].fetch_add(ns, Ordering::Relaxed);
        return;
    }
    let before = PREPARING[0].load(Ordering::Relaxed);
    crate::shadow::wide_each_scoped(due.len(), crate::shadow::wide_chunk(), &|lo, hi| {
        for (shadow, from, to) in &due[lo..hi] {
            Self::update(shadow, *from, *to);
        }
    });
    // The time counted is the time it took, not the threads' sum.
    let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
    PREPARING[0].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
    let ns = started.elapsed().as_nanos() as u64;
    SPLIT[6].fetch_add(ns, Ordering::Relaxed);
    SPLIT[9].fetch_add(ns, Ordering::Relaxed);
}

/// Adds to the pending CPU copy when it is the same contiguous run.
pub(super) fn join_copy(&mut self, next: (usize, usize, usize)) -> bool {
    let Some(last) = self.copy.as_mut() else {
        return false;
    };
    if !continues(*last, next) {
        return false;
    }
    last.2 += next.2;
    true
}

/// Makes the pending CPU copy and updates the same bookkeeping as one
/// `Step::Copy`, once for the whole contiguous range.
pub(super) fn flush_copy(&mut self) {
    let Some((dst, src, len)) = self.copy.take() else {
        return;
    };
    let started = std::time::Instant::now();
    if crate::heap_marks::on() && crate::descriptor::in_shader_heap(dst, len) {
        crate::heap_marks::prep_wrote();
    }
    crate::port::copied(dst, src, len);
    copy_mapped(dst as *mut u8, src as *const u8, len, true);
    crate::watch::wrote(dst, len);
    if send::own() {
        crate::shadow::send_copied(dst, len);
    }
    let took = started.elapsed();
    PREPARING[0].fetch_add(took.as_micros() as u64, Ordering::Relaxed);
    SPLIT[7].fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
}

/// The fills noted are done.
pub(super) fn fill(&mut self) {
    self.flush_copy();
    // Below this many the threads cost more than they save.
    const FEW: usize = 96;
    const PART: usize = 64;
    if self.fills.is_empty() {
        return;
    }
    let started = std::time::Instant::now();
    if self.fills.len() < FEW {
        for (dst, src, len) in self.fills.drain(..) {
            copy_mapped(dst as *mut u8, src as *const u8, len, false);
        }
    } else {
        crate::shadow::wide_each_scoped(self.fills.len(), PART, &|lo, hi| {
            for &(dst, src, len) in &self.fills[lo..hi] {
                copy_mapped(dst as *mut u8, src as *const u8, len, false);
            }
        });
        self.fills.clear();
    }
    let took = started.elapsed();
    PREPARING[0].fetch_add(took.as_micros() as u64, Ordering::Relaxed);
    SPLIT[7].fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
}

/// The textures due are brought up to date.
pub(super) fn refresh_textures(&mut self) {
    if self.due.is_empty() {
        return;
    }
    if self.due.len() < 2 || !wide_textures() {
        self.due.drain(..).for_each(|staging| staging.refresh());
        return;
    }
    let _textures = crate::timeline::span("textures brought up to date");
    // The time counted is the time it took, not the threads' sum.
    let started = std::time::Instant::now();
    let before = PREPARING[2].load(Ordering::Relaxed);
    crate::shadow::wide_each_scoped(self.due.len(), 1, &|lo, hi| {
        for staging in &self.due[lo..hi] {
            staging.refresh();
        }
    });
    self.due.clear();
    let summed = PREPARING[2].load(Ordering::Relaxed).saturating_sub(before);
    PREPARING[2].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
}

pub(super) fn flush(&mut self) {
    self.refresh_textures();
    self.index.clear();
    if self.refreshes.is_empty() {
        return;
    }
    let (began, all) = (std::time::Instant::now(), self.refreshes.len());
    let _flush = crate::timeline::span("refreshes of copies");
    self.flush_all();
    SPLIT[6].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
    FLUSHES[0].fetch_add(1, Ordering::Relaxed);
    FLUSHES[1].fetch_add(all as u64, Ordering::Relaxed);
}

pub(super) fn flush_all(&mut self) {
    // Most of a flush's copies are as they were: they are told so here,
    // from what the submission's asking found, before anything is asked
    // and any thread woken. (Thousands of them, the heap's buffer views
    // once a frame: on the threads, below.)
    const FEW: usize = 256;
    const MANY_CHUNK: usize = 64;
    let light = crate::watch::light();
    let batch = crate::shadow::new_batch();
    let kept = crate::watch::is_kept();
    let mut snapped = false;
    if light && (self.refreshes.len() <= FEW || batch) {
        let started = std::time::Instant::now();
        let all = self.refreshes.len();
        if batch {
            let mut same = crate::shadow::nothing_new_all(self.refreshes.iter().map(|(shadow, from, to)| (&**shadow, *from, *to))).into_iter();
            self.refreshes.retain(|_| !same.next().unwrap_or(false));
        } else {
            crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            snapped = true;
            let ahead_snap = &self.ahead_snap;
            self.refreshes.retain(|(shadow, from, to)| !shadow.nothing_new_with(ahead_snap, *from, *to - *from));
        }
        crate::cores::log::note(crate::cores::log::COPIES, started.elapsed().as_micros() as u64);
        PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        let skipped = (all - self.refreshes.len()) as u64;
        if skipped != 0 {
            FLUSHES[2].fetch_add(skipped, Ordering::Relaxed);
        }
    }
    let many = light && self.refreshes.len() > FEW;
    let mut lap = std::time::Instant::now();
    // With an asking kept for the whole submission, the parallel update
    // does the no-op checks itself (PR 3762).
    let sifted = many && !batch && flush_sift() && (!kept || !wide_refresh());
    if sifted {
        let started = std::time::Instant::now();
        if !snapped {
            crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            snapped = true;
        }
        self.refreshes = sift_spans(std::mem::take(&mut self.refreshes), &self.ahead_snap);
        PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
    if many {
        AMONG[0].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
        lap = std::time::Instant::now();
    }
    if self.refreshes.is_empty() {
        return;
    }
    // One write-watch asking for the copies that lie close together,
    // not one per copy.
    let ahead = !kept && self.refreshes.len() > 1;
    if ahead {
        let started = std::time::Instant::now();
        let ranges: Vec<(usize, usize)> = self
            .refreshes
            .iter()
            .filter(|r| r.0.asked_ahead())
            .map(|r| (r.1, r.2))
            .collect();
        if many {
            AMONG[3].fetch_add(ranges.len() as u64, Ordering::Relaxed);
        }
        if !ranges.is_empty() {
            crate::watch::ask_ahead(&ranges);
            snapped = false;
        }
        PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
    if many {
        AMONG[1].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
        lap = std::time::Instant::now();
    }
    let check_noop = light && self.refreshes.len() > FEW && !sifted && !batch;
    if wide_refresh() && self.refreshes.len() >= 4 {
        // Each copy on its own, several at a time: a copy's refresh
        // writes that copy and reads title memory, nothing of another's.
        // The time counted is the time it took, not the threads' sum.
        let started = std::time::Instant::now();
        let before = PREPARING[0].load(Ordering::Relaxed);
        FLUSHES[3].fetch_add(self.refreshes.len() as u64, Ordering::Relaxed);
        if light {
            // Zero-alloc scoped pass: grain 1 when no-ops were already
            // filtered out, grain 64 when checking thousands of no-ops in
            // parallel using the lock-free `ahead` snapshot.
            if check_noop && !snapped {
                crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            }
            let ahead_snap = &self.ahead_snap;
            let grain = if check_noop { MANY_CHUNK } else { crate::shadow::wide_chunk() };
            crate::shadow::wide_each_scoped(self.refreshes.len(), grain, &|lo, hi| {
                let mut noops = 0u64;
                for (shadow, from, to) in &self.refreshes[lo..hi] {
                    if check_noop && shadow.nothing_new_with(ahead_snap, *from, *to - *from) {
                        noops += 1;
                        continue;
                    }
                    Self::update(shadow, *from, *to);
                }
                if noops > 0 {
                    FLUSHES[2].fetch_add(noops, Ordering::Relaxed);
                }
            });
            self.refreshes.clear();
        } else {
            let jobs: Vec<Box<dyn FnOnce() + Send>> = self
                .refreshes
                .drain(..)
                .map(|(shadow, from, to)| Box::new(move || Self::update(&shadow, from, to)) as Box<dyn FnOnce() + Send>)
                .collect();
            crate::shadow::wide_run(jobs);
        }
        let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
        PREPARING[0].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
    } else if check_noop {
        if !snapped {
            crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
        }
        let ahead_snap = &self.ahead_snap;
        let mut noops = 0u64;
        for (shadow, from, to) in &self.refreshes {
            if shadow.nothing_new_with(ahead_snap, *from, *to - *from) {
                noops += 1;
                continue;
            }
            Self::update(shadow, *from, *to);
        }
        if noops > 0 {
            FLUSHES[2].fetch_add(noops, Ordering::Relaxed);
        }
        self.refreshes.clear();
    } else {
        for (shadow, from, to) in self.refreshes.drain(..) {
            Self::update(&shadow, from, to);
        }
    }
    if many {
        AMONG[2].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    if ahead {
        crate::watch::ask_ahead_done();
    }
}
}
