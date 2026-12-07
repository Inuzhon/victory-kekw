use super::*;
use super::title_io;

pub(crate) fn drives() -> MutexGuard<'static, Vec<(u16, Vec<u16>)>> {
    DRIVES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Gives the host folder `root` a drive letter (the same one if it already
/// has one): the highest letter neither the host nor another mount uses.
pub fn mount(root: &Path) -> Option<char> {
    mount_in(&mut drives(), root, || {
        // SAFETY: no arguments.
        unsafe { GetLogicalDrives() }
    })
}

pub(crate) fn mount_in(
    drives: &mut Vec<(u16, Vec<u16>)>,
    root: &Path,
    host_drives: impl FnOnce() -> u32,
) -> Option<char> {
    let wide = root_wide(root);
    if let Some(&(letter, _)) = drives.iter().find(|(_, r)| *r == wide) {
        return char::from_u32(letter.into());
    }
    let host = host_drives();
    if host == 0 {
        tracing::warn!(root = %root.display(), "GetLogicalDrives failed");
        return None;
    }
    let letter = (b'D'..=b'Z').rev().find(|&l| {
        host >> (l - b'A') & 1 == 0 && !drives.iter().any(|(m, _)| *m == u16::from(l))
    })?;
    tracing::info!(drive = %char::from(letter), root = %root.display(), "virtual drive");
    drives.push((letter.into(), wide));
    Some(letter.into())
}

/// Gives the host folder `root` a drive letter the console fixes (titles
/// open their package as `G:\..` and temporary files as `T:\..`). A host
/// drive of that letter is hidden from the title.
pub fn mount_at(letter: char, root: &Path) {
    let letter = letter.to_ascii_uppercase();
    let Some(index) = u32::from(letter)
        .checked_sub(u32::from('A'))
        .filter(|i| *i < 26)
    else {
        return;
    };
    // SAFETY: no arguments.
    let hides_host_drive = unsafe { GetLogicalDrives() } >> index & 1 != 0;
    tracing::info!(drive = %letter, root = %root.display(), hides_host_drive, "virtual drive");
    let mut drives = drives();
    drives.retain(|(l, _)| u32::from(*l) != u32::from(letter));
    drives.push((letter as u16, root_wide(root)));
}

/// `root` as UTF-16, absolute, without trailing separators (a drive root
/// keeps its own). An empty root is the current directory, as it is to a
/// path joined to it: it is the title's folder when the title is run by its
/// file name alone (`victory run game.exe`).
pub(crate) fn root_wide(root: &Path) -> Vec<u16> {
    let root = if root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        root
    };
    let root = std::path::absolute(root).unwrap_or_else(|_| root.to_owned());
    let mut wide: Vec<u16> = root.as_os_str().encode_wide().collect();
    while wide.len() > 3 && wide.last().is_some_and(|c| SEPARATORS.contains(c)) {
        wide.pop();
    }
    wide
}

pub(crate) const SEPARATORS: [u16; 2] = [b'\\' as u16, b'/' as u16];
pub(crate) const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];

/// Host paths from this length on take the `\\?\` form, which lifts the
/// host's MAX_PATH limit (248 characters for a directory, 260 for a file).
pub(crate) const LONG: usize = 248;

/// `root` and the title's `tail` as a `\\?\` path. That form turns off the
/// host's own clean-up, so `/` becomes `\` and `.` and `..` are resolved
/// here (`..` stops at the root).
pub(crate) fn verbatim(root: &[u16], tail: &[u16]) -> Vec<u16> {
    let backslash = u16::from(b'\\');
    let mut out = if root.starts_with(&VERBATIM) {
        root.to_vec()
    } else if let Some(unc) = root.strip_prefix(&[backslash; 2][..]) {
        let mut out = VERBATIM.to_vec();
        out.extend("UNC\\".encode_utf16());
        out.extend_from_slice(unc);
        out
    } else {
        [&VERBATIM[..], root].concat()
    };
    while out.last() == Some(&backslash) {
        out.pop();
    }
    let dot = u16::from(b'.');
    let mut parts: Vec<&[u16]> = Vec::new();
    for part in tail.split(|c| SEPARATORS.contains(c)) {
        match part {
            [] => {}
            [d] if *d == dot => {}
            [d, e] if [*d, *e] == [dot; 2] => drop(parts.pop()),
            _ => parts.push(part),
        }
    }
    for part in parts {
        out.push(backslash);
        out.extend_from_slice(part);
    }
    out
}

/// `tail`'s path components without their separators, `.` dropped and `..`
/// resolved with the drive's root as the floor, and whether the title's path
/// ended with a separator; `None` when `tail` names no `.` or `..` component,
/// the host's own clean-up then agreeing with the console's.
pub(crate) fn clean_path(tail: &[u16]) -> Option<(Vec<&[u16]>, bool)> {
    let dot = u16::from(b'.');
    let mut parts: Vec<&[u16]> = Vec::new();
    let mut dotted = false;
    for part in tail.split(|c| SEPARATORS.contains(c)) {
        match part {
            [] => {}
            [d] if *d == dot => dotted = true,
            [d, e] if [*d, *e] == [dot; 2] => {
                dotted = true;
                // An empty stack is the drive's root: `..` stops there.
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    dotted.then_some((parts, tail.last().is_some_and(|c| SEPARATORS.contains(c))))
}

/// The host path, NUL-terminated, for `path` (without its NUL) if it is on
/// a virtual drive.
pub(crate) fn translate(path: &[u16]) -> Option<Vec<u16>> {
    let host = translate_drive(path)?;
    Some(super::super::dstorage::redirect_model_archive(&host).unwrap_or(host))
}

pub(crate) fn translate_drive(path: &[u16]) -> Option<Vec<u16>> {
    let (prefix, rest) = match path.strip_prefix(&VERBATIM[..]) {
        Some(rest) => (&VERBATIM[..], rest),
        None => (&[][..], path),
    };
    let &[letter, colon, ..] = rest else {
        return None;
    };
    if colon != u16::from(b':') {
        return None;
    }
    let letter = u8::try_from(letter).ok().filter(u8::is_ascii_alphabetic)?;
    let letter = u16::from(letter.to_ascii_uppercase());
    let drives = drives();
    let (_, root) = drives.iter().find(|(l, _)| *l == letter)?;
    let tail = &rest[2..];
    if prefix.is_empty() && root.len() + tail.len() >= LONG {
        let mut out = verbatim(root, tail);
        out.push(0);
        return Some(out);
    }
    // `..` stops at the drive's root, as it does on the console and in the
    // verbatim form above. The host's own clean-up of a plain path clamps
    // `..` at the host volume's root instead, so a title path with enough of
    // them would leave the folder the drive stands for (a save file written
    // beside its own).
    if let Some((parts, trailing)) = clean_path(tail) {
        let mut out = prefix.to_vec();
        out.extend_from_slice(root);
        for part in parts {
            out.push(b'\\'.into());
            out.extend_from_slice(part);
        }
        if trailing {
            out.push(b'\\'.into());
        }
        out.push(0);
        return Some(out);
    }
    let mut out = prefix.to_vec();
    out.extend_from_slice(root);
    // `X:` and `X:name` are relative to the root.
    if !tail.first().is_some_and(|c| SEPARATORS.contains(c)) {
        out.push(b'\\'.into());
    }
    let verbatim = !prefix.is_empty();
    out.extend(tail.iter().map(|&c| {
        if verbatim && c == u16::from(b'/') {
            b'\\'.into()
        } else {
            c
        }
    }));
    out.push(0);
    Some(out)
}

/// A title's wide path: the host path when it is on a virtual drive, else
/// the title's own pointer.
pub(crate) struct Wide(pub(crate) *const u16, pub(crate) Option<Vec<u16>>);

impl Wide {
    pub(crate) fn ptr(&self) -> *const u16 {
        self.1.as_ref().map_or(self.0, |p| p.as_ptr())
    }

    /// The path for the log; empty for a null one, which the host refuses.
    pub(crate) fn shown(&self) -> String {
        let ptr = self.ptr();
        if ptr.is_null() {
            return String::new();
        }
        // SAFETY: a NUL-terminated wide path (the host path, or the title's).
        unsafe {
            let len = (0..).take_while(|&i| *ptr.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
        }
    }
}

pub(crate) fn wide(path: *const u16) -> Wide {
    if path.is_null() {
        return Wide(path, None);
    }
    // SAFETY: the title passes a NUL-terminated path.
    let path_slice = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        std::slice::from_raw_parts(path, len)
    };
    let host = translate(path_slice);
    trace(path_slice, host.as_deref());
    Wide(path, host)
}

/// Every title path at debug level, with the host path if rewritten.
pub(crate) fn trace(path: &[u16], host: Option<&[u16]>) {
    tracing::debug!(
        path = %String::from_utf16_lossy(path),
        host = host.map(|h| String::from_utf16_lossy(&h[..h.len() - 1])),
        "title path"
    );
}

/// A narrow path (ANSI code page, as the host decodes it) on a virtual
/// drive, as a wide host path.
pub(crate) fn narrow(path: *const c_char) -> Option<Vec<u16>> {
    if path.is_null() {
        return None;
    }
    // SAFETY: the title passes a NUL-terminated path.
    let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
    // The drive part is ASCII in every code page; decode only candidates.
    match bytes.strip_prefix(br"\\?\").unwrap_or(bytes) {
        [letter, b':', ..] if letter.is_ascii_alphabetic() => {}
        _ => {
            tracing::debug!(path = %String::from_utf8_lossy(bytes), "title path");
            return None;
        }
    }
    let len = i32::try_from(bytes.len()).ok()?;
    // SAFETY: sizing call, then a call with room for `n` units.
    let wide = unsafe {
        let n = MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0);
        let mut wide = vec![0u16; usize::try_from(n).ok()?];
        MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), n);
        wide
    };
    let host = translate(&wide);
    trace(&wide, host.as_deref());
    host
}

/// An ASCII mode string (`"rb"`, `"w, ccs=UTF-8"`) for a wide CRT call.
pub(crate) fn widen(mode: *const c_char) -> Vec<u16> {
    if mode.is_null() {
        return vec![0];
    }
    // SAFETY: a NUL-terminated mode string.
    let bytes = unsafe { CStr::from_ptr(mode) }.to_bytes();
    bytes.iter().map(|&b| u16::from(b)).chain([0]).collect()
}

pub(crate) type Handle = *mut c_void;
pub(crate) type File = *mut c_void;

// kernel32 and its file API sets.

/// `VICTORY_FILE_BUFFERED` (on by default, `=0` off): a read-only,
/// synchronous open of a title file loses `FILE_FLAG_NO_BUFFERING` and
/// `FILE_FLAG_RANDOM_ACCESS`, so the host's file cache and read-ahead serve
/// it. The title opens its archives unbuffered and reads them at loading in
/// some 80,000 small synchronous calls, each of which then waits for the
/// drive. The bytes are the same either way. Opens for writing keep their
/// flags, and so do overlapped ones (`ReadFileScatter` needs no buffering).
/// The same change as Marvisak/VIctory#2427's for packs.
pub extern "system" fn CreateFileW(
    path: *const u16,
    access: u32,
    share: u32,
    security: *const c_void,
    disposition: u32,
    flags: u32,
    template: Handle,
) -> Handle {
    let p = wide(path);
    let flags = title_io::flags(&p.shown(), access, flags);
    host!("kernel32.dll", "CreateFileW": extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, Handle) -> Handle)(
        p.ptr(),
        access,
        share,
        security,
        disposition,
        flags,
        template,
    )
}

pub extern "system" fn CreateFileA(
    path: *const c_char,
    access: u32,
    share: u32,
    security: *const c_void,
    disposition: u32,
    flags: u32,
    template: Handle,
) -> Handle {
    match narrow(path) {
        Some(p) => {
            let flags = title_io::flags(
                &String::from_utf16_lossy(&p[..p.len().saturating_sub(1)]),
                access,
                flags,
            );
            host!("kernel32.dll", "CreateFileW": extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, Handle) -> Handle)(
                p.as_ptr(),
                access,
                share,
                security,
                disposition,
                flags,
                template,
            )
        }
        None => {
            // SAFETY: the title passes a NUL-terminated path, or none.
            let shown = if path.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(path) }
                    .to_string_lossy()
                    .into_owned()
            };
            let flags = title_io::flags(&shown, access, flags);
            host!("kernel32.dll", "CreateFileA": extern "system" fn(*const c_char, u32, u32, *const c_void, u32, u32, Handle) -> Handle)(
                path,
                access,
                share,
                security,
                disposition,
                flags,
                template,
            )
        }
    }
}

/// Used by Bink.
pub extern "system" fn CreateFile2(
    path: *const u16,
    access: u32,
    share: u32,
    disposition: u32,
    params: *const c_void,
) -> Handle {
    let p = wide(path);
    // CREATEFILE2_EXTENDED_PARAMETERS: dwSize, dwFileAttributes, dwFileFlags,
    // dwSecurityQosFlags, then two pointers (32 bytes on x64). The flags are
    // noted, and with `VICTORY_FILE_BUFFERED` changed in a copy.
    let mut copy = [0u8; 32];
    let mut params = params;
    if !params.is_null() {
        // SAFETY: the title's parameter block; its size is its first word.
        let size = unsafe { *(params as *const u32) } as usize;
        if size >= 12 && size <= copy.len() {
            // SAFETY: as above, `size` bytes of it.
            unsafe { std::ptr::copy_nonoverlapping(params as *const u8, copy.as_mut_ptr(), size) };
            let flags = u32::from_le_bytes([copy[8], copy[9], copy[10], copy[11]]);
            let sent = title_io::flags(&p.shown(), access, flags);
            if sent != flags {
                copy[8..12].copy_from_slice(&sent.to_le_bytes());
                params = copy.as_ptr() as *const c_void;
            }
        }
    }
    host!("kernel32.dll", "CreateFile2": extern "system" fn(*const u16, u32, u32, u32, *const c_void) -> Handle)(
        p.ptr(),
        access,
        share,
        disposition,
        params,
    )
}

pub extern "system" fn DeleteFileA(path: *const c_char) -> i32 {
    match narrow(path) {
        Some(p) => {
            host!("kernel32.dll", "DeleteFileW": extern "system" fn(*const u16) -> i32)(p.as_ptr())
        }
        None => {
            host!("kernel32.dll", "DeleteFileA": extern "system" fn(*const c_char) -> i32)(path)
        }
    }
}

pub extern "system" fn DeleteFileW(path: *const u16) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "DeleteFileW": extern "system" fn(*const u16) -> i32)(p.ptr())
}

pub extern "system" fn RemoveDirectoryW(path: *const u16) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "RemoveDirectoryW": extern "system" fn(*const u16) -> i32)(p.ptr())
}

pub extern "system" fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "SetFileAttributesW": extern "system" fn(*const u16, u32) -> i32)(
        p.ptr(),
        attributes,
    )
}

pub extern "system" fn GetFileAttributesA(path: *const c_char) -> u32 {
    match narrow(path) {
        Some(p) => {
            host!("kernel32.dll", "GetFileAttributesW": extern "system" fn(*const u16) -> u32)(
                p.as_ptr(),
            )
        }
        None => {
            host!("kernel32.dll", "GetFileAttributesA": extern "system" fn(*const c_char) -> u32)(
                path,
            )
        }
    }
}

pub extern "system" fn CreateDirectoryW(path: *const u16, security: *const c_void) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "CreateDirectoryW": extern "system" fn(*const u16, *const c_void) -> i32)(
        p.ptr(),
        security,
    )
}

pub extern "system" fn GetFileAttributesExW(
    path: *const u16,
    level: i32,
    info: *mut c_void,
) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "GetFileAttributesExW": extern "system" fn(*const u16, i32, *mut c_void) -> i32)(
        p.ptr(),
        level,
        info,
    )
}

pub extern "system" fn GetFileAttributesW(path: *const u16) -> u32 {
    let p = wide(path);
    host!("kernel32.dll", "GetFileAttributesW": extern "system" fn(*const u16) -> u32)(p.ptr())
}

/// A file for the host's crash report, by its host path when it is on a
/// virtual drive; the host would not find the title's.
pub extern "system" fn WerRegisterFile(path: *const u16, kind: u32, flags: u32) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "WerRegisterFile": extern "system" fn(*const u16, u32, u32) -> i32)(
        p.ptr(),
        kind,
        flags,
    )
}

pub extern "system" fn GetDiskFreeSpaceExW(
    path: *const u16,
    available: *mut u64,
    total: *mut u64,
    free: *mut u64,
) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "GetDiskFreeSpaceExW": extern "system" fn(*const u16, *mut u64, *mut u64, *mut u64) -> i32)(
        p.ptr(),
        available,
        total,
        free,
    )
}

/// Wants a volume root: a virtual drive answers for the host volume its
/// folder is on.
pub extern "system" fn GetDiskFreeSpaceW(
    root: *const u16,
    sectors_per_cluster: *mut u32,
    bytes_per_sector: *mut u32,
    free_clusters: *mut u32,
    clusters: *mut u32,
) -> i32 {
    let mut p = wide(root);
    host_volume_root(&mut p.1);
    host!("kernel32.dll", "GetDiskFreeSpaceW": extern "system" fn(*const u16, *mut u32, *mut u32, *mut u32, *mut u32) -> i32)(
        p.ptr(),
        sectors_per_cluster,
        bytes_per_sector,
        free_clusters,
        clusters,
    )
}

pub extern "system" fn FindFirstFileW(path: *const u16, data: *mut c_void) -> Handle {
    let p = wide(path);
    host!("kernel32.dll", "FindFirstFileW": extern "system" fn(*const u16, *mut c_void) -> Handle)(
        p.ptr(),
        data,
    )
}

pub extern "system" fn FindFirstFileExW(
    path: *const u16,
    level: i32,
    data: *mut c_void,
    search: i32,
    filter: *mut c_void,
    flags: u32,
) -> Handle {
    let p = wide(path);
    host!("kernel32.dll", "FindFirstFileExW": extern "system" fn(*const u16, i32, *mut c_void, i32, *mut c_void, u32) -> Handle)(
        p.ptr(),
        level,
        data,
        search,
        filter,
        flags,
    )
}

pub extern "system" fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32 {
    let (from, to) = (wide(from), wide(to));
    host!("kernel32.dll", "MoveFileExW": extern "system" fn(*const u16, *const u16, u32) -> i32)(
        from.ptr(),
        to.ptr(),
        flags,
    )
}

pub extern "system" fn SetCurrentDirectoryA(path: *const c_char) -> i32 {
    match narrow(path) {
        Some(p) => {
            host!("kernel32.dll", "SetCurrentDirectoryW": extern "system" fn(*const u16) -> i32)(
                p.as_ptr(),
            )
        }
        None => {
            host!("kernel32.dll", "SetCurrentDirectoryA": extern "system" fn(*const c_char) -> i32)(
                path,
            )
        }
    }
}

// The rest of the path-taking file API the console exports. A narrow call
// whose results hold no text goes to the host's wide twin with the path
// decoded as the host would (the ANSI code page); one that hands text back
// (find data, volume names, search results) goes to the host's narrow
// function with the rewritten path in the ANSI code page.

/// A title's narrow path as a wide host path: rewritten when it is on a
/// virtual drive, else decoded as the host would. `None` for null.
pub(crate) fn narrow_wide(path: *const c_char) -> Option<Vec<u16>> {
    if path.is_null() {
        return None;
    }
    narrow(path).or_else(|| {
        // SAFETY: the title passes a NUL-terminated path.
        let bytes = unsafe { CStr::from_ptr(path) }.to_bytes_with_nul();
        let len = i32::try_from(bytes.len()).ok()?;
        // SAFETY: sizing call, then a call with room for `n` units.
        unsafe {
            let n = MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0);
            let mut wide = vec![0u16; usize::try_from(n).ok()?];
            MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), n);
            Some(wide)
        }
    })
}

pub(crate) fn wide_ptr(path: &Option<Vec<u16>>) -> *const u16 {
    path.as_ref().map_or(std::ptr::null(), |p| p.as_ptr())
}

/// The host path in the ANSI code page, NUL-terminated, when `path` is on
/// a virtual drive (for narrow host calls that hand text back).
pub(crate) fn narrow_host(path: *const c_char) -> Option<Vec<u8>> {
    use windows_sys::Win32::Globalization::WideCharToMultiByte;
    let wide = narrow(path)?;
    let len = i32::try_from(wide.len()).ok()?;
    // SAFETY: sizing call, then a call with room for `n` bytes; `wide` ends
    // in its NUL, which is converted too.
    unsafe {
        let n = WideCharToMultiByte(CP_ACP, 0, wide.as_ptr(), len, std::ptr::null_mut(), 0, std::ptr::null(), std::ptr::null_mut());
        let mut out = vec![0u8; usize::try_from(n).ok()?];
        WideCharToMultiByte(CP_ACP, 0, wide.as_ptr(), len, out.as_mut_ptr(), n, std::ptr::null(), std::ptr::null_mut());
        Some(out)
    }
}

pub(crate) fn narrow_ptr(host: &Option<Vec<u8>>, title: *const c_char) -> *const c_char {
    host.as_ref().map_or(title, |p| p.as_ptr().cast())
}

/// A volume root on a virtual drive (`G:\`) as the root of the host volume
/// its folder is on (`C:\`); calls that want a root refuse a folder.
pub(crate) fn host_volume_root(path: &mut Option<Vec<u16>>) {
    if let Some(host) = path
        && let [letter, colon, sep, ..] = host[..]
        && colon == u16::from(b':')
        && SEPARATORS.contains(&sep)
    {
        *host = vec![letter, colon, sep, 0];
    }
}

pub extern "system" fn SetCurrentDirectoryW(path: *const u16) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "SetCurrentDirectoryW": extern "system" fn(*const u16) -> i32)(p.ptr())
}

pub extern "system" fn CreateDirectoryA(path: *const c_char, security: *const c_void) -> i32 {
    let p = narrow_wide(path);
    host!("kernel32.dll", "CreateDirectoryW": extern "system" fn(*const u16, *const c_void) -> i32)(
        wide_ptr(&p),
        security,
    )
}
