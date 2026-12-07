//! Overrides of shared Windows APIs whose console meaning differs.
//!
//! Only the differences live here; everything else passes through to the
//! host (see `HostPolicy`).
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{CStr, c_char, c_void};

use crate::{HleModule, HostPolicy, hle_export, registry, runtime};

mod handles;
mod lookup;
mod argv;
mod affinity;

pub use handles::*;
pub(crate) use lookup::*;
pub(crate) use argv::*;
pub(crate) use affinity::*;

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "kernel",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-libraryloader-*",
            "api-ms-win-core-processthreads-*",
            "api-ms-win-core-processtopology-*",
            "api-ms-win-core-debug-*",
            "api-ms-win-core-errorhandling-*",
            "api-ms-win-core-processenvironment-*",
            "api-ms-win-crt-runtime-*",
        ],
        exports: vec![
            hle_export!(__p___argc),
            hle_export!(__p___argv),
            hle_export!(GetCommandLineA),
            hle_export!(GetCommandLineW),
            hle_export!(GetModuleHandleW),
            hle_export!(GetModuleHandleA),
            hle_export!(GetModuleHandleExW),
            hle_export!(GetModuleHandleExA),
            hle_export!(GetModuleFileNameW),
            hle_export!(GetModuleFileNameA),
            hle_export!(LoadLibraryExA),
            hle_export!(LoadLibraryExW),
            hle_export!(LoadLibraryA),
            hle_export!(LoadLibraryW),
            hle_export!(GetProcAddress),
            hle_export!(FreeLibrary),
            hle_export!(DisableThreadLibraryCalls),
            hle_export!(OutputDebugStringA),
            hle_export!(OutputDebugStringW),
            hle_export!(exit),
            hle_export!(ExitProcess),
            hle_export!(abort),
            hle_export!(terminate),
            hle_export!(_invalid_parameter_noinfo_noreturn),
            hle_export!(TerminateProcess),
            hle_export!(SetUnhandledExceptionFilter),
            hle_export!(SetThreadPriority),
            #[cfg(windows)]
            hle_export!(SetThreadGroupAffinity),
        ],
    }
}

/// The return addresses above the caller, as `module+rva`, for logs.
#[cfg(feature = "diagnostics")]
pub(crate) fn callers() -> String {
    host::callers()
}

#[cfg(windows)]
mod host {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{FreeLibrary, SetLastError};
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    use windows_sys::Win32::System::LibraryLoader::{
        DisableThreadLibraryCalls, GetModuleFileNameA, GetModuleFileNameW, GetModuleHandleW,
        GetProcAddress, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LOAD_LIBRARY_SEARCH_USER_DIRS, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
        GetModuleHandleExA, GetModuleHandleExW,
    };
    use windows_sys::Win32::System::Threading::{ExitProcess, TerminateProcess};

    /// Search-path flags that widen resolution beyond `System32` or conflict
    /// with `LOAD_LIBRARY_SEARCH_SYSTEM32`.
    const UNSAFE_SEARCH_FLAGS: u32 = LOAD_WITH_ALTERED_SEARCH_PATH
        | LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
        | LOAD_LIBRARY_SEARCH_APPLICATION_DIR
        | LOAD_LIBRARY_SEARCH_USER_DIRS
        | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;

    unsafe extern "C" {
        #[link_name = "exit"]
        fn crt_exit(code: i32) -> !;
        #[link_name = "abort"]
        fn crt_abort() -> !;
    }

    // SAFETY (every function): forwarding the title's own arguments to the
    // host API of the same name.

    pub(super) fn get_module_handle_w(name: *const u16) -> *mut c_void {
        // SAFETY: see above.
        unsafe { GetModuleHandleW(name) }
    }

    pub(super) fn get_system_module_handle(dll: &str) -> *mut c_void {
        if !crate::host::is_bare_dll_name(dll) {
            set_last_error(super::ERROR_MOD_NOT_FOUND);
            return std::ptr::null_mut();
        }
        let wide: Vec<u16> = dll.encode_utf16().chain([0]).collect();
        // SAFETY: NUL-terminated bare DLL name.
        unsafe { GetModuleHandleW(wide.as_ptr()) }
    }

    pub(super) fn get_module_handle_ex_w(flags: u32, name: *const u16, out: *mut *mut c_void) -> i32 {
        // SAFETY: see above.
        unsafe { GetModuleHandleExW(flags, name, out.cast()) }
    }

    pub(super) fn get_module_handle_ex_a(flags: u32, name: *const u8, out: *mut *mut c_void) -> i32 {
        // SAFETY: see above.
        unsafe { GetModuleHandleExA(flags, name, out.cast()) }
    }

    pub(super) fn get_module_file_name_w(module: *mut c_void, out: *mut u16, size: u32) -> u32 {
        // SAFETY: see above.
        unsafe { GetModuleFileNameW(module, out, size) }
    }

    pub(super) fn load_library_ex_w(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void {
        // SAFETY: the caller's path, NUL-terminated.
        unsafe { windows_sys::Win32::System::LibraryLoader::LoadLibraryExW(name, file, flags) }
    }

    pub(super) fn get_module_file_name_a(module: *mut c_void, out: *mut u8, size: u32) -> u32 {
        // SAFETY: see above.
        unsafe { GetModuleFileNameA(module, out, size) }
    }

    pub(super) fn set_last_error(code: u32) {
        // SAFETY: see above.
        unsafe { SetLastError(code) }
    }

    pub(super) fn load_null_library(file: *mut c_void, flags: u32) -> *mut c_void {
        // SAFETY: forwarding a null library name preserves the host's error code.
        unsafe { LoadLibraryExW(std::ptr::null(), file, flags) }
    }

    pub(super) fn load_system_library(dll: &str, file: *mut c_void, flags: u32) -> *mut c_void {
        if !crate::host::is_bare_dll_name(dll) {
            set_last_error(super::ERROR_MOD_NOT_FOUND);
            return std::ptr::null_mut();
        }
        let wide: Vec<u16> = dll.encode_utf16().chain([0]).collect();
        let flags = (flags & !UNSAFE_SEARCH_FLAGS) | LOAD_LIBRARY_SEARCH_SYSTEM32;
        // SAFETY: NUL-terminated bare DLL name; System32 only, never the current folder or PATH.
        unsafe { LoadLibraryExW(wide.as_ptr(), file, flags) }
    }

    pub(super) fn get_proc_address(module: *mut c_void, name: *const u8) -> *mut c_void {
        // SAFETY: see above.
        unsafe { GetProcAddress(module, name) }.map_or(std::ptr::null_mut(), |f| f as *mut c_void)
    }

    pub(super) fn free_library(module: *mut c_void) -> i32 {
        // SAFETY: see above.
        unsafe { FreeLibrary(module) }
    }

    pub(super) fn disable_thread_library_calls(module: *mut c_void) -> i32 {
        match victory_loader::disable_thread_calls(module as usize) {
            Some(done) => i32::from(done),
            // SAFETY: see above.
            None => unsafe { DisableThreadLibraryCalls(module) },
        }
    }

    pub(super) fn exit(code: i32) -> ! {
        // SAFETY: see above.
        unsafe { crt_exit(code) }
    }

    pub(super) fn exit_process(code: u32) -> ! {
        // SAFETY: see above; ends this process.
        unsafe { ExitProcess(code) }
    }

    pub(super) fn abort() -> ! {
        // SAFETY: see above.
        unsafe { crt_abort() }
    }

    pub(super) fn terminate_process(process: *mut c_void, code: u32) -> i32 {
        // SAFETY: see above.
        unsafe { TerminateProcess(process, code) }
    }

    pub(super) fn set_unhandled_exception_filter(filter: extern "system" fn(*const c_void) -> i32) {
        // SAFETY: our filter takes the exception pointers as an opaque pointer.
        unsafe {
            windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter(
                std::mem::transmute::<
                    extern "system" fn(*const c_void) -> i32,
                    windows_sys::Win32::System::Diagnostics::Debug::LPTOP_LEVEL_EXCEPTION_FILTER,
                >(filter),
            )
        };
    }

    pub(super) fn report_unhandled(info: *const c_void) {
        // SAFETY: the system's exception pointers, passed to the filter.
        unsafe { victory_loader::report_unhandled(info.cast()) };
    }

    pub(super) fn note_title_output(line: &str) {
        victory_loader::note_title_output(line);
    }

    /// A NUL-terminated wide string in the ANSI code page (`CP_ACP`), up to
    /// its first NUL.
    pub(super) fn ansi(wide: &[u16]) -> std::ffi::CString {
        use windows_sys::Win32::Globalization::{CP_ACP, WideCharToMultiByte};
        let (null, no_default) = (std::ptr::null(), std::ptr::null_mut());
        // SAFETY: `wide` is NUL-terminated (-1 reads up to the NUL); the
        // first call only sizes, the second writes at most `len` bytes.
        let bytes = unsafe {
            let size_only = std::ptr::null_mut();
            let len =
                WideCharToMultiByte(CP_ACP, 0, wide.as_ptr(), -1, size_only, 0, null, no_default);
            let mut bytes = vec![0u8; len.max(1) as usize];
            let len = WideCharToMultiByte(
                CP_ACP,
                0,
                wide.as_ptr(),
                -1,
                bytes.as_mut_ptr(),
                bytes.len() as i32,
                null,
                no_default,
            );
            bytes.truncate(len.max(1) as usize - 1);
            bytes
        };
        std::ffi::CString::new(bytes).unwrap_or_default()
    }

    /// Our caller's callers, as `module+rva`.
    pub(super) fn callers() -> String {
        let mut frames = [std::ptr::null_mut(); 12];
        // SAFETY: fills at most `frames.len()` return addresses.
        let n = unsafe {
            RtlCaptureStackBackTrace(
                2,
                frames.len() as u32,
                frames.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        let names: Vec<_> = frames[..usize::from(n)]
            .iter()
            .map(|&f| victory_loader::locate(f as usize))
            .collect();
        names.join(" < ")
    }
}

#[cfg(not(windows))]
mod host {
    use std::ffi::c_void;

    pub(super) fn get_module_handle_w(_: *const u16) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn get_module_handle_ex_w(_: u32, _: *const u16, _: *mut *mut c_void) -> i32 {
        0
    }

    pub(super) fn get_module_handle_ex_a(_: u32, _: *const u8, _: *mut *mut c_void) -> i32 {
        0
    }

    pub(super) fn get_system_module_handle(_: &str) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn get_module_file_name_w(_: *mut c_void, _: *mut u16, _: u32) -> u32 {
        0
    }

    pub(super) fn load_library_ex_w(_: *const u16, _: *mut c_void, _: u32) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn get_module_file_name_a(_: *mut c_void, _: *mut u8, _: u32) -> u32 {
        0
    }

    pub(super) fn set_last_error(_: u32) {}

    pub(super) fn load_null_library(_: *mut c_void, _: u32) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn load_system_library(_: &str, _: *mut c_void, _: u32) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn get_proc_address(_: *mut c_void, _: *const u8) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn free_library(_: *mut c_void) -> i32 {
        0
    }

    pub(super) fn disable_thread_library_calls(_: *mut c_void) -> i32 {
        0
    }

    pub(super) fn exit(code: i32) -> ! {
        std::process::exit(code)
    }

    pub(super) fn exit_process(code: u32) -> ! {
        std::process::exit(code as i32)
    }

    pub(super) fn abort() -> ! {
        std::process::abort()
    }

    pub(super) fn terminate_process(_: *mut c_void, code: u32) -> i32 {
        std::process::exit(code as i32)
    }

    pub(super) fn set_unhandled_exception_filter(_: extern "system" fn(*const c_void) -> i32) {}

    pub(super) fn report_unhandled(_: *const c_void) {}

    pub(super) fn note_title_output(_: &str) {}

    /// UTF-8, up to the first NUL.
    pub(super) fn ansi(wide: &[u16]) -> std::ffi::CString {
        let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        std::ffi::CString::new(String::from_utf16_lossy(&wide[..len])).unwrap_or_default()
    }

    pub(super) fn callers() -> String {
        String::new()
    }
}

#[cfg(test)]
mod tests;
