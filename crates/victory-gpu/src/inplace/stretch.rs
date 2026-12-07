use super::*;

pub(crate) fn cover_in(views: &BTreeMap<usize, (usize, usize, u64)>, at: usize, len: usize) -> Cover {
    let end = at + len.max(1);
    let Some((&base, &(bytes, section, offset))) = views.range(..=at).next_back().filter(|(base, view)| *base + view.0 > at) else {
        return Cover::None;
    };
    let first = (section, offset + (at - base) as u64);
    let (mut reached, mut one) = (base + bytes, true);
    while reached < end {
        let Some(&(bytes, s, o)) = views.get(&reached) else {
            return Cover::Holes;
        };
        one &= s == first.0 && o == first.1 + (reached - at) as u64;
        reached += bytes;
    }
    if one { Cover::Run(first.0, first.1) } else { Cover::Scattered }
}

/// [`Cover`] of `[at, at + len)` by the title's views as they are now.
pub(crate) fn cover(at: usize, len: usize) -> Cover {
    cover_in(&views().views, at, len)
}

/// Diagnostics: the views over `[at, at + len)` as runs (address, bytes,
/// section, offset), joined where one continues the last; the first 24.
pub(crate) fn cover_layout(at: usize, len: usize) -> String {
    let v = views();
    let end = at + len;
    let mut runs: Vec<(usize, usize, usize, u64)> = Vec::new();
    let start = v.views.range(..=at).next_back().map_or(at, |(&b, _)| b);
    for (&base, &(bytes, section, offset)) in v.views.range(start..end) {
        if base + bytes <= at {
            continue;
        }
        match runs.last_mut() {
            Some(r) if r.0 + r.1 == base && r.2 == section && r.3 + r.1 as u64 == offset => r.1 += bytes,
            _ => runs.push((base, bytes, section, offset)),
        }
    }
    let shown: Vec<String> = runs.iter().take(24).map(|r| format!("{:#x}+{:#x}=s{:#x}@{:#x}", r.0, r.1, r.2, r.3)).collect();
    format!("{} runs: {}", runs.len(), shown.join(" "))
}

/// The whole stretch of views around `[at, at + len)` that follow one
/// another in memory and in one section alike, if the range is one run of a
/// section ([`Cover::Run`]): its first address, its bytes, the section and
/// the offset of its first byte in it.
pub(crate) fn stretch_in(views: &BTreeMap<usize, (usize, usize, u64)>, at: usize, len: usize) -> Option<(usize, usize, usize, u64)> {
    let Cover::Run(section, offset) = cover_in(views, at, len) else {
        return None;
    };
    // Every view of the stretch has the same address less section offset.
    let delta = at as i128 - offset as i128;
    let follows = |a: usize, s: usize, o: u64| s == section && a as i128 - o as i128 == delta;
    let (&first, &(n, _, _)) = views.range(..=at).next_back()?;
    let mut start = first;
    for (&a, &(n, s, o)) in views.range(..first).rev() {
        if a + n != start || !follows(a, s, o) {
            break;
        }
        start = a;
    }
    let mut stop = first + n;
    for (&a, &(n, s, o)) in views.range(first + 1..) {
        if a != stop || !follows(a, s, o) {
            break;
        }
        stop = a + n;
    }
    Some((start, stop - start, section, (start as i128 - delta) as u64))
}

pub(crate) fn importable_stretch_in(v: &Views, at: usize, len: usize) -> Option<(usize, usize, usize, u64)> {
    let found @ (first, bytes, section, _) = stretch_in(&v.views, at, len)?;
    let identity = *v.identities.get(&first)?;
    let current = v
        .sections
        .iter()
        .find(|s| s.0 == section && s.3 == identity.generation)?;
    if identity.handle != section || !identity.native_importable || !current.2 {
        return None;
    }
    let stop = first.checked_add(bytes)?;
    if v
        .views
        .range(first..stop)
        .any(|(&base, _)| v.identities.get(&base) != Some(&identity))
    {
        return None;
    }
    Some(found)
}

/// A whole stretch of views, only when every contributing view belongs to
/// the same currently registered, native-import-eligible section. The
/// returned section handle is a duplicate tied to that object, not merely
/// its recyclable numeric handle.
pub(crate) fn native_stretch(at: usize, len: usize) -> Option<NativeStretch> {
    let v = views();
    let (first, bytes, section, offset) = importable_stretch_in(&v, at, len)?;
    // SAFETY: a process pseudo-handle needs no closing.
    let process = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
    let mut duplicate: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
    // SAFETY: the registered handle remains open while its title view
    // exists; source and target are this process.
    let copied = unsafe {
        windows_sys::Win32::Foundation::DuplicateHandle(
            process,
            section as _,
            process,
            &mut duplicate,
            0,
            0,
            windows_sys::Win32::Foundation::DUPLICATE_SAME_ACCESS,
        )
    };
    if copied == 0 {
        return None;
    }
    Some(NativeStretch {
        first,
        bytes,
        section: duplicate,
        offset,
    })
}

/// Another address of the title memory `[at, at + len)`, if it is a view of
/// the title's pages, all of it one run of a section: in a view of ours of
/// the whole section, which is never guarded (`crate::watch`) nor changed.
///
/// The section's pages are reserved and the runtime commits each before it
/// shows it, which holds for every view of the section. The caller holds
/// `crate::watch::title_memory_reading`: until it lets go the title sees
/// the same pages at `at`.
pub(crate) fn beside(at: usize, len: usize) -> Option<usize> {
    let end = at.saturating_add(len.max(1));
    if end <= VIEWS_MIN.load(Ordering::Acquire) || at >= VIEWS_MAX.load(Ordering::Acquire) {
        return None;
    }
    let known = {
        let v = views();
        let Cover::Run(section, offset) = cover_in(&v.views, at, len) else {
            return None;
        };
        v.whole.iter().find(|w| w.0 == section).map(|w| (w.1, offset))
    };
    if let Some((base, offset)) = known {
        return (base != 0).then(|| base + offset as usize);
    }
    let mut v = views_mut();
    let Cover::Run(section, offset) = cover_in(&v.views, at, len) else {
        return None;
    };
    let base = match v.whole.iter().find(|w| w.0 == section) {
        Some(w) => w.1,
        None => {
            let &(_, bytes, _, _) = v.sections.iter().find(|s| s.0 == section)?;
            // SAFETY: the whole of a section the runtime made; a view the
            // title sees is of it, so its handle is open.
            let base = unsafe { mem::MapViewOfFile(section as _, mem::FILE_MAP_WRITE, 0, 0, bytes as usize) }.Value as usize;
            if base == 0 {
                tracing::warn!(error = %std::io::Error::last_os_error(), "no view of the title's pages beside its own");
            }
            v.whole.push((section, base));
            base
        }
    };
    (base != 0).then(|| base + offset as usize)
}

/// Our own address of the 64 KiB page the title sees at `page` ([`beside`]),
/// and every address the title sees it at (0: no more); `None` if the page is
/// in no view of a section, or in very many. While the caller holds
/// `crate::watch::title_memory_reading`.
pub(crate) fn beside_page(page: usize) -> Option<(usize, [usize; 8])> {
    if page.saturating_add(K64) <= VIEWS_MIN.load(Ordering::Acquire) || page >= VIEWS_MAX.load(Ordering::Acquire) {
        return None;
    }
    for asked in [false, true] {
        {
            let v = views();
            let (&base, &(bytes, section, offset)) = v.views.range(..=page).next_back()?;
            let within = page.wrapping_sub(base);
            if within >= bytes || !within.is_multiple_of(K64) {
                return None;
            }
            let offset = offset + within as u64;
            if let Some(whole) = v.whole.iter().find(|w| w.0 == section) {
                let mut shown = [0; 8];
                let all = v.pages.get(&(section, offset))?;
                shown.get_mut(..all.len())?.copy_from_slice(all);
                return (whole.1 != 0).then(|| (whole.1 + offset as usize, shown));
            }
        }
        if asked || beside(page, K64).is_none() {
            return None;
        }
    }
    None
}

/// Whether every page of `[at, at + len)` is committed. `at` may be an address of the title's or
/// of a view of ours: a view's pages are committed as a section's pages are.
pub(crate) fn committed(at: usize, len: usize) -> bool {
    let mut here = at;
    while here < at.saturating_add(len) {
        // SAFETY: plain data filled in by the query.
        let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { mem::VirtualQuery(here as *const c_void, &mut info, size_of_val(&info)) } == 0 || info.State != mem::MEM_COMMIT {
            return false;
        }
        here = (info.BaseAddress as usize).saturating_add(info.RegionSize);
    }
    true
}

/// Whether `[at, at + len)` is private memory, all committed and
/// read-write: what [`From::Part`] takes. One question to Windows (it
/// walks the page tables to the end of the pages that share the first
/// one's state: a millisecond in the title's big blocks, so ask when a
/// copy is made, not when it is used).
pub(crate) fn private_whole(at: usize, len: usize) -> bool {
    // SAFETY: plain data filled in by the query.
    let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { mem::VirtualQuery(at as *const c_void, &mut info, size_of_val(&info)) };
    n != 0
        && info.State == mem::MEM_COMMIT
        && info.Type == mem::MEM_PRIVATE
        && info.Protect == mem::PAGE_READWRITE
        && (info.BaseAddress as usize).saturating_add(info.RegionSize) >= at.saturating_add(len)
}

pub(crate) fn hr<T>(result: &windows::core::Result<T>) -> String {
    match result {
        Ok(_) => "ok".to_owned(),
        Err(e) => format!("REFUSED {:#010x} ({})", e.code().0, e.message().trim()),
    }
}

pub(crate) fn fill(at: *mut u8, len: usize, seed: u8) {
    for i in 0..len {
        // SAFETY: the caller's own committed memory of `len` bytes.
        unsafe { at.add(i).write((i as u8).wrapping_mul(31).wrapping_add(seed)) };
    }
}

pub(crate) fn same(at: *const u8, bytes: &[u8]) -> bool {
    // SAFETY: the caller's own committed memory of that length.
    unsafe { std::slice::from_raw_parts(at, bytes.len()) == bytes }
}

/// The process's working set in MB.
pub(crate) fn working_set_mb() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    let mut counters = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(windows_sys::Win32::System::Threading::GetCurrentProcess(), &mut counters, counters.cb) };
    counters.WorkingSetSize as u64 >> 20
}
