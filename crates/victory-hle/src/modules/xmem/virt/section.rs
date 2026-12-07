use super::*;

impl Section {
pub(crate) fn new(size: usize, pages: usize, dir: Option<&Path>) -> io::Result<Self> {
    let backing = if let Some(dir) = dir {
        let file = page_file(dir)?;
        let mut returned = 0;
        // SAFETY: a new writable file; no input or output buffer.
        if unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        file.set_len(size as u64)?;
        Some(file)
    } else {
        None
    };
    // Wine already implements a committed pagefile section as a sparse
    // file. On Windows, reserve pagefile-backed sections until mapped.
    // A real file mapping takes neither SEC_COMMIT nor SEC_RESERVE.
    let flags = if backing.is_some() {
        0
    } else if on_wine() {
        SEC_COMMIT
    } else {
        SEC_RESERVE
    };
    // SAFETY: an unnamed section of our file, or the system pagefile as
    // before. The File remains owned by this Section on success.
    let handle = unsafe {
        CreateFileMappingW(
            backing
                .as_ref()
                .map_or(INVALID_HANDLE_VALUE, AsRawHandle::as_raw_handle),
            std::ptr::null(),
            PAGE_READWRITE | flags,
            (size as u64 >> 32) as u32,
            size as u32,
            std::ptr::null(),
        )
    };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(Self {
        handle,
        pages,
        backing,
        reserved: flags == SEC_RESERVE,
        window: OnceLock::new(),
        committed: (0..pages.div_ceil(64))
            .map(|_| std::sync::atomic::AtomicU64::new(0))
            .collect(),
    })
}

/// File-backed sections are deliberately not eligible for native GPU
/// heap imports: a successful host API call is not proof that this
/// backing preserves GPU-visible bytes under Wine.
pub(crate) fn native_gpu_importable(&self) -> bool {
    self.backing.is_none()
}

pub(crate) fn commit_view(&self, base: usize, len: usize) -> bool {
    !self.reserved || commit(base, len)
}

/// Where bytes of `n` pages from page `index` on can be written,
/// whether or not the pages are mapped anywhere, committed.
///
/// Every DirectStorage write mapped a view of its pages, committed it,
/// faulted each of its 4 KiB pages in and unmapped it again, all of it
/// under the process's one address-space lock, with 24 workers, the
/// title's own mapping calls (about 100,000 views of one page) and our
/// guards asking for the same lock. One view of the section, kept,
/// costs that once per page.
/// `VICTORY_SECTION_WINDOW=0`: a view for each write, as before.
pub(crate) fn window(&self, index: usize, n: usize) -> Option<usize> {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_SECTION_WINDOW").is_none_or(|v| v != "0"));
    if !*ON || index + n > self.pages {
        return None;
    }
    let base = *self.window.get_or_init(|| {
        // SAFETY: the whole of a section we own.
        unsafe { MapViewOfFile(self.handle, FILE_MAP_WRITE, 0, 0, self.pages * PAGE) }.Value as usize
    });
    if base == 0 {
        return None;
    }
    let missing = |page: usize| self.committed[page / 64].load(Ordering::Acquire) >> (page % 64) & 1 == 0;
    let mut page = index;
    while page < index + n {
        if !missing(page) {
            page += 1;
            continue;
        }
        let run = (page..index + n).take_while(|&p| missing(p)).count();
        if run == 0 {
            continue; // another worker committed it meanwhile
        }
        if !self.commit_view(base + page * PAGE, run * PAGE) {
            return None;
        }
        for p in page..page + run {
            self.committed[p / 64].fetch_or(1 << (p % 64), Ordering::AcqRel);
        }
        page += run;
    }
    Some(base + index * PAGE)
}

/// Commits the pages from `index` on that a view at `base` shows, unless
/// all of them are ([`lean`]): committed for one view is for all.
pub(crate) fn commit_shown(&self, index: usize, base: usize, len: usize) -> bool {
    use std::sync::atomic::Ordering;
    let pages = index..(index + len / PAGE).min(self.pages);
    let bit = |p: usize| (&self.committed[p / 64], 1 << (p % 64));
    let done = || {
        pages.clone().all(|p| {
            let (word, bit) = bit(p);
            word.load(Ordering::Acquire) & bit != 0
        })
    };
    if lean() && done() {
        return true;
    }
    if self.reserved && !counted(Call::Commit, || commit(base, len)) {
        return false;
    }
    for p in pages {
        let (word, bit) = bit(p);
        word.fetch_or(bit, Ordering::AcqRel);
    }
    true
}
}
