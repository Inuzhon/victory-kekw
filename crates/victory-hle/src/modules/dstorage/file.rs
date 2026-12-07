use super::*;

pub(crate) fn file_information(file: &std::fs::File) -> Option<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};

    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the File owns the live handle and information is writable.
    (unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } != 0).then_some(information)
}

/// The path of the file `request` reads from; empty for a request whose
/// source is memory. A request that fails says it (#812: every chunk of two
/// entries failed, and only the order of the log said which archive).
pub(crate) fn source_path(request: &Request) -> &str {
    if request.options & MEMORY_SOURCE != 0 || request.source.is_null() {
        return "";
    }
    // SAFETY: a file object we created; the title keeps it open.
    &unsafe { &*request.source.cast::<Instance<File>>() }.state.name
}

/// A number for this thread: 0 for the first that asks, and so on.
pub(crate) fn this_thread() -> usize {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    thread_local! {
        static NUMBER: usize = NEXT.fetch_add(1, Ordering::Relaxed) as usize;
    }
    NUMBER.with(|n| *n)
}

/// Another handle to `file`, for reading; `None` if the host gives none
/// (then the first one is used).
///
/// It shares writing and deleting as well as reading, although it only
/// reads. A new handle must share every access another open handle to the
/// file already has, so one that shared reading alone was refused (os error
/// 32, a sharing violation) whenever the title also held its archive open
/// for writing, or with delete access. The workers then read that file
/// through the one first handle, one read at a time: in one session 10 such
/// refusals with reading shared, and 11 more with reading and writing.
pub(crate) fn reopen(file: &std::fs::File, flags: u32) -> Option<std::fs::File> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, ReOpenFile};
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    // SAFETY: a file we hold open.
    let handle = unsafe { ReOpenFile(file.as_raw_handle(), GENERIC_READ, share, flags) };
    if handle == INVALID_HANDLE_VALUE {
        tracing::warn!(error = %std::io::Error::last_os_error(), flags, "dstorage: a file could not be opened again");
        return None;
    }
    // SAFETY: a handle just opened, ours alone.
    Some(unsafe { std::fs::File::from_raw_handle(handle) })
}

/// A read through a handle opened for overlapped reads, waited for.
pub(crate) fn read_overlapped(file: &std::fs::File, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_HANDLE_EOF, ERROR_IO_PENDING, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::CreateEventW;
    /// Set when this thread's read is done.
    struct Event(HANDLE);
    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: our own event.
            unsafe { CloseHandle(self.0) };
        }
    }
    thread_local! {
        static DONE: Event =
            // SAFETY: a plain manual-reset event.
            Event(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) });
    }
    DONE.with(|done| {
        if done.0.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mut overlapped = OVERLAPPED { hEvent: done.0, ..Default::default() };
        overlapped.Anonymous.Anonymous.Offset = offset as u32;
        overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        let len = out.len().min(1 << 30) as u32;
        let mut n = 0;
        // SAFETY: `out` and `overlapped` stay until the read is done, which
        // is waited for.
        let mut read = unsafe {
            ReadFile(file.as_raw_handle(), out.as_mut_ptr(), len, std::ptr::null_mut(), &mut overlapped)
        } != 0;
        let mut error = std::io::Error::last_os_error();
        if read || error.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
            // SAFETY: as above.
            read = unsafe { GetOverlappedResult(file.as_raw_handle(), &overlapped, &mut n, 1) } != 0;
            error = std::io::Error::last_os_error();
        }
        match error.raw_os_error() {
            _ if read => Ok(n as usize),
            Some(code) if code == ERROR_HANDLE_EOF as i32 => Ok(0),
            _ => Err(error),
        }
    })
}

/// A read past the file cache: of the whole sectors around the bytes, into
/// a buffer of this thread's, unless `out` takes them as they are.
pub(crate) fn read_direct(file: &std::fs::File, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    /// Every disk's sectors are at most this; offsets, sizes and addresses
    /// are multiples of it.
    const SECTOR: usize = 4096;
    /// Read at a time.
    const MOST: usize = 1 << 20;
    let sector = SECTOR as u64;
    if offset.is_multiple_of(sector) && out.len().is_multiple_of(SECTOR) && (out.as_ptr() as usize).is_multiple_of(SECTOR) {
        return read_overlapped(file, out, offset);
    }
    thread_local! {
        static BUFFER: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0; MOST + SECTOR]);
    }
    BUFFER.with_borrow_mut(|buffer| {
        let skip = buffer.as_ptr().align_offset(SECTOR);
        let before = (offset % sector) as usize;
        let len = (before + out.len()).next_multiple_of(SECTOR).min(MOST);
        let aligned = &mut buffer[skip..skip + len];
        let read = read_overlapped(file, aligned, offset - before as u64)?;
        let n = read.saturating_sub(before).min(out.len());
        out[..n].copy_from_slice(&aligned[before..before + n]);
        Ok(n)
    })
}

/// `IDStorageFileX::Close`: the file may not be used in requests after it.
/// Reads already running hold it, so the handles close with the last
/// reference instead.
pub(crate) extern "system" fn close_file(_: FileRef) {
    tracing::debug!("dstorage: file closed by the title (handles kept until released)");
}

/// `IDStorageFileX::GetHandle`: a new handle to the file (read access,
/// read sharing), which the title closes with `CloseHandle`.
pub(crate) extern "system" fn file_handle(this: FileRef) -> HANDLE {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a file we created and the title still holds.
    let first = unsafe { &*this }.state.files.first.as_raw_handle();
    let mut out: HANDLE = std::ptr::null_mut();
    // SAFETY: our own handle, duplicated within our process.
    let ok = unsafe {
        DuplicateHandle(GetCurrentProcess(), first, GetCurrentProcess(), &mut out, 0, 0, DUPLICATE_SAME_ACCESS)
    };
    if ok == 0 {
        tracing::warn!(error = %std::io::Error::last_os_error(), "dstorage: GetHandle failed");
        return std::ptr::null_mut();
    }
    out
}

/// The result of the requests before entry `index`: pending, the first
/// failure, or success.
pub(crate) extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    // SAFETY: an array we created and the title still holds.
    let entries = &unsafe { &*this }.state.entries;
    entries
        .get(index as usize)
        .map_or(E_INVALIDARG, |e| e.load(Ordering::Acquire))
}

/// The title polls this (entry 0, a `Sleep(1)` loop) and never
/// reads the result itself.
pub(crate) extern "system" fn is_complete(this: Array, index: u32) -> bool {
    let mut done = status_result(this, index) != E_PENDING;
    if !done && poll_wait() > 0 {
        done = wait_written(this, index, poll_wait());
    }
    if done && stream_log::on() {
        // SAFETY: as above.
        let written = &unsafe { &*this }.state.written;
        if let Some(at) = written.get(index as usize).map(|w| w.swap(0, Ordering::Relaxed)).filter(|&at| at != 0) {
            stream_log::line(format_args!("P\t{:x}\t{at}\t{}", this as usize, stream_log::now()));
        }
    }
    done
}

/// `VICTORY_DSTORAGE_POLL_WAIT_US=<n>` (0 by default, off; at most 2000):
/// a poll of a pending entry waits up to n us for it to be written, so a
/// batch that lands just after the poll is seen now and not a `Sleep(1)`
/// later, when the title asks again.
pub(crate) fn poll_wait() -> u64 {
    static WAIT: OnceLock<u64> = OnceLock::new();
    *WAIT.get_or_init(|| {
        let us = std::env::var("VICTORY_DSTORAGE_POLL_WAIT_US")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0)
            .min(2000);
        tracing::info!(us, "dstorage: a pending status poll waits (VICTORY_DSTORAGE_POLL_WAIT_US)");
        us
    })
}

pub(crate) fn wake_pollers() {
    // Taken first, so a poll between its check and its wait is not missed.
    drop(WRITTEN.0.lock());
    WRITTEN.1.notify_all();
}

/// Waits up to `us` microseconds for entry `index` to be written; whether it was.
pub(crate) fn wait_written(this: Array, index: u32, us: u64) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_micros(us);
    let mut guard = WRITTEN.0.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if status_result(this, index) != E_PENDING {
            return true;
        }
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        guard = WRITTEN.1.wait_timeout(guard, left).unwrap_or_else(|e| e.into_inner()).0;
    }
}


impl Io {
pub(super) fn chosen() -> Io {
    static CHOSEN: OnceLock<Io> = OnceLock::new();
    *CHOSEN.get_or_init(|| {
        let io = match std::env::var("VICTORY_DSTORAGE_IO").as_deref().map(str::trim) {
            Ok("one") => Io::One,
            Ok("handles") => Io::Handles,
            Ok("overlapped") => Io::Overlapped,
            Ok("direct") => Io::Direct,
            Ok("windows") => Io::Windows,
            _ => Io::DEFAULT,
        };
        tracing::info!(?io, "dstorage: how files are read (VICTORY_DSTORAGE_IO)");
        io
    })
}
}


impl Files {
pub(super) fn new(first: std::fs::File, io: Io) -> Files {
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    let others = match io {
        Io::One => 0,
        Io::Overlapped => 1,
        Io::Handles | Io::Direct | Io::Windows => workers,
    };
    static NEXT: AtomicU64 = AtomicU64::new(1);
    Files {
        generation: NEXT.fetch_add(1, Ordering::Relaxed),
        first,
        others: (0..others).map(|_| OnceLock::new()).collect(),
        io,
        native: OnceLock::new(),
    }
}

#[cfg(test)]
pub(super) fn open_for_test(path: &str, io: Io) -> Files {
    Files::new(std::fs::File::open(path).unwrap(), io)
}

/// Only Vec-owned host staging may be passed to the native bridge.
pub(super) fn read_owned_at(&self, out: &mut [u8], done: usize, offset: u64) -> std::io::Result<usize> {
    // Match the bridge's per-request staging cap. Route larger reads
    // straight to Win32 instead of logging a native allocation failure.
    const MAX_NATIVE_REQUEST: usize = 16 * 1024 * 1024;
    let remaining = &mut out[done..];
    if self.io == Io::Windows && remaining.len() > MAX_NATIVE_REQUEST {
        static ANNOUNCED: AtomicBool = AtomicBool::new(false);
        if !ANNOUNCED.swap(true, Ordering::Relaxed) {
            tracing::info!(size = remaining.len(), max = MAX_NATIVE_REQUEST,
                "dstorage: staging request exceeds native limit; using Win32");
        }
        return self.read_at(remaining, offset);
    }
    let native = if self.io == Io::Windows {
        self.native.get_or_init(|| {
            let native = native_dstorage::NativeFile::open(&self.first);
            if native.is_none() {
                static WARNED: AtomicBool = AtomicBool::new(false);
                if !WARNED.swap(true, Ordering::Relaxed) {
                    tracing::warn!("dstorage: native bridge unavailable; using Win32 reads");
                }
            } else {
                static ANNOUNCED: AtomicBool = AtomicBool::new(false);
                if !ANNOUNCED.swap(true, Ordering::Relaxed) {
                    if let Some((slots, wait_ms, staging_bytes)) = native.as_ref().and_then(|file| file.limits()) {
                        tracing::info!(slots, wait_ms, staging_bytes,
                            "dstorage: native bridge initialized for owned compressed-source staging; raw guest reads remain Win32");
                    } else {
                        tracing::info!("dstorage: native bridge initialized; effective limits unavailable from this bridge");
                    }
                }
            }
            native
        }).as_ref()
    } else { None };
    if let Some(native) = native {
        NATIVE_READ_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        match native.read(remaining, offset) {
            Ok(count) => {
                if NATIVE_READ_SUCCESSES.fetch_add(1, Ordering::Relaxed) == 0 {
                    tracing::info!("dstorage: first native staging read succeeded");
                }
                log_native_completion();
                return Ok(count);
            }
            Err(hr) => {
                NATIVE_READ_FALLBACKS.fetch_add(1, Ordering::Relaxed);
                match hr as u32 {
                    // HRESULT_FROM_WIN32(ERROR_BUSY): the native concurrency limit is full.
                    0x8007_00aa => {
                        if NATIVE_READ_BUSY.fetch_add(1, Ordering::Relaxed) == 0 {
                            tracing::info!("dstorage: native staging busy; using Win32 fallback while slots are full");
                        }
                    }
                    // HRESULT_FROM_WIN32(ERROR_TIMEOUT): bridge disabled itself and quarantined the request.
                    0x8007_05b4 => {
                        if NATIVE_READ_TIMEOUTS.fetch_add(1, Ordering::Relaxed) == 0 {
                            tracing::warn!(hr, "dstorage: native staging timed out; disabling native reads and using Win32");
                        }
                    }
                    // E_ABORT can mean either disabled after timeout or a runtime cancellation.
                    0x8000_4004 => {
                        if NATIVE_READ_ABORTS.fetch_add(1, Ordering::Relaxed) == 0 {
                            tracing::warn!(hr, "dstorage: native staging aborted or disabled; using Win32 reads");
                        }
                    }
                    _ => {
                        if NATIVE_READ_ERRORS.fetch_add(1, Ordering::Relaxed) == 0 {
                            tracing::warn!(hr, "dstorage: native staging read failed; retrying with Win32 reads");
                        }
                    }
                }
            }
        }
    }
    if native.is_some() {
        log_native_completion();
    }
    self.read_at(remaining, offset)
}

/// Reads guest destinations through the original retryable Win32 path.
pub(super) fn read_at(&self, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED};
    let flags = match self.io {
        Io::One | Io::Handles | Io::Windows => 0,
        Io::Overlapped => FILE_FLAG_OVERLAPPED,
        Io::Direct => FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING,
    };
    let other = match self.others.len() {
        0 => None,
        n => self.others[this_thread() % n].get_or_init(|| reopen(&self.first, flags)).as_ref(),
    };
    match (other, self.io) {
        (Some(file), Io::Overlapped) => read_overlapped(file, out, offset),
        (Some(file), Io::Direct) => read_direct(file, out, offset),
        (file, _) => file.unwrap_or(&self.first).seek_read(out, offset),
    }
}
}


impl HeldFile {
pub(super) fn new(request: &Request) -> Self {
    let file = if request.options & MEMORY_SOURCE == 0 {
        NonNull::new(request.source.cast_mut().cast::<Instance<File>>())
    } else {
        None
    };
    if let Some(file) = file {
        add_ref_instance(file.as_ptr());
    }
    Self(file)
}
}
