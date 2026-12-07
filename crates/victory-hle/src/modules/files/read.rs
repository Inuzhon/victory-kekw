use super::*;
use super::title_io;

/// The file offset an OVERLAPPED asks for (0 without one).
pub(crate) fn overlapped_offset(overlapped: *mut c_void) -> u64 {
    if overlapped.is_null() {
        return 0;
    }
    // SAFETY: the title's OVERLAPPED: Offset and OffsetHigh at 16 and 20.
    unsafe {
        (overlapped as *const u8)
            .add(16)
            .cast::<u64>()
            .read_unaligned()
    }
}

/// `VICTORY_READ_BOUNCE=1`: a read of 64 KiB or more goes through a buffer of ours, 8 MiB at a
/// time, and is copied into the title's memory from user mode.
///
/// The title reads its 271 MiB shader database (the start's `fxdb`, read by title+0x313fc0
/// into pages it mapped with `XMemMapPhysicalPagesScatter`) in one `ReadFile`. On a Ryzen 7
/// 5700X with Windows 10, whole runs of 512 KiB and 1 MiB of it held zeros right after a read
/// that reported every byte, with the views committed and writable and the file holding
/// bytes there; the loader then read a size of 0 and stopped at its own breakpoint
/// (title+0x22106e0) about 2 s into the start, in streaks of hours. Read through this buffer,
/// no run of zeros was left in 8 starts out of 8.
///
/// Synchronous as the title's own reads are: an asynchronous handle's read is waited for.
pub(crate) fn bounced_read(
    file: *mut c_void,
    buffer: *mut u8,
    len: u32,
    read: *mut u32,
    overlapped: *mut c_void,
) -> i32 {
    use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, GetLastError, SetLastError};
    let host_read = host!("kernel32.dll", "ReadFile": extern "system" fn(*mut c_void, *mut u8, u32, *mut u32, *mut c_void) -> i32);
    let get_result = host!("kernel32.dll", "GetOverlappedResult": extern "system" fn(*mut c_void, *mut c_void, *mut u32, i32) -> i32);
    const CHUNK: usize = 8 << 20;
    let mut tmp = vec![0u8; CHUNK.min(len as usize)];
    let mut offset = overlapped_offset(overlapped);
    let mut total: u32 = 0;
    while total < len {
        let want = ((len - total) as usize).min(CHUNK) as u32;
        let mut got: u32 = 0;
        // OVERLAPPED: Internal, InternalHigh, Offset and OffsetHigh, hEvent (none: the handle).
        let mut ov: [u64; 4] = [0, 0, offset, 0];
        let ov_ptr: *mut c_void = if overlapped.is_null() {
            std::ptr::null_mut()
        } else {
            ov.as_mut_ptr().cast()
        };
        let mut ok = host_read(file, tmp.as_mut_ptr(), want, &mut got, ov_ptr);
        // SAFETY: plain call.
        if ok == 0 && !ov_ptr.is_null() && unsafe { GetLastError() } == ERROR_IO_PENDING {
            ok = get_result(file, ov_ptr, &mut got, 1);
        }
        if ok == 0 {
            // SAFETY: plain call.
            let error = unsafe { GetLastError() };
            if total > 0 {
                break;
            }
            // SAFETY: plain call.
            unsafe { SetLastError(error) };
            return 0;
        }
        if got == 0 {
            break;
        }
        // From user mode: a guarded block faults into the guard as the title's own writes do.
        // SAFETY: `got` bytes of ours into the title's buffer, which holds `len`.
        unsafe {
            std::ptr::copy_nonoverlapping(tmp.as_ptr(), buffer.add(total as usize), got as usize)
        };
        total += got;
        offset += u64::from(got);
        if got < want {
            break;
        }
    }
    if !read.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *read = total };
    }
    if !overlapped.is_null() {
        // The title's OVERLAPPED says it is done, with how much.
        // SAFETY: its Internal (status) and InternalHigh (bytes).
        unsafe {
            (overlapped as *mut u64).write_unaligned(0);
            (overlapped as *mut u64)
                .add(1)
                .write_unaligned(u64::from(total));
        }
    }
    1
}

// Kernel reads into title memory. The GPU side leaves blocks of title GPU
// buffers read-only to see the title's next write, and the kernel's writes
// fail there instead of faulting into its handler; the title's
// synchronous reads (title+0x313fc0) read straight into 4 KiB-aligned
// destinations and retry a failed `ReadFile` forever. So the destination
// is opened first, and not guarded again before the call is done.

pub extern "system" fn ReadFile(
    file: *mut c_void,
    buffer: *mut u8,
    len: u32,
    read: *mut u32,
    overlapped: *mut c_void,
) -> i32 {
    let writing = victory_gpu::kernel_writing(buffer as usize, len as usize);
    static BOUNCE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let bounce =
        *BOUNCE.get_or_init(|| std::env::var_os("VICTORY_READ_BOUNCE").is_some_and(|v| v == "1"));
    let began = std::time::Instant::now();
    let done = if bounce && len >= 0x10000 {
        bounced_read(file, buffer, len, read, overlapped)
    } else {
        host!("kernel32.dll", "ReadFile": extern "system" fn(*mut c_void, *mut u8, u32, *mut u32, *mut c_void) -> i32)(
            file, buffer, len, read, overlapped,
        )
    };
    let ns = began.elapsed().as_nanos() as u64;
    // The call's error is the title's to ask for.
    // SAFETY: plain calls.
    let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    title_io::read(len, ns);
    // shortcut: a read that goes on after the call (overlapped) is written
    // into pages the kernel has locked by now: it lands all the same, but a
    // refresh that guards its blocks before it does will not see it.
    if done == 0 && error == windows_sys::Win32::Foundation::ERROR_IO_PENDING {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::info!(len, "ReadFile: a read of the title's goes on after the call"));
    }
    if done == 0 && error == windows_sys::Win32::Foundation::ERROR_NOACCESS {
        static FAILED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = FAILED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::warn!(n, buffer = format_args!("{buffer:p}"), len, "ReadFile: the title's buffer could not be written");
        }
    }
    drop(writing);
    // SAFETY: as above.
    unsafe { windows_sys::Win32::Foundation::SetLastError(error) };
    done
}

/// The host CRT reads large requests straight into the caller's buffer
/// through the kernel, whose write fails on a guarded block instead of
/// faulting into the guard. So the bytes are read beside, a chunk at a time
/// (a caller may ask for far more than the file holds), and copied in from
/// user mode, where a guarded block faults into the guard like the title's
/// own writes. Returns the items read, as the CRT does; the bytes of a
/// partial last item are copied too, as the CRT leaves them.
pub extern "C" fn fread(buffer: *mut u8, size: usize, count: usize, stream: File) -> usize {
    let _writing = victory_gpu::kernel_writing(buffer as usize, size.saturating_mul(count));
    host!("ucrtbase.dll", "fread": extern "C" fn(*mut u8, usize, usize, File) -> usize)(
        buffer, size, count, stream,
    )
}

pub extern "C" fn fopen(path: *const c_char, mode: *const c_char) -> File {
    match narrow(path) {
        Some(p) => host!("ucrtbase.dll", "_wfopen": extern "C" fn(*const u16, *const u16) -> File)(
            p.as_ptr(),
            widen(mode).as_ptr(),
        ),
        None => {
            host!("ucrtbase.dll", "fopen": extern "C" fn(*const c_char, *const c_char) -> File)(
                path, mode,
            )
        }
    }
}

pub extern "C" fn fopen_s(out: *mut File, path: *const c_char, mode: *const c_char) -> i32 {
    match narrow(path) {
        Some(p) => {
            host!("ucrtbase.dll", "_wfopen_s": extern "C" fn(*mut File, *const u16, *const u16) -> i32)(
                out,
                p.as_ptr(),
                widen(mode).as_ptr(),
            )
        }
        None => {
            host!("ucrtbase.dll", "fopen_s": extern "C" fn(*mut File, *const c_char, *const c_char) -> i32)(
                out, path, mode,
            )
        }
    }
}

/// `_open(path, flags[, mode])` is variadic; on x64 the optional integer
/// travels in the same register either way, so it is passed on as is.
pub extern "C" fn _open(path: *const c_char, flags: i32, mode: i32) -> i32 {
    match narrow(path) {
        Some(p) => host!("ucrtbase.dll", "_wopen": extern "C" fn(*const u16, i32, i32) -> i32)(
            p.as_ptr(),
            flags,
            mode,
        ),
        None => host!("ucrtbase.dll", "_open": extern "C" fn(*const c_char, i32, i32) -> i32)(
            path, flags, mode,
        ),
    }
}

/// See [`_open`]; used by libHttpClient.
pub extern "C" fn _wopen(path: *const u16, flags: i32, mode: i32) -> i32 {
    let p = wide(path);
    host!("ucrtbase.dll", "_wopen": extern "C" fn(*const u16, i32, i32) -> i32)(
        p.ptr(),
        flags,
        mode,
    )
}

pub extern "C" fn _wstat64(path: *const u16, stat: *mut c_void) -> i32 {
    let p = wide(path);
    host!("ucrtbase.dll", "_wstat64": extern "C" fn(*const u16, *mut c_void) -> i32)(p.ptr(), stat)
}

pub extern "C" fn _stat64i32(path: *const c_char, stat: *mut c_void) -> i32 {
    match narrow(path) {
        Some(p) => {
            host!("ucrtbase.dll", "_wstat64i32": extern "C" fn(*const u16, *mut c_void) -> i32)(
                p.as_ptr(),
                stat,
            )
        }
        None => {
            host!("ucrtbase.dll", "_stat64i32": extern "C" fn(*const c_char, *mut c_void) -> i32)(
                path, stat,
            )
        }
    }
}

pub extern "C" fn remove(path: *const c_char) -> i32 {
    match narrow(path) {
        Some(p) => host!("ucrtbase.dll", "_wremove": extern "C" fn(*const u16) -> i32)(p.as_ptr()),
        None => host!("ucrtbase.dll", "remove": extern "C" fn(*const c_char) -> i32)(path),
    }
}

pub extern "C" fn _wchmod(path: *const u16, mode: i32) -> i32 {
    let p = wide(path);
    host!("ucrtbase.dll", "_wchmod": extern "C" fn(*const u16, i32) -> i32)(p.ptr(), mode)
}

pub extern "C" fn _wutime64(path: *const u16, times: *mut c_void) -> i32 {
    let p = wide(path);
    host!("ucrtbase.dll", "_wutime64": extern "C" fn(*const u16, *mut c_void) -> i32)(
        p.ptr(),
        times,
    )
}

// The C++ library: `std::basic_filebuf::open` goes through `_Fiopen`.

pub(crate) const FIOPEN: &str = "?_Fiopen@std@@YAPEAU_iobuf@@PEBDHH@Z";
pub(crate) const FIOPEN_WIDE: &str = "?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z";

/// `_Fiopen(const wchar_t* path, ios_base::openmode, int protection)`.
pub(crate) extern "C" fn fiopen_wide(path: *const u16, mode: i32, protection: i32) -> File {
    let p = wide(path);
    host!("msvcp140.dll", "?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z": extern "C" fn(*const u16, i32, i32) -> File)(
        p.ptr(),
        mode,
        protection,
    )
}

/// `_Fiopen(const char* path, ios_base::openmode, int protection)`.
pub(crate) extern "C" fn fiopen(path: *const c_char, mode: i32, protection: i32) -> File {
    match narrow(path) {
        Some(p) => {
            host!("msvcp140.dll", "?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z": extern "C" fn(*const u16, i32, i32) -> File)(
                p.as_ptr(),
                mode,
                protection,
            )
        }
        None => {
            host!("msvcp140.dll", "?_Fiopen@std@@YAPEAU_iobuf@@PEBDHH@Z": extern "C" fn(*const c_char, i32, i32) -> File)(
                path, mode, protection,
            )
        }
    }
}
