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
