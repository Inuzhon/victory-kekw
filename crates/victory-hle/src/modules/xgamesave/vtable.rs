use super::*;

pub(crate) static INIT: u8 = 0;
pub(crate) static QUOTA_CALL: u8 = 0;
pub(crate) static DELETE: u8 = 0;
pub(crate) static READ: u8 = 0;
pub(crate) static SUBMIT: u8 = 0;

pub(crate) extern "system" fn initialize_async(
    _: This,
    _user: *const c_void,
    config: *const c_char,
    _sync_on_demand: bool,
    block: *mut AsyncBlock,
) -> HRESULT {
    let saves = runtime::title().saves();
    let result = if saves.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        Err(NO_ACCESS)
    } else {
        Provider::open(&saves, text(config).as_deref()).map(|p| xasync::bytes(give(p)))
    };
    xasync::finished_with(block, (&raw const INIT).cast(), result)
}
pub(crate) extern "system" fn initialize_result(
    _: This,
    block: *mut AsyncBlock,
    out: *mut *mut Provider,
) -> HRESULT {
    xasync::result(block, (&raw const INIT).cast(), out)
}
pub(crate) extern "system" fn close_provider(_: This, provider: *mut Provider) {
    take(provider);
}

pub(crate) extern "system" fn quota_async(
    _: This,
    provider: *const Provider,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = get(provider)
        .ok_or(E_INVALIDARG)
        .map(|p| xasync::bytes(p.remaining() as i64));
    xasync::finished_with(block, (&raw const QUOTA_CALL).cast(), result)
}
pub(crate) extern "system" fn quota_result(_: This, block: *mut AsyncBlock, out: *mut i64) -> HRESULT {
    xasync::result(block, (&raw const QUOTA_CALL).cast(), out)
}

pub(crate) extern "system" fn delete_async(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let hr = match (get(provider), text(name)) {
        (Some(p), Some(name)) if valid_container(&name) => delete(&p.root, &name),
        (Some(_), Some(_)) => INVALID_CONTAINER_NAME,
        _ => E_INVALIDARG,
    };
    xasync::finished(block, (&raw const DELETE).cast(), hr)
}
pub(crate) extern "system" fn delete_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const DELETE).cast(), 0, none, none.cast())
}

/// Reports the container if it exists; a missing one is no error, the
/// callback just does not run.
pub(crate) extern "system" fn container_info(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(name), Some(callback)) = (get(provider), text(name), callback) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    report(&p.root, |n| n == name, context, callback);
    S_OK
}

pub(crate) extern "system" fn enumerate_containers(
    _: This,
    provider: *const Provider,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(callback)) = (get(provider), callback) else {
        return E_INVALIDARG;
    };
    report(&p.root, |_| true, context, callback);
    S_OK
}

/// The container exists once an update to it is submitted.
pub(crate) extern "system" fn create_container(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    out: *mut *mut Container,
) -> HRESULT {
    let (Some(p), Some(name)) = (get(provider), text(name)) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    put(out, give(p.container(&name)))
}
pub(crate) extern "system" fn close_container(_: This, container: *mut Container) {
    take(container);
}

pub(crate) extern "system" fn enumerate_blobs(
    _: This,
    container: *const Container,
    prefix: *const c_char,
    context: *mut c_void,
    callback: Option<BlobCallback>,
) -> HRESULT {
    let (Some(c), Some(callback)) = (get(container), callback) else {
        return E_INVALIDARG;
    };
    let prefix = text(prefix).unwrap_or_default();
    let blobs = {
        let _saves = saves_lock();
        let version = current_named(&c.dir, &c.name).ok().flatten();
        version.map(|v| v.sizes()).unwrap_or_default()
    };
    for (name, size) in blobs.into_iter().filter(|(n, _)| n.starts_with(&prefix)) {
        let name = cstring(&name);
        let info = BlobInfo {
            name: name.as_ptr(),
            size: size as u32,
        };
        if !callback(&info, context) {
            break;
        }
    }
    S_OK
}

pub(crate) extern "system" fn read_blobs(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: *mut u32,
    size: usize,
    out: *mut u8,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    // SAFETY: the title passes its count.
    let wanted = unsafe { count.as_ref() }.copied().unwrap_or(0);
    let blobs = match read(c, names(blob_names, wanted)) {
        Ok(blobs) => blobs,
        Err(hr) => return hr,
    };
    let bytes = layout(&blobs, out as usize);
    if out.is_null() || size < bytes.len() {
        return BUFFER_TOO_SMALL;
    }
    // SAFETY: the buffer holds `size` bytes, checked above.
    unsafe { out.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
    put(count, blobs.len() as u32)
}

/// Read at once; the result holds the layout with pointers relative to the
/// title's buffer, fixed up when the title takes it.
pub(crate) extern "system" fn read_async(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = match get(container) {
        Some(c) => read(c, names(blob_names, count)).map(|blobs| layout(&blobs, 0)),
        None => Err(E_INVALIDARG),
    };
    xasync::finished_with(block, (&raw const READ).cast(), result)
}
pub(crate) extern "system" fn read_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    out: *mut u8,
    count: *mut u32,
) -> HRESULT {
    let mut used = 0;
    let hr = xasync::XAsyncGetResult(block, (&raw const READ).cast(), size, out.cast(), &mut used);
    // The documented error for a small buffer; the result stays for a
    // retry with a larger one.
    if hr == xasync::E_NOT_SUFFICIENT_BUFFER {
        return BUFFER_TOO_SMALL;
    }
    if hr < 0 {
        return hr;
    }
    // The first name follows the blob array, so its offset gives the count.
    let blobs = if used == 0 {
        0
    } else {
        // SAFETY: the result holds at least one blob entry.
        unsafe { out.cast::<usize>().read_unaligned() / BLOB }
    };
    for i in 0..blobs {
        for field in [0, 16] {
            // SAFETY: within the blob array just written.
            unsafe {
                let p = out.add(i * BLOB + field).cast::<usize>();
                p.write_unaligned(p.read_unaligned() + out as usize);
            }
        }
    }
    put(count, blobs as u32)
}

pub(crate) extern "system" fn create_update(
    _: This,
    container: *const Container,
    display: *const c_char,
    out: *mut *mut Update,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    put(
        out,
        give(Update {
            name: c.name.clone(),
            dir: c.dir.clone(),
            display: text(display),
            changes: Vec::new(),
        }),
    )
}
pub(crate) extern "system" fn close_update(_: This, update: *mut Update) {
    take(update);
}

pub(crate) extern "system" fn write_blob(
    _: This,
    update: *mut Update,
    name: *const c_char,
    data: *const u8,
    size: usize,
) -> HRESULT {
    // SAFETY: a handle we gave out; the title does not use it concurrently.
    let (Some(update), Some(name)) = (unsafe { update.as_mut() }, text(name)) else {
        return E_INVALIDARG;
    };
    if name.is_empty() || (data.is_null() && size > 0) {
        return E_INVALIDARG;
    }
    if size > MAX_UPDATE {
        return UPDATE_TOO_BIG;
    }
    let data = if size == 0 {
        Vec::new()
    } else {
        // SAFETY: the title passes `size` bytes.
        unsafe { std::slice::from_raw_parts(data, size) }.to_vec()
    };
    update.changes.push((name, Some(data)));
    S_OK
}

pub(crate) extern "system" fn delete_blob(_: This, update: *mut Update, name: *const c_char) -> HRESULT {
    // SAFETY: as in `write_blob`.
    match (unsafe { update.as_mut() }, text(name)) {
        (Some(update), Some(name)) if !name.is_empty() => {
            update.changes.push((name, None));
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

pub(crate) extern "system" fn submit_async(_: This, update: *const Update, block: *mut AsyncBlock) -> HRESULT {
    let hr = get(update).map_or(E_INVALIDARG, Update::submit);
    xasync::finished(block, (&raw const SUBMIT).cast(), hr)
}
pub(crate) extern "system" fn submit_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const SUBMIT).cast(), 0, none, none.cast())
}

// The blocking calls, which the GDK's samples use as much as the async ones.

pub(crate) extern "system" fn initialize(
    _: This,
    _user: *const c_void,
    config: *const c_char,
    _sync_on_demand: bool,
    out: *mut *mut Provider,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; null until the provider is made.
    unsafe { out.write(std::ptr::null_mut()) };
    let saves = runtime::title().saves();
    if saves.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        return NO_ACCESS;
    }
    match Provider::open(&saves, text(config).as_deref()) {
        Ok(p) => put(out, give(p)),
        Err(hr) => hr,
    }
}
pub(crate) extern "system" fn quota(_: This, provider: *const Provider, out: *mut i64) -> HRESULT {
    get(provider).map_or(E_INVALIDARG, |p| put(out, p.remaining() as i64))
}
pub(crate) extern "system" fn delete_container(_: This, provider: *const Provider, name: *const c_char) -> HRESULT {
    match (get(provider), text(name)) {
        (Some(p), Some(name)) if valid_container(&name) => delete(&p.root, &name),
        (Some(_), Some(_)) => INVALID_CONTAINER_NAME,
        _ => E_INVALIDARG,
    }
}
/// The containers whose names start with `prefix`.
pub(crate) extern "system" fn containers_by_name(
    _: This,
    provider: *const Provider,
    prefix: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(callback)) = (get(provider), callback) else {
        return E_INVALIDARG;
    };
    let prefix = text(prefix).unwrap_or_default();
    report(&p.root, |n| n.starts_with(&prefix), context, callback);
    S_OK
}
/// Every blob of the container.
pub(crate) extern "system" fn all_blobs(
    this: This,
    container: *const Container,
    context: *mut c_void,
    callback: Option<BlobCallback>,
) -> HRESULT {
    enumerate_blobs(this, container, std::ptr::null(), context, callback)
}
pub(crate) extern "system" fn submit(_: This, update: *const Update) -> HRESULT {
    get(update).map_or(E_INVALIDARG, Update::submit)
}

/// The folder `XGameSaveFiles` keeps the only user's files of a
/// configuration in (none: "default"), apart from the container saves.
pub(crate) fn files_folder(config: Option<&str>) -> Option<PathBuf> {
    let saves = runtime::title().saves();
    if saves.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        return None;
    }
    Some(files_folder_in(&saves, config))
}

pub(crate) fn files_folder_in(saves: &Path, config: Option<&str>) -> PathBuf {
    let config = config.filter(|c| !c.is_empty()).unwrap_or("default");
    saves
        .join("files")
        .join(format!("{:016X}", xuser::XUID))
        .join(file_name(config))
}

pub(crate) static FILES_FOLDER: u8 = 0;

/// `XGameSaveFilesGetFolderWithUiAsync(user, config, block)`: no UI on an
/// offline console with one user; the folder, made if need be, as the root
/// of a drive of its own, as persistent local storage is (`storage`).
pub(crate) extern "system" fn files_folder_async(
    _: This,
    _user: *const c_void,
    config: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let folder = files_folder(text(config).as_deref()).ok_or(NO_ACCESS);
    let result = folder.and_then(|dir| {
        std::fs::create_dir_all(&dir).map_err(|_| NO_ACCESS)?;
        #[cfg(windows)]
        let path = super::super::files::mount(&dir).map(|letter| format!("{letter}:\\"));
        #[cfg(not(windows))]
        let path = Some(dir.display().to_string());
        let mut bytes = path.ok_or(NO_ACCESS)?.into_bytes();
        bytes.push(0);
        Ok(bytes)
    });
    xasync::finished_with(block, (&raw const FILES_FOLDER).cast(), result)
}

/// The folder's path, NUL included, into the title's `size` bytes.
pub(crate) extern "system" fn files_folder_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    out: *mut c_char,
) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(
        block,
        (&raw const FILES_FOLDER).cast(),
        size,
        out.cast(),
        none,
    )
}

/// The quota left to a configuration's files: [`QUOTA`] less what its
/// folder holds, or less if the host disk is fuller.
pub(crate) extern "system" fn files_quota(
    _: This,
    _user: *const c_void,
    config: *const c_char,
    out: *mut i64,
) -> HRESULT {
    let Some(dir) = files_folder(text(config).as_deref()) else {
        return NO_ACCESS;
    };
    let used = storage::used_bytes(&dir);
    let left = QUOTA.saturating_sub(used).min(storage::disk_free(&dir));
    put(out, left as i64)
}

pub(crate) static VTABLE: Methods<41> = with_spare([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    initialize as *const (),           // 0x18
    initialize_async as *const (),     // 0x20
    initialize_result as *const (),    // 0x28
    close_provider as *const (),       // 0x30
    quota as *const (),                // 0x38
    quota_async as *const (),          // 0x40
    quota_result as *const (),         // 0x48
    delete_container as *const (),     // 0x50
    delete_async as *const (),         // 0x58
    delete_result as *const (),        // 0x60
    container_info as *const (),       // 0x68
    enumerate_containers as *const (), // 0x70
    containers_by_name as *const (),   // 0x78 by name prefix
    create_container as *const (),     // 0x80
    close_container as *const (),      // 0x88
    all_blobs as *const (),            // 0x90 all blob info
    enumerate_blobs as *const (),      // 0x98 by name prefix
    read_blobs as *const (),           // 0xa0
    read_async as *const (),           // 0xa8
    read_result as *const (),          // 0xb0
    create_update as *const (),        // 0xb8
    close_update as *const (),         // 0xc0
    write_blob as *const (),           // 0xc8
    delete_blob as *const (),          // 0xd0
    submit as *const (),               // 0xd8
    submit_async as *const (),         // 0xe0
    submit_result as *const (),        // 0xe8
    files_folder_async as *const (),           // 0xf0 XGameSaveFilesGetFolderWithUiAsync
    files_folder_result as *const (),          // 0xf8 XGameSaveFilesGetFolderWithUiResult
    files_quota as *const (),                  // 0x100 XGameSaveFilesGetRemainingQuota
]);
