use super::*;

pub extern "system" fn CreateDirectoryExW(
    template: *const u16,
    path: *const u16,
    security: *const c_void,
) -> i32 {
    let (template, path) = (wide(template), wide(path));
    host!("kernel32.dll", "CreateDirectoryExW": extern "system" fn(*const u16, *const u16, *const c_void) -> i32)(
        template.ptr(),
        path.ptr(),
        security,
    )
}

pub extern "system" fn CreateDirectoryExA(
    template: *const c_char,
    path: *const c_char,
    security: *const c_void,
) -> i32 {
    let (template, path) = (narrow_wide(template), narrow_wide(path));
    host!("kernel32.dll", "CreateDirectoryExW": extern "system" fn(*const u16, *const u16, *const c_void) -> i32)(
        wide_ptr(&template),
        wide_ptr(&path),
        security,
    )
}

pub extern "system" fn RemoveDirectoryA(path: *const c_char) -> i32 {
    let p = narrow_wide(path);
    host!("kernel32.dll", "RemoveDirectoryW": extern "system" fn(*const u16) -> i32)(wide_ptr(&p))
}

pub extern "system" fn SetFileAttributesA(path: *const c_char, attributes: u32) -> i32 {
    let p = narrow_wide(path);
    host!("kernel32.dll", "SetFileAttributesW": extern "system" fn(*const u16, u32) -> i32)(
        wide_ptr(&p),
        attributes,
    )
}

/// The attribute data holds no text, so the wide call fills it the same.
pub extern "system" fn GetFileAttributesExA(
    path: *const c_char,
    level: i32,
    info: *mut c_void,
) -> i32 {
    let p = narrow_wide(path);
    host!("kernel32.dll", "GetFileAttributesExW": extern "system" fn(*const u16, i32, *mut c_void) -> i32)(
        wide_ptr(&p),
        level,
        info,
    )
}

pub extern "system" fn GetDiskFreeSpaceExA(
    path: *const c_char,
    available: *mut u64,
    total: *mut u64,
    free: *mut u64,
) -> i32 {
    let p = narrow_wide(path);
    host!("kernel32.dll", "GetDiskFreeSpaceExW": extern "system" fn(*const u16, *mut u64, *mut u64, *mut u64) -> i32)(
        wide_ptr(&p),
        available,
        total,
        free,
    )
}

/// See [`GetDiskFreeSpaceW`].
pub extern "system" fn GetDiskFreeSpaceA(
    root: *const c_char,
    sectors_per_cluster: *mut u32,
    bytes_per_sector: *mut u32,
    free_clusters: *mut u32,
    clusters: *mut u32,
) -> i32 {
    let mut p = narrow(root);
    host_volume_root(&mut p);
    match p {
        Some(p) => host!("kernel32.dll", "GetDiskFreeSpaceW": extern "system" fn(*const u16, *mut u32, *mut u32, *mut u32, *mut u32) -> i32)(
            p.as_ptr(),
            sectors_per_cluster,
            bytes_per_sector,
            free_clusters,
            clusters,
        ),
        None => host!("kernel32.dll", "GetDiskFreeSpaceA": extern "system" fn(*const c_char, *mut u32, *mut u32, *mut u32, *mut u32) -> i32)(
            root,
            sectors_per_cluster,
            bytes_per_sector,
            free_clusters,
            clusters,
        ),
    }
}

/// A virtual drive's root answers as the host volume its folder is on.
pub extern "system" fn GetDriveTypeW(root: *const u16) -> u32 {
    let mut p = wide(root);
    host_volume_root(&mut p.1);
    host!("kernel32.dll", "GetDriveTypeW": extern "system" fn(*const u16) -> u32)(p.ptr())
}

/// See [`GetDriveTypeW`].
pub extern "system" fn GetDriveTypeA(root: *const c_char) -> u32 {
    let mut p = narrow(root);
    host_volume_root(&mut p);
    match p {
        Some(p) => host!("kernel32.dll", "GetDriveTypeW": extern "system" fn(*const u16) -> u32)(p.as_ptr()),
        None => host!("kernel32.dll", "GetDriveTypeA": extern "system" fn(*const c_char) -> u32)(root),
    }
}

/// A virtual drive's root answers as the host volume its folder is on.
pub extern "system" fn GetVolumeInformationW(
    root: *const u16,
    name: *mut u16,
    name_size: u32,
    serial: *mut u32,
    max_component: *mut u32,
    flags: *mut u32,
    file_system: *mut u16,
    file_system_size: u32,
) -> i32 {
    let mut p = wide(root);
    host_volume_root(&mut p.1);
    host!("kernel32.dll", "GetVolumeInformationW": extern "system" fn(*const u16, *mut u16, u32, *mut u32, *mut u32, *mut u32, *mut u16, u32) -> i32)(
        p.ptr(),
        name,
        name_size,
        serial,
        max_component,
        flags,
        file_system,
        file_system_size,
    )
}

/// See [`GetVolumeInformationW`]; names come back in the ANSI code page.
pub extern "system" fn GetVolumeInformationA(
    root: *const c_char,
    name: *mut c_char,
    name_size: u32,
    serial: *mut u32,
    max_component: *mut u32,
    flags: *mut u32,
    file_system: *mut c_char,
    file_system_size: u32,
) -> i32 {
    let mut p = narrow_host(root);
    if let Some(host) = &mut p
        && let [letter, b':', sep, ..] = host[..]
        && (sep == b'\\' || sep == b'/')
    {
        *host = vec![letter, b':', sep, 0];
    }
    host!("kernel32.dll", "GetVolumeInformationA": extern "system" fn(*const c_char, *mut c_char, u32, *mut u32, *mut u32, *mut u32, *mut c_char, u32) -> i32)(
        narrow_ptr(&p, root),
        name,
        name_size,
        serial,
        max_component,
        flags,
        file_system,
        file_system_size,
    )
}

/// The volume path comes back as the host's.
pub extern "system" fn GetVolumePathNameW(path: *const u16, out: *mut u16, len: u32) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "GetVolumePathNameW": extern "system" fn(*const u16, *mut u16, u32) -> i32)(
        p.ptr(),
        out,
        len,
    )
}

/// See [`GetVolumePathNameW`].
pub extern "system" fn GetVolumePathNameA(path: *const c_char, out: *mut c_char, len: u32) -> i32 {
    let p = narrow_host(path);
    host!("kernel32.dll", "GetVolumePathNameA": extern "system" fn(*const c_char, *mut c_char, u32) -> i32)(
        narrow_ptr(&p, path),
        out,
        len,
    )
}

/// The name made comes back as a host path, which the title can use as it
/// is.
pub extern "system" fn GetTempFileNameW(
    path: *const u16,
    prefix: *const u16,
    unique: u32,
    out: *mut u16,
) -> u32 {
    let p = wide(path);
    host!("kernel32.dll", "GetTempFileNameW": extern "system" fn(*const u16, *const u16, u32, *mut u16) -> u32)(
        p.ptr(),
        prefix,
        unique,
        out,
    )
}

/// Both the folders searched and the file may be on a virtual drive; what
/// is found comes back as a host path.
pub extern "system" fn SearchPathW(
    folders: *const u16,
    file: *const u16,
    extension: *const u16,
    len: u32,
    out: *mut u16,
    file_part: *mut *mut u16,
) -> u32 {
    let (folders, file) = (wide(folders), wide(file));
    host!("kernel32.dll", "SearchPathW": extern "system" fn(*const u16, *const u16, *const u16, u32, *mut u16, *mut *mut u16) -> u32)(
        folders.ptr(),
        file.ptr(),
        extension,
        len,
        out,
        file_part,
    )
}

/// See [`SearchPathW`].
pub extern "system" fn SearchPathA(
    folders: *const c_char,
    file: *const c_char,
    extension: *const c_char,
    len: u32,
    out: *mut c_char,
    file_part: *mut *mut c_char,
) -> u32 {
    let (f, n) = (narrow_host(folders), narrow_host(file));
    host!("kernel32.dll", "SearchPathA": extern "system" fn(*const c_char, *const c_char, *const c_char, u32, *mut c_char, *mut *mut c_char) -> u32)(
        narrow_ptr(&f, folders),
        narrow_ptr(&n, file),
        extension,
        len,
        out,
        file_part,
    )
}

/// The find data holds names, so this stays narrow.
pub extern "system" fn FindFirstFileA(path: *const c_char, data: *mut c_void) -> Handle {
    let p = narrow_host(path);
    host!("kernel32.dll", "FindFirstFileA": extern "system" fn(*const c_char, *mut c_void) -> Handle)(
        narrow_ptr(&p, path),
        data,
    )
}

/// See [`FindFirstFileA`].
pub extern "system" fn FindFirstFileExA(
    path: *const c_char,
    level: i32,
    data: *mut c_void,
    search: i32,
    filter: *mut c_void,
    flags: u32,
) -> Handle {
    let p = narrow_host(path);
    host!("kernel32.dll", "FindFirstFileExA": extern "system" fn(*const c_char, i32, *mut c_void, i32, *mut c_void, u32) -> Handle)(
        narrow_ptr(&p, path),
        level,
        data,
        search,
        filter,
        flags,
    )
}

pub extern "system" fn MoveFileW(from: *const u16, to: *const u16) -> i32 {
    let (from, to) = (wide(from), wide(to));
    host!("kernel32.dll", "MoveFileW": extern "system" fn(*const u16, *const u16) -> i32)(
        from.ptr(),
        to.ptr(),
    )
}

pub extern "system" fn MoveFileA(from: *const c_char, to: *const c_char) -> i32 {
    let (from, to) = (narrow_wide(from), narrow_wide(to));
    host!("kernel32.dll", "MoveFileW": extern "system" fn(*const u16, *const u16) -> i32)(
        wide_ptr(&from),
        wide_ptr(&to),
    )
}

pub extern "system" fn MoveFileExA(from: *const c_char, to: *const c_char, flags: u32) -> i32 {
    let (from, to) = (narrow_wide(from), narrow_wide(to));
    host!("kernel32.dll", "MoveFileExW": extern "system" fn(*const u16, *const u16, u32) -> i32)(
        wide_ptr(&from),
        wide_ptr(&to),
        flags,
    )
}

pub extern "system" fn CopyFileW(from: *const u16, to: *const u16, fail_if_exists: i32) -> i32 {
    let (from, to) = (wide(from), wide(to));
    host!("kernel32.dll", "CopyFileW": extern "system" fn(*const u16, *const u16, i32) -> i32)(
        from.ptr(),
        to.ptr(),
        fail_if_exists,
    )
}

pub extern "system" fn CopyFileA(from: *const c_char, to: *const c_char, fail_if_exists: i32) -> i32 {
    let (from, to) = (narrow_wide(from), narrow_wide(to));
    host!("kernel32.dll", "CopyFileW": extern "system" fn(*const u16, *const u16, i32) -> i32)(
        wide_ptr(&from),
        wide_ptr(&to),
        fail_if_exists,
    )
}

pub extern "system" fn CopyFileExW(
    from: *const u16,
    to: *const u16,
    progress: *const c_void,
    data: *mut c_void,
    cancel: *mut i32,
    flags: u32,
) -> i32 {
    let (from, to) = (wide(from), wide(to));
    host!("kernel32.dll", "CopyFileExW": extern "system" fn(*const u16, *const u16, *const c_void, *mut c_void, *mut i32, u32) -> i32)(
        from.ptr(),
        to.ptr(),
        progress,
        data,
        cancel,
        flags,
    )
}

pub extern "system" fn CopyFileExA(
    from: *const c_char,
    to: *const c_char,
    progress: *const c_void,
    data: *mut c_void,
    cancel: *mut i32,
    flags: u32,
) -> i32 {
    let (from, to) = (narrow_wide(from), narrow_wide(to));
    host!("kernel32.dll", "CopyFileExW": extern "system" fn(*const u16, *const u16, *const c_void, *mut c_void, *mut i32, u32) -> i32)(
        wide_ptr(&from),
        wide_ptr(&to),
        progress,
        data,
        cancel,
        flags,
    )
}

pub extern "system" fn CopyFile2(from: *const u16, to: *const u16, params: *const c_void) -> i32 {
    let (from, to) = (wide(from), wide(to));
    host!("kernel32.dll", "CopyFile2": extern "system" fn(*const u16, *const u16, *const c_void) -> i32)(
        from.ptr(),
        to.ptr(),
        params,
    )
}

pub extern "system" fn ReplaceFileW(
    replaced: *const u16,
    replacement: *const u16,
    backup: *const u16,
    flags: u32,
    exclude: *mut c_void,
    reserved: *mut c_void,
) -> i32 {
    let (replaced, replacement, backup) = (wide(replaced), wide(replacement), wide(backup));
    host!("kernel32.dll", "ReplaceFileW": extern "system" fn(*const u16, *const u16, *const u16, u32, *mut c_void, *mut c_void) -> i32)(
        replaced.ptr(),
        replacement.ptr(),
        backup.ptr(),
        flags,
        exclude,
        reserved,
    )
}

pub extern "system" fn ReplaceFileA(
    replaced: *const c_char,
    replacement: *const c_char,
    backup: *const c_char,
    flags: u32,
    exclude: *mut c_void,
    reserved: *mut c_void,
) -> i32 {
    let (replaced, replacement, backup) =
        (narrow_wide(replaced), narrow_wide(replacement), narrow_wide(backup));
    host!("kernel32.dll", "ReplaceFileW": extern "system" fn(*const u16, *const u16, *const u16, u32, *mut c_void, *mut c_void) -> i32)(
        wide_ptr(&replaced),
        wide_ptr(&replacement),
        wide_ptr(&backup),
        flags,
        exclude,
        reserved,
    )
}

// The C runtime (ucrtbase, which the title's CRT imports bind to).

pub extern "C" fn _wfopen(path: *const u16, mode: *const u16) -> File {
    let p = wide(path);
    host!("ucrtbase.dll", "_wfopen": extern "C" fn(*const u16, *const u16) -> File)(p.ptr(), mode)
}

pub extern "C" fn _wfopen_s(out: *mut File, path: *const u16, mode: *const u16) -> i32 {
    let p = wide(path);
    host!("ucrtbase.dll", "_wfopen_s": extern "C" fn(*mut File, *const u16, *const u16) -> i32)(
        out,
        p.ptr(),
        mode,
    )
}

pub extern "C" fn _wfsopen(path: *const u16, mode: *const u16, share: i32) -> File {
    let p = wide(path);
    host!("ucrtbase.dll", "_wfsopen": extern "C" fn(*const u16, *const u16, i32) -> File)(
        p.ptr(),
        mode,
        share,
    )
}
