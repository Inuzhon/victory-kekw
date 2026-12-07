use super::*;

#[cfg(test)]
pub fn use_decoded_cache(dir: std::path::PathBuf) {
    disk_cache::open(dir);
}

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if [FACTORY, FACTORY_X, FACTORY_X1].contains(&iid) => {
            put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast())
        }
        iid => {
            tracing::warn!(iid = ?iid.map(Guid::to_string), "DStorageGetFactory: unknown interface");
            no_interface(out)
        }
    }
}

/// A failed `QueryInterface`: `*out` null, as COM callers expect.
pub(crate) fn no_interface(out: Out) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    E_NOINTERFACE
}

/// The factory's `QueryInterface`: itself for `IUnknown` and the factory's
/// id. (The ids of the factory's older levels are not public.)
pub(crate) extern "system" fn query_factory(this: Factory, iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY || iid == IUNKNOWN => put(out, this.cast_mut().cast()),
        _ => no_interface(out),
    }
}

/// `QueryInterface` of our other objects: itself, with a reference, for
/// `IUnknown`. (Their interface ids are not public.)
pub(crate) extern "system" fn query_instance<T>(this: *const Instance<T>, iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: as above.
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == IUNKNOWN => {
            add_ref_instance(this);
            put(out, this.cast_mut().cast())
        }
        _ => no_interface(out),
    }
}

pub(crate) extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    // SAFETY: an instance we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

pub(crate) extern "system" fn release<T>(this: *mut Instance<T>) -> u32 {
    // SAFETY: as above.
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference; created by `Instance::create`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

pub(crate) fn iid_text(iid: *const Guid) -> String {
    // SAFETY: the title passes a GUID (null tolerated).
    unsafe { iid.as_ref() }.map_or_else(|| "null".into(), Guid::to_string)
}

/// `HRESULT_FROM_WIN32` of a host error.
pub(crate) fn from_win32(error: &std::io::Error) -> HRESULT {
    error
        .raw_os_error()
        .map_or(E_INVALIDARG, |e| (0x8007_0000 | (e as u32 & 0xffff)) as i32)
}

/// Opens `path` for reading; the file object owns the handle.
pub(crate) extern "system" fn open_file(_: Factory, path: *const u16, iid: *const Guid, out: Out) -> HRESULT {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    if path.is_null() {
        return E_INVALIDARG;
    }
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: the title passes a NUL-terminated path.
    let name = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(path, len))
    };
    if handle as isize == -1 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = name, %error, "dstorage: opening a file failed");
        return from_win32(&error);
    }
    let kept = name.clone();
    tracing::info!(path = name, iid = iid_text(iid), "dstorage: file opened");
    // SAFETY: a handle we just opened and nobody else owns.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    let prompt_patch = prompt_patch::for_file(&kept, &file);
    let model_archive = model_patches::for_file(&kept, &file);
    let disk_identity = if prompt_patch.is_none() { disk_cache::file_id(&file, &kept) } else { None };
    let files = Files::new(file, Io::chosen());
    let path = kept.encode_utf16().collect();
    let file = File { files, path, name: kept.clone(), prompt_patch, model_archive, disk_identity };
    let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), file);
    if stream_log::on() {
        stream_log::line(format_args!("F\t{:x}\t{kept}", file as usize));
    }
    WALLS_FILES.lock().unwrap_or_else(|e| e.into_inner()).push((file as usize, kept));
    put(out, file)
}

/// `(capacity, name, iid, out)`.
pub(crate) extern "system" fn create_status_array(
    _: Factory,
    capacity: u32,
    name: *const c_char,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    tracing::info!(
        capacity,
        name = text(name),
        iid = iid_text(iid),
        "dstorage: status array"
    );
    let entries = (0..capacity).map(|_| AtomicI32::new(S_OK)).collect();
    let written = (0..capacity).map(|_| AtomicU64::new(0)).collect();
    let array = Instance::create(
        Object::new("dstorage status array", &STATUS_VTABLE),
        StatusArray { entries, written },
    );
    put(out, array)
}

/// `CreateQueue` (0x18): a `DSTORAGE_QUEUE_DESC`, 0x18 bytes, which has no
/// options, so the queue submits itself once half full.
pub(crate) extern "system" fn create_queue_without_options(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes a description; only the fields it has are
    // read, each in place.
    let desc = unsafe {
        QueueDesc {
            source_type: (&raw const (*desc).source_type).read(),
            capacity: (&raw const (*desc).capacity).read(),
            priority: (&raw const (*desc).priority).read(),
            name: (&raw const (*desc).name).read(),
            options: 0,
        }
    };
    new_queue(desc, iid, out)
}

/// `CreateQueue1` (0x50): a `DSTORAGE_QUEUE_DESC1`.
pub(crate) extern "system" fn create_queue(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    new_queue(desc, iid, out)
}

pub(crate) fn new_queue(desc: QueueDesc, iid: *const Guid, out: Out) -> HRESULT {
    let name = text(desc.name);
    let auto_submit = desc.options & AUTO_SUBMIT_DISABLED == 0;
    tracing::info!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name,
        options = desc.options,
        auto_submit,
        iid = iid_text(iid),
        "dstorage: queue"
    );
    let Some(scheduler) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let mut lanes = scheduler.lock();
    let id = lanes.next_id;
    lanes.next_id += 1;
    // An unnamed manual-reset event, reset when the record is retrieved.
    // SAFETY: plain event creation.
    let error_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) } as usize;
    let mut lane = Lane::new(desc.priority, desc.capacity);
    lane.error_event = error_event;
    lane.auto_submit = auto_submit;
    lanes.lanes.insert(id, lane);
    drop(lanes);
    let queue = Queue {
        id,
        desc,
        error_event,
    };
    put(
        out,
        Instance::create(Object::new("dstorage queue", &QUEUE_VTABLE), queue),
    )
}

/// The console pins its workers; ours are the host's to place.
pub(crate) extern "system" fn set_cpu_affinity(_: Factory, affinity: u64) -> HRESULT {
    tracing::debug!(affinity = format_args!("{affinity:#x}"), "dstorage: CPU affinity (not applied)");
    S_OK
}

pub(crate) extern "system" fn set_debug_flags(_: Factory, flags: u32) {
    tracing::debug!(flags = format_args!("{flags:#x}"), "dstorage: debug flags (not applied)");
}

/// `DSTORAGE_STATS`: 0x100 bytes of counters, all zero here.
// shortcut: no counters are kept; count opened files and requests if a
// title shows them.
pub(crate) extern "system" fn get_stats(_: Factory, out: *mut [u8; 0x100]) {
    if !out.is_null() {
        // SAFETY: the title passes room for the structure.
        unsafe { out.write([0; 0x100]) };
    }
}

/// The title asks for 32 MiB and stops if this fails. Give PC worker threads
/// enough staging headroom (default 256 MiB) so multi-MB RPF chunks don't
/// starve the remaining cores.
pub(crate) extern "system" fn set_staging_buffer_size(_: Factory, size: u32) -> HRESULT {
    static FLOOR_MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let floor = *FLOOR_MB.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_STAGING_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(256)
    }) << 20;
    tracing::info!(size, floor, "dstorage: staging buffer size");
    if let Some(scheduler) = scheduler() {
        scheduler.lock().staging = u64::from(size).max(floor);
    }
    S_OK
}

/// `VICTORY_DSTORAGE_STAGING_NEXT=1` (off by default): a head read that
/// does not fit in staging lets the next lane by weight whose head fits
/// start instead of holding every worker back, and a request gives its
/// staging back once its source is read, not when it is done.
pub(crate) fn staging_next() -> bool {
    static NEXT: OnceLock<bool> = OnceLock::new();
    *NEXT.get_or_init(|| {
        let on = std::env::var("VICTORY_DSTORAGE_STAGING_NEXT").is_ok_and(|v| v.trim() == "1");
        tracing::info!(on, "dstorage: other lanes past a full staging (VICTORY_DSTORAGE_STAGING_NEXT)");
        on
    })
}

pub(crate) fn text(name: *const c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated name from the title.
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}


impl<T> Instance<T> {
pub(super) fn create(base: Object, state: T) -> *mut c_void {
    Box::into_raw(Box::new(Instance {
        base,
        refs: AtomicU32::new(1),
        state,
    }))
    .cast()
}
}
