use super::*;

/// The pseudo handle of one of our modules: its address, never a real image.
pub(crate) fn handle(m: &HleModule) -> *mut c_void {
    m as *const HleModule as *mut c_void
}

pub(crate) enum ModuleLookup {
    /// Handled directly: a title image, a pseudo module, or a refused lookup (`NULL`).
    Resolved(*mut c_void),
    /// An allow-listed host System32 DLL, validated as a bare file name.
    Host(String),
}

/// The host's `System32` directory (lower-case, without trailing `\`), taken
/// from `kernel32.dll`'s own loaded path.
pub(crate) fn system32_dir() -> Option<String> {
    static DIR: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let name: Vec<u16> = "kernel32.dll".encode_utf16().chain([0]).collect();
        let module = host::get_module_handle_w(name.as_ptr());
        if module.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let len = host::get_module_file_name_w(module, buf.as_mut_ptr(), buf.len() as u32) as usize;
        if len == 0 || len >= buf.len() {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len]);
        let full = full.strip_prefix(r"\\?\").unwrap_or(&full);
        let (dir, _) = full.rsplit_once('\\')?;
        Some(dir.trim_end_matches('\\').to_ascii_lowercase())
    })
    .clone()
}

/// True if `path` names a host DLL without escaping `System32`: either a bare
/// file name (`kernel32`, `dbghelp.dll`), or a direct child of the host's
/// `System32` directory (optionally prefixed with `\\?\`) with no traversal.
pub(crate) fn is_allowed_host_path(path: &str) -> bool {
    if crate::host::is_bare_dll_name(path) {
        return true;
    }
    let trimmed = path.strip_prefix(r"\\?\").unwrap_or(path);
    if trimmed.starts_with(['\\', '/']) {
        return false;
    }
    let Some((dir, name)) = trimmed.rsplit_once(['\\', '/']) else {
        return false;
    };
    if !crate::host::is_bare_dll_name(name) {
        return false;
    }
    let normalized_dir = dir.replace('/', "\\");
    let normalized_dir = normalized_dir.trim_end_matches('\\');
    if normalized_dir
        .split('\\')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return false;
    }
    system32_dir().is_some_and(|sys32| normalized_dir.eq_ignore_ascii_case(&sys32))
}

/// The title's images and our console modules by name; allow-listed host DLLs
/// return [`ModuleLookup::Host`] with their bare name so callers load them
/// from System32 only (as at import binding); others fail. A load maps a
/// title DLL not mapped yet; a load as data hands it to the host from the
/// title's folder.
pub(crate) fn find_module(path: &str, ask: Ask) -> ModuleLookup {
    let file = dll_file(path);
    match resolve(&file, ask, runtime::title_dir().as_deref()) {
        // An allow-listed name pointed outside System32 is beyond what we guard.
        Found::Host if !is_allowed_host_path(path) => answer(path, Found::Refused),
        found => answer(&file, found),
    }
}

/// The file name a module name means: its last component, and, as the
/// Windows loader reads it, a name without extension is a DLL.
pub(crate) fn dll_file(path: &str) -> String {
    let file = path.rsplit(['\\', '/']).next().unwrap_or(path);
    if file.contains('.') {
        file.to_owned()
    } else {
        format!("{file}.dll")
    }
}

/// What [`resolve`] made of a module name.
#[derive(Debug, PartialEq)]
pub(crate) enum Found {
    /// A title image or one of our pseudo modules (null: mapping failed).
    Module(*mut c_void),
    /// A DLL the host policy passes through: the host's to answer.
    Host,
    /// One of the title's DLLs, in its folder, not mapped (yet): asked
    /// without loading it, as `GetModuleHandle` does.
    NotLoaded,
    /// One of the title's DLLs, not mapped, loaded as data with these
    /// flags: the host maps its file, which runs no code.
    DataFile(std::path::PathBuf, u32),
    /// A host DLL outside the host policy.
    Refused,
}

/// [`find_module`] for the file name `file`, with the title's DLLs in
/// `title_dir`.
pub(crate) fn resolve(file: &str, ask: Ask, title_dir: Option<&std::path::Path>) -> Found {
    let load = ask == Ask::Load;
    // Loads go through the title DLL loader first: it waits for a DLL that
    // another thread is still initialising, as the Windows loader lock does.
    if load {
        match runtime::load_title_dll(file) {
            Ok(Some(base)) => return Found::Module(base as *mut c_void),
            Ok(None) => {}
            // Not the host: it would load the unpatched DLL from the title's folder.
            Err(error) => {
                tracing::error!(dll = file, %error, "mapping a title DLL failed");
                host::set_last_error(ERROR_MOD_NOT_FOUND);
                return Found::Module(std::ptr::null_mut());
            }
        }
    }
    if let Some(base) = runtime::image_named(file) {
        return Found::Module(base as *mut c_void);
    }
    // DLLs the host has too are real host modules, whatever `--strict` says.
    let host_dll = HostPolicy::default().allows(file);
    if !host_dll && let Some(m) = registry().iter().find(|m| m.serves(file)) {
        if load {
            tracing::info!(dll = file, "loaded as a pseudo module");
        }
        return Found::Module(handle(m));
    }
    if host_dll {
        return Found::Host;
    }
    let title_file = title_dir
        .map(|dir| dir.join(file))
        .filter(|path| path.is_file());
    match (ask, title_file) {
        (Ask::Probe, Some(_)) => return Found::NotLoaded,
        (Ask::Data(flags), Some(path)) => return Found::DataFile(path, flags),
        _ => {}
    }
    // Any other host DLL (wininet, urlmon, ...) is beyond what we guard, and
    // the console does not have it. (A host DLL named by a path outside
    // System32 is refused by [`find_module`].)
    Found::Refused
}

/// What the title is given for `found`: [`ModuleLookup::Host`] (the bare
/// name) asks the host's System32; a title DLL loaded as data is the host's
/// load of its file; a title DLL not loaded yet and a refused one are `NULL`
/// with `ERROR_MOD_NOT_FOUND`, as the host answers for a module it does not
/// have.
pub(crate) fn answer(file: &str, found: Found) -> ModuleLookup {
    match found {
        Found::Module(module) => return ModuleLookup::Resolved(module),
        Found::Host => return ModuleLookup::Host(file.to_owned()),
        Found::DataFile(path, flags) => {
            tracing::debug!(dll = file, flags, "a title DLL loaded as data by the host");
            let (path, none) = (wide_path(&path), std::ptr::null_mut());
            return ModuleLookup::Resolved(host::load_library_ex_w(path.as_ptr(), none, flags));
        }
        Found::NotLoaded => tracing::debug!(dll = file, "a title DLL not loaded yet"),
        Found::Refused => refuse(file),
    }
    host::set_last_error(ERROR_MOD_NOT_FOUND);
    ModuleLookup::Resolved(std::ptr::null_mut())
}

/// A NUL-terminated wide path, for the host.
pub(crate) fn wide_path(path: &std::path::Path) -> Vec<u16> {
    path.to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect()
}

/// DLL names the title was refused, each logged once.
pub(crate) static REFUSED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Logs a DLL name the title is refused, once.
pub(crate) fn refuse(file: &str) {
    let file = file.to_ascii_lowercase();
    let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
    if !refused.contains(&file) {
        tracing::info!(dll = file, "a host DLL outside the host policy: refused");
        refused.push(file);
    }
}

pub(crate) const ERROR_MOD_NOT_FOUND: u32 = 126;

/// The title's argument list: the program, then what was given after `--`.
/// The host's own would be ours (`victory run <exe> ...`), and the title
/// looks at fixed places in it (`-skipToIIS` only as the first argument).
pub(crate) struct TitleArgv {
    pub(crate) count: std::cell::UnsafeCell<i32>,
    pub(crate) list: std::cell::UnsafeCell<*mut *mut c_char>,
}

// SAFETY: never written here after it was made; the title's C runtime start
// reads it once, on one thread.
unsafe impl Send for TitleArgv {}
// SAFETY: as above.
unsafe impl Sync for TitleArgv {}
