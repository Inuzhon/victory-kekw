use super::*;

/// A worker: runs the next read of the most deserving queue.
pub(crate) fn work(scheduler: &'static Scheduler) {
    let mut lanes = scheduler.lock();
    loop {
        let Some(mut job) = lanes.start() else {
            lanes = scheduler.work.wait(lanes).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        drop(lanes);
        let started = std::time::Instant::now();
        if streaming::active() && let Some(submitted) = job.note.submitted {
            let queued = started.saturating_duration_since(submitted);
            streaming::peak(Peak::StorageQueueUs, queued.as_micros() as u64);
        }
        let traced = Traced::start(&job);
        let reading = victory_gpu::timeline::span("streaming: a request");
        // With `staging_next`, the staging goes back once the source is
        // read; the rest of the request still runs on this worker.
        let (staging, mut released) = (job.staging, false);
        let result = execute(&job.request, || {
            if staging > 0 && staging_next() {
                let mut lanes = scheduler.lock();
                lanes.staged -= staging;
                if std::mem::take(&mut lanes.starved) {
                    scheduler.work.notify_all();
                }
                released = true;
            }
        });
        if released {
            job.staging = 0;
        }
        reading.end();
        walls_request(&job.request, &result, started);
        stream_log::request(&job, started, &result);
        if let Some(traced) = traced {
            traced.end(&job, &result);
        }
        lanes = scheduler.lock();
        lanes.count(&job, started);
        lanes.finish(job, result);
        if std::mem::take(&mut lanes.starved) {
            scheduler.work.notify_all();
        }
        scheduler.finished.notify_all();
    }
}

/// Staging bytes a request holds while it runs: what it buffers between
/// the file and the destination. Raw reads go straight to their
/// destination, memory sources need none (as on the console).
pub(crate) fn staging_bytes(request: &Request) -> u64 {
    let buffered = request.options & (ZLIB | BCPACK | PAGE_DESTINATION) != 0;
    if buffered && request.options & MEMORY_SOURCE == 0 {
        u64::from(request.source_size)
    } else {
        0
    }
}

/// Ends a queue: what was not started is dropped, and this waits for the
/// reads already running (they write title memory).
pub(crate) fn close_lane(id: u64) {
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    lane.closed = true;
    lane.unsubmitted.clear();
    lane.reads.clear();
    lane.statuses.clear(); // releases their arrays and fences
    while lanes.lanes.get(&id).is_some_and(|l| !l.running.is_empty()) {
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    lanes.lanes.remove(&id);
    scheduler.finished.notify_all();
}

/// Fences are signalled on a thread of ours, in the order their turns come,
/// not under the scheduler's lock: a signal runs what GPU queues held behind
/// the fence.
pub(crate) fn signal_later(signal: Signal) {
    static LINE: OnceLock<std::sync::mpsc::Sender<Signal>> = OnceLock::new();
    let line = LINE.get_or_init(|| {
        let (line, signals) = std::sync::mpsc::channel::<Signal>();
        let _ = std::thread::Builder::new().name("dstorage signals".into()).spawn(move || {
            for signal in signals {
                // The reference goes with `signal`, once it has fired.
                signal.fire();
            }
        });
        line
    });
    // Without the thread the signal is dropped, and its reference with it.
    let _ = line.send(signal);
}

// Native attempts, rather than storage-job completions, trigger snapshots.
// Counter reads are approximate under concurrency and may include in-flight work.
pub(crate) fn log_native_completion() {
    let completed = NATIVE_READ_COMPLETED.fetch_add(1, Ordering::Relaxed) + 1;
    if matches!(completed, 1 | 16 | 64 | 256 | 1024 | 4096) || (completed >= 8192 && completed.is_multiple_of(8192)) {
        tracing::info!(native_completed_total = completed,
            native_attempts_total = NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed),
            native_successes_total = NATIVE_READ_SUCCESSES.load(Ordering::Relaxed),
            native_fallbacks_total = NATIVE_READ_FALLBACKS.load(Ordering::Relaxed),
            native_busy_total = NATIVE_READ_BUSY.load(Ordering::Relaxed),
            native_timeouts_total = NATIVE_READ_TIMEOUTS.load(Ordering::Relaxed),
            native_aborts_total = NATIVE_READ_ABORTS.load(Ordering::Relaxed),
            native_errors_total = NATIVE_READ_ERRORS.load(Ordering::Relaxed),
            guest_win32_reads_total = GUEST_WIN32_READS.load(Ordering::Relaxed),
            "dstorage: native completed-attempt snapshot");
    }
}

pub(crate) fn read_into(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    read_into_buffer(request, ReadBuffer::Guest(out))
}

pub(crate) fn read_into_owned(request: &Request, out: &mut Vec<u8>) -> Result<(), HRESULT> {
    read_into_buffer(request, ReadBuffer::Owned(out))
}

pub(crate) fn read_into_buffer(request: &Request, mut out: ReadBuffer<'_>) -> Result<(), HRESULT> {
    let _zone = victory_trace::tracy_zone!("DirectStorage source read");
    if request.source.is_null() {
        return Err(E_INVALIDARG);
    }
    if request.options & MEMORY_SOURCE != 0 {
        let bytes = out.slice();
        // SAFETY: the title's source holds `bytes.len()` bytes until completion.
        bytes.copy_from_slice(unsafe { std::slice::from_raw_parts(request.source.cast(), bytes.len()) });
        return Ok(());
    }
    // SAFETY: the queued request holds a reference to this file object.
    let file = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    let files = &file.files;
    let started = std::time::Instant::now();
    let (mut done, mut tries) = (0, 0);
    let len = out.slice().len();
    let result = loop {
        if done == len { break Ok(()); }
        let read = match &mut out {
            ReadBuffer::Guest(bytes) => {
                GUEST_WIN32_READS.fetch_add(1, Ordering::Relaxed);
                files.read_at(&mut bytes[done..], request.offset + done as u64)
            }
            ReadBuffer::Owned(bytes) => files.read_owned_at(bytes, done, request.offset + done as u64),
        };
        let error = match read {
            Ok(0) => break Err(END_OF_FILE),
            Ok(n) => { done += n; continue; }
            Err(error) => error,
        };
        tracing::warn!(%error, offset = request.offset, size = len, done, tries,
            "dstorage: a read of the file failed");
        if tries == READ_RETRIES { break Err(from_win32(&error)); }
        std::thread::sleep(std::time::Duration::from_millis(1 << tries));
        tries += 1;
        victory_gpu::kernel_will_write(out.slice().as_ptr() as usize + done, len - done);
    };
    if result.is_ok() && let Some(patch) = file.prompt_patch {
        patch.apply(request.offset, out.slice());
    }
    READING.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    result
}

/// Runs `fill` on the destination's first `len` bytes; `fill` returns how
/// many it produced. GPU-visible destinations are host memory like the
/// rest (GPU address = CPU address), so an address is written in place;
/// physical pages are too when they are consecutive pages of one
/// allocation, and otherwise go through a buffer.
pub(crate) fn into_destination(
    request: &Request,
    len: usize,
    mut fill: impl FnMut(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    let _zone = victory_trace::tracy_zone!("DirectStorage destination");
    if request.options & PAGE_DESTINATION == 0 {
        // Raw reads land through the kernel, which does not fault into the
        // GPU side's guard on title buffers; open them first, and until the
        // bytes are there.
        let writing = victory_gpu::kernel_writing(request.destination as usize, len);
        // SAFETY: the title's destination holds `destination_size` bytes, at
        // least `len`, and nothing else writes it until completion.
        let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
        let filled = fill(out).map(drop);
        drop(writing);
        // Again now that the bytes are there: a texture looked at in between
        // was uploaded without them (`xmem::pages_written`).
        if super::super::xmem::stream_notice() {
            victory_gpu::stream_memory_written(request.destination as usize, len, false);
        } else {
            victory_gpu::title_memory_written(request.destination as usize, len, false);
        }
        return filled;
    }
    let offset = (request.page_offset & 0xffff) as usize;
    let list = request.destination.cast();
    let mut pages = page_list(list, offset, len);
    // The title sees its destination through the pages its list names: if
    // it names others by the time the data is written, they get it as well.
    // (Said aloud: by the title's protocol a submitted request's list stays
    // as it is.)
    for _ in 0..3 {
        into_pages(&pages, offset, len, &mut fill)?;
        let now = read_list(list, offset, len);
        if now == pages || !super::super::xmem::pages_known(&now, offset, len) {
            break;
        }
        tracing::warn!(
            list = format_args!("{list:p}"),
            offset,
            len,
            first = pages.first(),
            first_now = now.first(),
            "dstorage: a destination's page list changed during the write; written to its new pages too"
        );
        pages = now;
    }
    Ok(())
}

/// Runs `fill` on `len` bytes of `pages`, from `offset` into the first.
pub(crate) fn into_pages(
    pages: &[usize],
    offset: usize,
    len: usize,
    mut fill: impl FnMut(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    // Consecutive pages of one allocation (the usual case): written in
    // place through one view.
    if let Some(mut window) = super::super::xmem::page_window(pages, offset, len) {
        let filled = fill(window.bytes()).map(drop);
        super::super::xmem::pages_written(pages, offset, len);
        return filled;
    }
    let mut data = Scratch::zeroed(len);
    let n = fill(&mut data)?;
    // A page the title has just made, or a view the host refuses for a moment (commit
    // or address space short while a load maps many at once), can come right a little
    // later: tried again before the request fails (`VICTORY_DSTORAGE_RETRIES`, default 12,
    // about 1.5 s in all).
    static RETRIES: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let retries = *RETRIES.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_RETRIES").ok().and_then(|v| v.parse().ok()).unwrap_or(12)
    });
    let mut written = super::super::xmem::write_physical(pages, offset, &data[..n]);
    let mut tries = 0;
    while !written && tries < retries {
        std::thread::sleep(std::time::Duration::from_millis((2u64 << tries.min(6)).min(128)));
        tries += 1;
        written = super::super::xmem::write_physical(pages, offset, &data[..n]);
    }
    if written {
        super::super::xmem::pages_written(pages, offset, n);
        if tries > 0 {
            tracing::info!(offset, len, tries, "dstorage: a destination's physical pages written after a retry");
        }
        Ok(())
    } else {
        let known = super::super::xmem::pages_known(pages, offset, len);
        tracing::warn!(known, last_error = std::io::Error::last_os_error().raw_os_error(), "dstorage: retries used up");
        // Said aloud: the title never reads a request's result
        // (it only polls for completion), so a destination left unwritten
        // is a model or texture that silently holds whatever its pages
        // held before.
        tracing::warn!(
            offset,
            len,
            pages = pages.len(),
            "dstorage: a destination's physical pages could not be written (unknown page or a host failure); its request fails"
        );
        Err(E_INVALIDARG)
    }
}

/// The page numbers `list` holds now, one per 64 KiB of destination.
pub(crate) fn read_list(list: *const usize, offset: usize, len: usize) -> Vec<usize> {
    (0..(offset + len).div_ceil(PAGE))
        // SAFETY: the title passes a page number per 64 KiB of
        // destination, which holds at least `len` bytes from `offset`;
        // it may be writing them.
        .map(|i| unsafe { list.add(i).read_volatile() })
        .collect()
}

/// The request's page numbers. A list is the part of the title's own page
/// table (one number per 64 KiB of its address range) that describes the
/// destination, filled in when the title submits the batch, so it is valid
/// here. It is only ever overwritten: an address the title unmapped keeps
/// the number of the page it had, which the title maps elsewhere soon after,
/// so a number the title owns says nothing about whether it is the right
/// one ([`half_submits`]). Page 0 does (an address never mapped yet): a list
/// with a page the title does not own is read again for a while, up to
/// 1.5 s; what it holds then is used as it is.
pub(crate) fn page_list(list: *const usize, offset: usize, len: usize) -> Vec<usize> {
    let mut pages = read_list(list, offset, len);
    if super::super::xmem::pages_known(&pages, offset, len) {
        return pages;
    }
    // Timed from here: what took long before was the lock on the page table
    // (which the title's mapping calls hold), not the list.
    let started = std::time::Instant::now();
    let mut known = false;
    while !known && started.elapsed().as_millis() < 1500 {
        std::thread::sleep(std::time::Duration::from_millis(1));
        pages = read_list(list, offset, len);
        known = super::super::xmem::pages_known(&pages, offset, len);
    }
    tracing::warn!(
        ms = started.elapsed().as_millis() as u64,
        known,
        "dstorage: a destination's page list was not filled in yet"
    );
    pages
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![hle_export!(DStorageGetFactory)],
    }
}


impl Traced {
pub(super) fn start(job: &Job) -> Option<Traced> {
    if trace() == 0 {
        return None;
    }
    let at_start = list_hash(&job.request);
    let pages = list_of(&job.request).unwrap_or_default();
    let (offset, len) = Traced::bytes(&job.request);
    {
        let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
        let writers = writers.get_or_insert_with(Writers::new);
        for (i, &page) in pages.iter().enumerate().filter(|(_, p)| **p != 0) {
            let from = offset.max(i * PAGE) - i * PAGE;
            let to = (offset + len).min((i + 1) * PAGE) - i * PAGE;
            let others = writers.entry(page).or_default();
            for &(other, a, b) in others.iter().filter(|&&(_, a, b)| a < to && from < b) {
                tracing::warn!(
                    page,
                    from,
                    to,
                    seq = job.seq,
                    other,
                    other_from = a,
                    other_to = b,
                    "dstorage trace: two running requests write the same bytes of a page"
                );
            }
            others.push((job.seq, from, to));
        }
    }
    let shown = super::super::xmem::pages_shown(&pages, offset, len);
    Some(Traced { pages, at_start, shown })
}

/// Where in its first page a request's destination starts, and its size.
pub(super) fn bytes(request: &Request) -> (usize, usize) {
    ((request.page_offset & 0xffff) as usize, request.destination_size as usize)
}

pub(super) fn end(self, job: &Job, result: &Result<(), HRESULT>) {
    let (offset, len) = Traced::bytes(&job.request);
    let at_end = list_hash(&job.request);
    let moved = super::super::xmem::pages_shown(&self.pages, offset, len) != self.shown;
    {
        let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
        let writers = writers.get_or_insert_with(Writers::new);
        for page in &self.pages {
            if let Some(others) = writers.get_mut(page) {
                others.retain(|w| w.0 != job.seq);
                if others.is_empty() {
                    writers.remove(page);
                }
            }
        }
    }
    let note = &job.note;
    // A request of the title's submit: its list is filled in by then,
    // and stays.
    let late = note.at_submit != self.at_start || self.at_start != at_end;
    if trace() < 2 && !late && !moved && !note.early && result.is_ok() {
        return;
    }
    let since = |t: Option<std::time::Instant>| t.map_or(0, |t| t.elapsed().as_millis() as u64);
    tracing::info!(
        seq = job.seq,
        queue = job.lane,
        early = note.early,
        list = format_args!("{:p}", job.request.destination),
        page_offset = job.request.page_offset,
        size = len,
        enqueued_ms_ago = since(note.enqueued),
        submitted_ms_ago = since(note.submitted),
        at_enqueue = format_args!("{:016x}", note.at_enqueue),
        at_submit = format_args!("{:016x}", note.at_submit),
        at_start = format_args!("{:016x}", self.at_start),
        at_end = format_args!("{at_end:016x}"),
        list_changed_late = late,
        mapping_changed = moved,
        first_page = self.pages.first().copied().unwrap_or(0),
        ok = result.is_ok(),
        "dstorage trace: a request"
    );
}
}


impl Scratch {
/// `len` zero bytes.
pub(super) fn zeroed(len: usize) -> Scratch {
    if !buffers_on() || len > SPARE_MAX {
        return Scratch { bytes: vec![0; len], keep: false };
    }
    let spare = SPARE.with_borrow_mut(|spare| {
        let spare = &mut spare.0;
        let best = (0..spare.len()).filter(|&i| spare[i].capacity() >= len).min_by_key(|&i| spare[i].capacity());
        best.map(|i| spare.swap_remove(i))
    });
    if let Some(bytes) = &spare {
        scratch_left(&KEPT, bytes.capacity() as u64);
    }
    let mut bytes = if let Some(mut bytes) = spare {
        bytes.clear();
        bytes
    } else {
        // Room for the next larger request too.
        Vec::with_capacity(len.next_power_of_two().clamp(64 << 10, SPARE_MAX))
    };
    bytes.resize(len, 0);
    Scratch { bytes, keep: true }
}

pub(super) fn truncate(&mut self, len: usize) {
    self.bytes.truncate(len);
}
}
