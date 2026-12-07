use super::*;

pub(crate) extern "system" fn enqueue_request(this: QueueRef, request: *const Request) {
    // SAFETY: the title passes its request (null tolerated).
    let Some(&request) = (unsafe { request.as_ref() }) else {
        return;
    };
    let note = Note::enqueued(&request);
    queue(this, Command::Read(Read::new(request, note)));
}

pub(crate) extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    // SAFETY: the title passes an array we created (null tolerated).
    let Some(entries) = (unsafe { array.as_ref() }).map(|a| &a.state.entries) else {
        return;
    };
    let Some(entry) = entries.get(index as usize) else {
        tracing::warn!(index, "dstorage: status entry out of range");
        return;
    };
    entry.store(E_PENDING, Ordering::Release);
    add_ref_instance(array);
    let enqueued = stream_log::now();
    queue(this, Command::Status(Status { array, index, enqueued }));
}

/// Whether a queue submits itself once half of it is enqueued
/// (`VICTORY_DSTORAGE_HALF=1`), as DirectStorage for the PC does and as ours
/// did. The title's batches (up to 4,095 requests, in queues of 4,159) hold
/// more than half now and then, and it maps the pages they go to and fills
/// in their page lists in its own submit, after it has enqueued them all
/// (image +0xe88f0: the batch's mapping list first, at +0xf2c470, which
/// writes the page lists at +0x55aa6a0; then the status entry; then our
/// submit). So 2,079 requests, three or four times a load, ran on lists of
/// page 0, or, worse, of the pages the addresses had shown before: their
/// data went into whatever those pages belonged to by then, and the pages it
/// was for stayed as they were.
pub(crate) fn half_submits() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DSTORAGE_HALF").is_some_and(|v| v == "1"))
}

/// Adds a command to the queue; blocks while the queue is full. A queue
/// that is full of commands nobody submitted submits itself, since nothing
/// else could make room.
pub(crate) fn queue(this: QueueRef, command: Command) {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let full = stuck::on().then(std::time::Instant::now);
    loop {
        let Some(lane) = lanes.lanes.get(&id).filter(|l| !l.closed) else {
            return; // closed: the command drops its reference
        };
        // One slot stays free, as the console's count of empty slots says.
        if lane.entries() + 1 < lane.capacity.max(2) {
            break;
        }
        if !lane.unsubmitted.is_empty() && lane.reads.is_empty() && lane.running.is_empty() {
            tracing::warn!(
                queue = id,
                commands = lane.unsubmitted.len(),
                "dstorage: a queue full of commands that are not submitted submits itself"
            );
            lanes.submit(id, true);
            scheduler.work.notify_all();
            continue;
        }
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    if let Some(ms) = full.map(|t| t.elapsed().as_millis() as u64).filter(|&ms| ms >= stuck::limit()) {
        tracing::warn!(queue = id, ms, "dstorage stuck: an enqueue waited for room in a full queue");
    }
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    lane.unsubmitted.push(command);
    let auto = half_submits() || lane.auto_submit;
    if auto && lane.unsubmitted.len() >= (lane.capacity / 2).max(1) {
        lanes.submit(id, true);
        scheduler.work.notify_all();
    }
}

/// The title's submit, where its page lists become valid ([`half_submits`]):
/// the pages are mapped just before, also those under addresses without a
/// list (memory only the CPU sees).
pub(crate) extern "system" fn submit(this: QueueRef) {
    let _called = victory_gpu::timeline::span("the title's DirectStorage Submit");
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let pending = lanes.lanes.get(&id).map_or(0, |l| l.unsubmitted.len());
    tracing::debug!(commands = pending, "dstorage: submit");
    lanes.submit(id, false);
    scheduler.work.notify_all();
}

/// Ends the queue whatever its reference count: what was not started never
/// completes, and this returns once the reads already running have
/// finished. The title calls this, not `Release`.
pub(crate) extern "system" fn close(this: QueueRef) {
    // SAFETY: as above.
    close_lane(unsafe { &*this }.state.id);
}

/// `EnqueueSignal`: sets the fence to `value` once every read enqueued
/// before has finished.
pub(crate) extern "system" fn enqueue_signal(this: QueueRef, fence: *mut c_void, value: u64) {
    if fence.is_null() {
        return;
    }
    queue(this, Command::Signal(Signal::new(fence, value)));
}

/// `EnqueueSetEvent`: sets the event once every read enqueued before has
/// finished.
pub(crate) extern "system" fn enqueue_set_event(this: QueueRef, event: HANDLE) {
    if event.is_null() {
        return;
    }
    queue(this, Command::Event(event as usize));
}

/// `CancelRequestsWithTag`.
// shortcut: nothing is cancelled; the requests run and complete as usual,
// which the console allows for requests already started. Drop the matching
// unstarted reads (failing them with E_ABORT) if a title waits on a cancel.
pub(crate) extern "system" fn cancel_with_tag(_: QueueRef, mask: u64, value: u64) {
    tracing::warn!(
        mask = format_args!("{mask:#x}"),
        value = format_args!("{value:#x}"),
        "dstorage: cancel by tag (the requests run to completion)"
    );
}

/// `GetErrorEvent`: the queue's event, set when one of its requests fails
/// ([`Lane::failed`]). Whether it resets itself is not known;
/// ours stays set until the record is retrieved, so a title that waits on
/// it and then retrieves, or polls it, sees each failure once.
pub(crate) extern "system" fn error_event(this: QueueRef) -> HANDLE {
    // SAFETY: a queue we created and the title still holds.
    unsafe { &*this }.state.error_event as HANDLE
}

/// `RetrieveErrorRecord`: the failures since the last call, how many and
/// the first in enqueue order, then none again (the event reset).
pub(crate) extern "system" fn error_record(this: QueueRef, out: *mut ErrorRecord) {
    if out.is_null() {
        return;
    }
    // SAFETY: as above.
    let queue = &unsafe { &*this }.state;
    let (count, first) = scheduler()
        .and_then(|s| {
            let mut lanes = s.lock();
            let lane = lanes.lanes.get_mut(&queue.id)?;
            if lane.error_event != 0 {
                // SAFETY: the queue's own event; under the lock, so a failure
                // now sets it again.
                unsafe { ResetEvent(lane.error_event as HANDLE) };
            }
            Some(std::mem::take(&mut lane.errors))
        })
        .unwrap_or_default();
    let mut record = first.map_or_else(ErrorRecord::none, |(_, r)| *r);
    record.failure_count = count;
    if count > 0 {
        tracing::warn!(
            count,
            hr = format_args!("{:#010x}", record.hresult as u32),
            "dstorage: the title retrieves its queue's failures"
        );
    }
    // SAFETY: checked non-null; the title passes room for the record.
    unsafe { out.write_unaligned(record) };
}

/// The queue's description and room, as `Query`/`Query1` report them:
/// the empty slots (one stays free) and the entries until it submits itself
/// (when full, if its options turned that off).
pub(crate) fn queue_info(this: QueueRef) -> (QueueDesc, u16, u16) {
    // SAFETY: a queue we created and the title still holds.
    let queue = &unsafe { &*this }.state;
    let (mut empty, mut until) = (0, 0);
    if let Some(scheduler) = scheduler()
        && let Some(lane) = scheduler.lock().lanes.get(&queue.id)
    {
        empty = lane.capacity.max(2).saturating_sub(lane.entries() + 1);
        until = if lane.auto_submit || half_submits() {
            (lane.capacity / 2).max(1).saturating_sub(lane.unsubmitted.len())
        } else {
            empty + 1
        };
    }
    let clamp = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
    (queue.desc, clamp(empty), clamp(until))
}

/// `Query`: `DSTORAGE_QUEUE_INFO` (a `DSTORAGE_QUEUE_DESC`, then the two
/// counts at 0x18 and 0x1a).
pub(crate) extern "system" fn query(this: QueueRef, out: *mut u8) {
    if out.is_null() {
        return;
    }
    let (desc, empty, until) = queue_info(this);
    // SAFETY: the title passes room for the 0x20-byte structure.
    unsafe {
        out.cast::<u64>().write(desc.source_type);
        out.add(8).cast::<u16>().write(desc.capacity);
        out.add(10).cast::<i8>().write(desc.priority);
        out.add(16).cast::<*const c_char>().write(desc.name);
        out.add(0x18).cast::<u16>().write(empty);
        out.add(0x1a).cast::<u16>().write(until);
    }
}

/// `Query1`: `DSTORAGE_QUEUE_INFO1` (a `DSTORAGE_QUEUE_DESC1`, then the two
/// counts at 0x20 and 0x22).
pub(crate) extern "system" fn query1(this: QueueRef, out: *mut u8) {
    if out.is_null() {
        return;
    }
    let (desc, empty, until) = queue_info(this);
    // SAFETY: the title passes room for the 0x28-byte structure.
    unsafe {
        out.cast::<QueueDesc>().write_unaligned(desc);
        out.add(0x20).cast::<u16>().write(empty);
        out.add(0x22).cast::<u16>().write(until);
    }
}

/// Reads, inflates and/or unpacks, and writes one request.
/// `landed` is called once the source of a decoded read is read.
pub(crate) fn execute(request: &Request, landed: impl FnOnce()) -> Result<(), HRESULT> {
    let _zone = victory_trace::tracy_zone!("DirectStorage request");
    let options = request.options;
    let fail = |hr: HRESULT, why: &str| {
        tracing::warn!(
            options = format_args!("{options:#x}"),
            offset = request.offset,
            source_size = request.source_size,
            destination_size = request.destination_size,
            intermediate_size = request.intermediate_size,
            tag = request.tag,
            name = text(request.name),
            path = source_path(request),
            hr = format_args!("{:#010x}", hr as u32),
            "dstorage: request failed: {why}"
        );
        hr
    };
    if options & !(ZLIB | BCPACK | PAGE_DESTINATION | MEMORY_SOURCE) != 0 {
        return Err(fail(E_NOTIMPL, "unsupported options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err(fail(E_INVALIDARG, "no source or destination"));
    }
    let bc = ((options & BCPACK) >> 1) as u8;
    let size = request.destination_size as usize;
    let compressed = options & (ZLIB | BCPACK) != 0;
    if !compressed && request.source_size > request.destination_size {
        return Err(fail(E_INVALIDARG, "source larger than destination"));
    }
    if options & MEMORY_SOURCE == 0 && bc == 0 {
        // SAFETY: this is a file-source request with a non-null held file instance.
        let file = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
        if let Some(bytes) = file.model_archive.as_ref().and_then(|archive| archive.replacement(request)) {
            landed();
            return into_destination(request, bytes.len(), |out| {
                out.copy_from_slice(bytes);
                Ok(bytes.len())
            }).map_err(|hr| fail(hr, "copying model replacement"));
        }
    }
    if !compressed {
        let size = request.source_size as usize;
        return into_destination(request, size, |out| read_into(request, out).map(|()| size))
            .map_err(|hr| fail(hr, "copying"));
    }
    let tables = if bc != 0 { Some(bcpack_tables()?) } else { None };
    let access = cache::access(request);
    let copy = |bytes: &[u8]| into_destination(request, size, |out| {
        out[..bytes.len()].copy_from_slice(bytes);
        Ok(bytes.len())
    });
    if let cache::Access::Hit(bytes) = &access {
        return copy(bytes);
    }
    let source = read_source(request).map_err(|hr| fail(hr, "reading the source"))?;
    landed();
    if request.options & MEMORY_SOURCE == 0 {
        streaming::add(Count::FileDecodes, 1);
    }
    // The console's order: zlib first, then BCPack.
    let source = if bc != 0 && options & ZLIB != 0 {
        let mut packed = Scratch::zeroed(request.intermediate_size as usize);
        let n = inflate(&source, &mut packed).map_err(|hr| fail(hr, "zlib"))?;
        packed.truncate(n);
        Held::Scratch(packed)
    } else {
        source
    };
    let decode = |out: &mut [u8]| match tables {
        Some(tables) => {
            let _zone = victory_trace::tracy_zone!("DirectStorage BCPack decode");
            bcpack::decode(bc, &source, out, tables)
                .map(|()| out.len())
                .map_err(|e| fail(INVALID_DATA, &e.to_string()))
        }
        None => inflate(&source, out).map_err(|hr| fail(hr, "zlib")),
    };
    if let cache::Access::Store(admission) = access {
        let mut bytes = vec![0; size];
        let n = decode(&mut bytes)?;
        bytes.truncate(n);
        copy(&bytes)?;
        cache::store(admission, bytes);
    } else {
        into_destination(request, size, decode)?;
    }
    tracing::trace!(
        options = format_args!("{options:#x}"),
        offset = request.offset,
        size,
        "dstorage: request done"
    );
    Ok(())
}


impl ErrorRecord {
/// No failure: a zero count and no command.
pub(super) fn none() -> ErrorRecord {
    // SAFETY: plain data; zero (null pointers) is a valid value.
    let mut record: ErrorRecord = unsafe { std::mem::zeroed() };
    record.command_type = COMMAND_NONE;
    record
}

/// The record of a failed request, read while it has not completed:
/// its name and file are still the title's to read.
pub(super) fn of(request: &Request, hresult: HRESULT) -> ErrorRecord {
    let mut record = ErrorRecord {
        hresult,
        command_type: COMMAND_REQUEST,
        options: request.options,
        destination: request.destination,
        destination_size: request.destination_size,
        source_size: request.source_size,
        tag: request.tag,
        ..ErrorRecord::none()
    };
    if request.options & MEMORY_SOURCE != 0 {
        record.source = request.source;
    } else if !request.source.is_null() {
        // SAFETY: a file object we created; the title keeps it open.
        let file = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
        let path = &file.path;
        let n = path.len().min(record.filename.len() - 1);
        record.filename[..n].copy_from_slice(&path[..n]);
        record.file_offset = request.offset;
    }
    if !request.name.is_null() {
        // SAFETY: the title's NUL-terminated name, valid until completion.
        let name = unsafe { CStr::from_ptr(request.name) }.to_bytes();
        let n = name.len().min(record.name.len() - 1);
        record.name[..n].copy_from_slice(&name[..n]);
    }
    record
}
}
