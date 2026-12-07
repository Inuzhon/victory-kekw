use super::*;

/// Lets go of a title texture's staging buffer (lists that recorded an
/// upload from it hold it until they have run); the next upload makes one
/// anew.
pub(crate) fn unstage(resource: This) {
    let mut map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = map.as_mut() {
        map.remove(&(resource as usize));
    }
}

/// Where a staged title texture's memory is: address and bytes.
pub(crate) fn staged_memory(resource: This) -> Option<(u64, u64)> {
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let (at, len) = map.as_ref()?.get(&(resource as usize))?.memory();
    Some((at as u64, len as u64))
}

/// `VICTORY_FULL_FINGERPRINT=1` (off by default): [`fingerprint`] hashes
/// all of a texture's memory. Its three windows hold the small levels at
/// the start and two pieces of the largest level, which takes the rest and
/// lies last: two textures of one size whose small levels are the same and
/// whose largest level differs between the windows (a streamer that puts
/// another variant of a shirt in the same pages, or writes the largest
/// level again in place) print the same, and the recheck keeps the old one
/// up. The largest level is about three quarters of a 2D texture's bytes,
/// so it is hashed whole only with all the rest.
pub(crate) fn full_fingerprint() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FULL_FINGERPRINT").is_some_and(|v| v == "1"))
}

/// A fingerprint of the title memory `[at, at + len)`, never 0: of all of
/// it up to 48 KiB, else of 16 KiB at its start, its middle and its end
/// (a texture streams in whole mips; the small ones lie first), or of all
/// of it a megabyte at a time with [`full_fingerprint`]. Read through the
/// kernel, so pages not there count as zeros.
pub(crate) fn fingerprint(at: u64, len: u64) -> u64 {
    const WINDOW: usize = 16 << 10;
    const PIECE: usize = 1 << 20;
    thread_local! {
        static READ: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let len = len as usize;
    let full = full_fingerprint();
    let mut print = 0u128;
    READ.with(|read| {
        let mut read = read.borrow_mut();
        read.resize(if full { PIECE } else { 3 * WINDOW }, 0);
        let mut take = |from: usize, bytes: usize| {
            read[..bytes].fill(0);
            crate::host::copy_mapped(read.as_mut_ptr(), (at as usize + from) as *const u8, bytes, false);
            print = print.rotate_left(37) ^ digest(&read[..bytes]).0;
        };
        if full {
            for from in (0..len).step_by(PIECE) {
                take(from, PIECE.min(len - from));
            }
        } else if len <= 3 * WINDOW {
            take(0, len);
        } else {
            take(0, WINDOW);
            take((len / 2) & !0xfff, WINDOW);
            take(len - WINDOW, WINDOW);
        }
    });
    let first = (print as u64 ^ (print >> 64) as u64).to_le_bytes();
    u64::from_le_bytes(first) | 1
}

/// Whether a title texture has a staging buffer: a list recorded its
/// upload, and the lists that sample it check it at submission.
/// For the frame listing: whether a list has uploaded `resource`'s staging
/// buffer, and whether it was detiled since. None: it has none.
#[cfg(feature = "diagnostics")]
pub(crate) fn staged_state(resource: This) -> Option<(bool, bool)> {
    use std::sync::atomic::Ordering::Relaxed;
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let staging = map.as_ref()?.get(&(resource as usize))?;
    Some((staging.uploaded.load(Relaxed), staging.dirty.load(Relaxed)))
}

/// The first level a title texture's staging buffer holds; `u32::MAX`
/// without one.
pub(crate) fn staged_from(resource: This) -> u32 {
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    map.as_ref()
        .and_then(|map| map.get(&(resource as usize)))
        .map_or(u32::MAX, |s| s.first)
}

/// Whether the levels from `first` on of `resource`'s host copy were filled
/// from the bytes title memory holds now: an upload would bring nothing new.
/// (Of 787 repeated uploads of a frame that streams 398 were equal in every
/// byte, and a texture uploaded again costs a staging buffer, a detiling and
/// a copy more than this look.) `VICTORY_TEXTURE_SAME=0`: not asked.
pub(crate) fn unchanged(resource: This, first: u32) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_SAME").is_none_or(|v| v != "0")) {
        return false;
    }
    let Some(copy) = crate::resource::made_copy(resource) else {
        return false;
    };
    let Some((from, held)) = *copy.holds.lock().unwrap_or_else(|e| e.into_inner()) else {
        return false;
    };
    let Some((memory, desc)) = crate::resource::texture_memory(resource) else {
        return false;
    };
    let Some(layout) = crate::resource::texture_layout(&desc) else {
        return false;
    };
    let layout = &layout.planes[0].layout;
    if from > crate::resource::read_from(layout, first).max(copy.base) {
        return false;
    }
    let size = layout.bytes_from(from) as usize;
    with_read(size, |read| {
        if crate::host::read_there(memory, read) == 0 {
            return false;
        }
        digest(read) == held
    })
}

/// Where the levels from `first` on of a title texture are: address and
/// bytes.
pub(crate) fn title_span(resource: This, first: u32) -> Option<(u64, u64)> {
    let (memory, desc) = crate::resource::texture_memory(resource)?;
    let layout = crate::resource::texture_layout(&desc)?;
    let layout = &layout.planes[0].layout;
    Some((memory as u64, layout.bytes_from(crate::resource::read_from(layout, first))))
}

pub(crate) fn is_staged(resource: This) -> bool {
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    map.as_ref().is_some_and(|map| map.contains_key(&(resource as usize)))
}

/// The bytes of a title texture's memory, and whether all of it is mapped,
/// if the texture has been staged for upload.
/// (Whether it is mapped is asked only if `ask`; else it counts as mapped.)
/// Only of a texture at an address the title mapped
/// ([`crate::resource::at_title_address`]): the memory of any other is all
/// there while it lives. The pass over textures picked by index asked it of
/// every texture object it took, 20,000-57,000 every 5 seconds, most of them
/// read through tables (a question per 256 pages: 18-111 us for 1-16 MB,
/// milliseconds when the pages had left the working set, and each such page
/// read back into it), for 66 found not all there in a whole run
/// (coolfox-20261126-223059); the pass's unattributed time went with their
/// count, 13 us each. Of one at a title address, the runtime's views of
/// physical pages answer where they cover the memory ([`all_there`]: one
/// look, under a microsecond), as they do for placed textures
/// ([`mapped_bytes`]). `VICTORY_STAGED_ASK_ALL=1`: Windows is asked of every
/// texture, as before.
pub(crate) fn staged(resource: This, ask: bool) -> Option<(u64, bool)> {
    static ALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let s = {
        let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
        map.as_ref()?.get(&(resource as usize))?.clone()
    };
    let whole = !ask
        || if *ALL.get_or_init(|| std::env::var_os("VICTORY_STAGED_ASK_ALL").is_some_and(|v| v == "1")) {
            committed(s.memory, s.read)
        } else {
            !crate::resource::at_title_address(resource) || all_there(s.memory, s.read)
        };
    Some((s.read as u64, whole))
}

/// Physical views can prove full coverage. Check ordinary committed
/// memory as well when the views do not cover the range.
pub(crate) fn all_there(at: *const u8, len: usize) -> bool {
    (by_views() && crate::inplace::shown_bytes(at as usize, len).is_some_and(|there| there >= len as u64))
        || committed(at, len)
}

/// Whether how much of title memory is mapped is asked of the runtime's
/// views of physical pages first (`VICTORY_MAPPED_BY_VIEWS=0`: of Windows).
pub(crate) fn by_views() -> bool {
    static BY_VIEWS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *BY_VIEWS.get_or_init(|| std::env::var_os("VICTORY_MAPPED_BY_VIEWS").is_none_or(|v| v != "0"))
}

/// Whether `[at, at + len)` is committed memory (streamed textures may be
/// unmapped until their pages arrive).
pub(crate) fn committed(at: *const u8, len: usize) -> bool {
    if crate::watch::soft().is_some() {
        // Views the runtime keeps in its books alone (`VICTORY_SOFT_VIEWS`)
        // are committed as far as the title goes, and stay as they are;
        // Windows is asked about what lies between them.
        let runs = crate::watch::soft_runs(at as usize, len);
        if runs.is_empty() {
            return committed_there(at, len);
        }
        let (mut from, end) = (at as usize, at as usize + len);
        for (run, bytes) in runs {
            if run > from && !committed_there(from as *const u8, run - from) {
                return false;
            }
            from = run + bytes;
        }
        return from >= end || committed_there(from as *const u8, end - from);
    }
    // Memory the runtime mapped lazily is committed as far as the title
    // goes: made real before Windows is asked.
    crate::watch::materialize(at as usize, len);
    committed_there(at, len)
}

/// [`committed`], of memory the host has mapped or has not.
pub(crate) fn committed_there(at: *const u8, len: usize) -> bool {
    if by_query() {
        return committed_by_query(at, len);
    }
    if len == 0 {
        return true;
    }
    let (there, of) = readable(at as usize, len, true);
    there == of
}

/// Whether the two questions above and below are put to `VirtualQuery`, as
/// they were (`VICTORY_COMMITTED_QUERY=1`). `VirtualQuery` answers with the
/// length of the run of pages in the same state, which it finds by walking
/// the page tables to the run's end: 8.8 ms for one question in the title's
/// 1.1 GB block (round 6). The pass over the heap's views asks three or
/// more of them for every texture slot that is due, 3,000 slots a frame
/// when the card has no room (run 75): that pass then ran 208-264 ms, and
/// while it ran the submitting thread's write-watch askings waited behind
/// the walks (run 76: 8-22 askings a frame of 6-21 ms each, 46-172 ms).
pub(crate) fn by_query() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COMMITTED_QUERY").is_some_and(|v| v == "1"))
}

pub(crate) fn query_working_set(info: &mut [PSAPI_WORKING_SET_EX_INFORMATION]) -> bool {
    use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a valid nonempty slice of the structures the query fills, in our own process.
    unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), info.as_mut_ptr().cast(), size_of_val(info) as u32) != 0 }
}

pub(crate) fn working_set_page_readable(entry: &PSAPI_WORKING_SET_EX_INFORMATION, asked: bool) -> bool {
    // SAFETY: bit 0 of the flags says whether the query found the page resident.
    let resident = asked && unsafe { entry.VirtualAttributes.Flags } & 1 != 0;
    resident || crate::host::read_into(entry.VirtualAddress.cast(), &mut [0])
}

/// Of the kernel's pages that hold `[at, at + len)` (`len > 0`): how many
/// can be read, and how many there are; with `all`, it stops at the first
/// that cannot. One question to the kernel for up to 256 pages at once
/// (`QueryWorkingSetEx`: the state of each page asked about, no walk); a
/// page not in the working set may still be there (never touched, or
/// trimmed), and a one-byte read through the kernel says.
/// A page that is committed and may not be read counts as not there, which
/// is what the callers ask for: they read or write the memory next.
pub(crate) fn readable(at: usize, len: usize, all: bool) -> (usize, usize) {
    let (first, last) = (at / KERNEL_PAGE, at.saturating_add(len - 1) / KERNEL_PAGE);
    let of = last - first + 1;
    let mut there = 0;
    // SAFETY: plain data.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; 256] = unsafe { std::mem::zeroed() };
    let mut page = first;
    while page <= last {
        let n = (last - page + 1).min(info.len());
        for (i, entry) in info[..n].iter_mut().enumerate() {
            entry.VirtualAddress = ((page + i) * KERNEL_PAGE) as *mut _;
        }
        let asked = query_working_set(&mut info[..n]);
        for entry in &info[..n] {
            if working_set_page_readable(entry, asked) {
                there += 1;
            } else if all {
                return (there, of);
            }
        }
        page += n;
    }
    (there, of)
}

/// A texture poll samples one kernel page per 64 KiB block. Batch the
/// same sparse addresses, and clip the first and last blocks to the span.
pub(crate) fn mapped_blocks(start: usize, end: usize) -> u64 {
    const BLOCK: usize = 64 << 10;
    let (mut block, mut there) = (start & !(BLOCK - 1), 0);
    // SAFETY: plain input/output data for the query.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; 256] = unsafe { std::mem::zeroed() };
    while block < end {
        let count = (1 + (end - 1 - block) / BLOCK).min(info.len());
        let entries = &mut info[..count];
        for (i, entry) in entries.iter_mut().enumerate() {
            let lo = (block + i * BLOCK).max(start);
            entry.VirtualAddress = (lo & !(KERNEL_PAGE - 1)) as *mut _;
        }
        let asked = query_working_set(entries);
        for entry in entries {
            let lo = block.max(start);
            let hi = block.saturating_add(BLOCK).min(end);
            // A failed batch may still be answerable one page at a time.
            let mapped = if asked || count == 1 {
                working_set_page_readable(entry, asked)
            } else {
                readable(lo, 1, true).0 == 1
            };
            if mapped {
                there += (hi - lo) as u64;
            }
            block = block.saturating_add(BLOCK);
        }
    }
    there
}

pub(crate) fn committed_by_query(at: *const u8, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut p = at as usize;
    let end = p + len;
    while p < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) };
        if n == 0 || info.State != MEM_COMMIT {
            return false;
        }
        p = info.BaseAddress as usize + info.RegionSize;
    }
    true
}

/// Proves the whole extent is absent, including views kept only in the
/// runtime's books. The caller pins mappings until it detaches the host copy.
pub(crate) fn wholly_unmapped(at: usize, len: usize, _reading: &crate::watch::Reading) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_FREE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let Some(end) = at.checked_add(len) else { return false };
    if at == 0 || len == 0 || crate::inplace::shown_bytes(at, len).is_some() {
        return false;
    }
    let mut cursor = at;
    // Skip highly fragmented candidates instead of walking without a bound
    // on the submitting thread. Any uncertain region keeps the host copy.
    for _ in 0..64 {
        if cursor >= end {
            return true;
        }
        // SAFETY: the query fills this structure and does not read cursor.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let n = unsafe { VirtualQuery(cursor as *const _, &mut info, size_of_val(&info)) };
        let base = info.BaseAddress as usize;
        let Some(next) = base.checked_add(info.RegionSize) else { return false };
        if n != size_of_val(&info) || base > cursor || next <= cursor || !matches!(info.State, MEM_FREE | MEM_RESERVE) {
            return false;
        }
        cursor = next;
    }
    cursor >= end
}

#[cfg(test)]
#[test]
pub(crate) fn a_committed_middle_page_is_not_wholly_unmapped() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const PAGE: usize = 4096;
    // SAFETY: reserve a new private range for this test.
    let base = unsafe { VirtualAlloc(std::ptr::null(), 3 * PAGE, MEM_RESERVE, PAGE_NOACCESS) };
    assert!(!base.is_null());
    let middle = (base as usize + PAGE) as *mut std::ffi::c_void;
    // SAFETY: the middle page is part of the reservation above.
    assert_eq!(unsafe { VirtualAlloc(middle, PAGE, MEM_COMMIT, PAGE_READWRITE) }, middle);
    {
        let reading = crate::watch::title_memory_reading();
        assert!(!wholly_unmapped(base as usize, 3 * PAGE, &reading));
    }
    // SAFETY: the middle page is this test's committed page.
    assert_ne!(unsafe { VirtualFree(middle, PAGE, MEM_DECOMMIT) }, 0);
    {
        let reading = crate::watch::title_memory_reading();
        assert!(wholly_unmapped(base as usize, 3 * PAGE, &reading));
    }
    // SAFETY: release the entire private reservation.
    assert_ne!(unsafe { VirtualFree(base, 0, MEM_RELEASE) }, 0);
}

/// How many bytes of `[at, at + len)` are committed memory: all of a
/// texture that is there, some of one streaming in (its smaller mips lie
/// at the start of its memory, and their pages are mapped first), none of
/// one not there. With neither the first nor the last page committed the
/// answer is none without a look at the pages between (two queries for the
/// slots whose texture is away, which are asked again and again).
pub(crate) fn mapped_bytes(at: *const u8, len: usize) -> u64 {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    if len == 0 {
        return 0;
    }
    let start = at as usize;
    let end = start.saturating_add(len);
    // Streamed textures lie in views of physical pages, of which the runtime
    // knows which are there: one look, where the host was asked for every
    // 64 KiB of the texture (and once more for each that is not there).
    // `VICTORY_MAPPED_BY_VIEWS=0`: the host is asked, as before.
    if by_views()
        && let Some(there) = crate::inplace::shown_bytes(start, len)
    {
        return there;
    }
    if !committed(at, 1) && !committed((end - 1) as *const u8, 1) {
        return 0;
    }
    if !by_query() {
        static BY_PAGE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *BY_PAGE.get_or_init(|| std::env::var_os("VICTORY_MAPPED_BY_PAGE").is_some_and(|v| v == "1")) {
            // By page, without the walk: whole pages, cut to the range.
            let (there, _) = readable(start, len, false);
            return (there as u64 * 4096).min(len as u64);
        }
        // By 64 KiB block, one page sampled in each: the title's memory is
        // mapped in blocks of that size (the console's page), and the
        // answer is a measure of how much of a texture has arrived, not a
        // promise that every byte can be read (the upload reads through the
        // kernel). By page, a texture half there cost a failed kernel read
        // for each of its missing pages, every frame it stayed due: 1,663
        // textures "uploaded in part" kept the pass over the heap's views at
        // 90-160 ms a frame (run 81). `VICTORY_MAPPED_BY_PAGE=1`: by page.
        return mapped_blocks(start, end);
    }
    let (mut p, mut there) = (start, 0u64);
    while p < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) };
        let next = (info.BaseAddress as usize).saturating_add(info.RegionSize).min(end);
        if n == 0 || next <= p {
            break;
        }
        if info.State == MEM_COMMIT {
            there += (next - p) as u64;
        }
        p = next;
    }
    there
}

/// The staging state of a title texture, made on first use.
pub(crate) fn staging(resource: This, copy: &crate::resource::HostTexture, first: u32) -> Option<Arc<Staging>> {
    let texture = &copy.texture;
    let on_demand = copy.tiled.is_some();
    let mut map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    if let Some(s) = map.get(&(resource as usize))
        && s.first <= first.max(copy.base)
        && s.serial == copy.serial
    {
        return Some(s.clone());
    }
    let (memory, desc) = crate::resource::texture_memory(resource)?;
    let Some(layout) = crate::resource::texture_layout(&desc).map(|t| t.planes[0].layout.clone())
    else {
        once!(
            ?desc,
            "texture contents without a console layout not uploaded"
        );
        return None;
    };
    if layout.desc.swizzle.xor() {
        once!(?desc, "texture contents in an XOR mode not uploaded");
        return None;
    }
    let host = host()?;
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let level0 = copy.base;
    let mips = level0 + u32::from(d.MipLevels);
    let first = crate::resource::read_from(&layout, first).max(level0).min(mips - 1);
    let read = layout.bytes_from(first) as usize;
    let count = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        mips - first
    } else {
        (mips - first) * u32::from(d.DepthOrArraySize)
    };
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut rows = vec![0u32; count as usize];
    let mut total = 0;
    // SAFETY: outputs for `count` subresources.
    unsafe {
        host.device.GetCopyableFootprints(
            &d,
            first - level0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut total),
        );
    }
    // On the card's way (`VICTORY_GPU_DETILE`): the dispatches, if every
    // subresource can be detiled so, and the buffer they write. Only full
    // textures starting at mip 0 use the GPU path so `footprints` matches
    // `0..mips` per slice and the upload buffer begins at GPU offset 0.
    let gpu = if first == 0 && level0 == 0 && crate::gpudetile::on() && crate::gpudetile::detiler().is_some() {
        let raw = crate::gpudetile::raw_layout(&layout);
        let jobs = crate::gpudetile::jobs(&layout, &footprints, &rows, mips, &raw);
        let linear = jobs.as_ref().and_then(|_| linear_buffer(host, total));
        match (jobs, linear) {
            (Some(jobs), Some((linear, pooled))) => {
                crate::gpudetile::STATS[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Some(Gpu { linear, pooled, raw, jobs, recorded: std::sync::atomic::AtomicU64::new(0) })
            }
            _ => {
                crate::gpudetile::STATS[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                None
            }
        }
    } else {
        None
    };
    let upload_bytes = gpu.as_ref().map_or(total, |g| g.raw.bytes);
    let pooled_piece = if gpu.is_some() { None } else { crate::pool::staging(host, upload_bytes) };
    let (piece, buffer, base, data) = match pooled_piece {
        Some((piece, buffer, base, data)) => (Some(piece), buffer, base, data),
        None => {
            let speculative = PICKING.get().is_some() && !BAKING.get();
            if crate::residency::upload_refused()
                || (speculative && !crate::residency::allow_staging_growth(false))
            {
                crate::residency::note_staging_deferred();
                return None;
            }
            let (buffer, data) = host.upload_buffer(upload_bytes)?;
            crate::host::name(&buffer, || {
                format!(
                    "staging of {resource:?} {}x{}x{} f{}",
                    d.Width, d.Height, d.DepthOrArraySize, d.Format.0
                )
            });
            (None, buffer, 0, data)
        }
    };
    if let Some(gpu) = &gpu {
        // SAFETY: a new staging buffer of `raw.bytes` (all zeros: the
        // texture reads as zeros until its first detiling, as on the PC's
        // way) that nothing else holds.
        unsafe { crate::gpudetile::write_tables(&layout, &gpu.raw, data) };
    }
    tracing::debug!(?desc, total, "texture contents uploaded from title memory");
    STAGED[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    STAGED[1].fetch_add(upload_bytes, std::sync::atomic::Ordering::Relaxed);
    let s = Arc::new(Staging {
        buffer,
        base,
        _piece: piece,
        #[cfg(feature = "diagnostics")]
        size: upload_bytes,
        data,
        footprints,
        rows,
        layout,
        mips,
        first,
        level0,
        read,
        serial: copy.serial,
        holds: copy.holds.clone(),
        once: std::sync::atomic::AtomicBool::new(once() && !on_demand && PICKING.get().is_some()),
        bytes: upload_bytes,
        memory,
        last: Mutex::default(),
        dirty: std::sync::atomic::AtomicBool::new(true),
        uploaded: std::sync::atomic::AtomicBool::new(false),
        used: std::sync::atomic::AtomicU64::new(crate::host::moment()),
        expected: std::sync::atomic::AtomicU64::new(0),
        on_demand,
        detiled: std::sync::atomic::AtomicU32::new(0),
        judged: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
        waiting: std::sync::atomic::AtomicU64::new(0),
        exact: std::sync::atomic::AtomicBool::new(BAKING.get()),
        gpu,
    });
    map.insert(resource as usize, s.clone());
    Some(s)
}


impl Staging {
/// Levels on demand: what says, beside the mapping, which levels of
/// the texture are the title's now. First the lowest level a live view
/// of the texture shows (0 without a view that says): the title's own
/// word, a texture it holds from level 3 on is viewed from level 3.
/// Then where the next texture placed in this one's span starts, in
/// bytes from this one's start (`u64::MAX`: none does): for a texture
/// viewed from level 0 although a neighbour sits where its large
/// levels would be.
pub(super) fn judgement(&self) -> [u64; 2] {
    let start = self.memory as u64;
    let first = crate::descriptor::host::first_viewed(start).map_or(0, u64::from);
    let limit = crate::descriptor::host::next_start(start, start.saturating_add(self.layout.size))
        .map_or(u64::MAX, |at| at - start);
    [first, limit]
}

/// What [`Staging::judgement`] said at the last detiling.
pub(super) fn judged(&self) -> [u64; 2] {
    use std::sync::atomic::Ordering::Relaxed;
    [self.judged[0].load(Relaxed), self.judged[1].load(Relaxed)]
}

/// Levels on demand: the levels that are the title's now, a bit a
/// level. A level is held if no view starts above it, its bytes end
/// before the next texture starts, and all of them are mapped. The
/// smallest levels share the texture's first block and are held
/// together. (The console layout: that block first, then the other
/// levels from the smallest up, level 0 last:
/// `victory_formats::texture::Layout`.) A texture this cannot tell
/// the levels of holds them all.
pub(super) fn held_levels(&self, [first, limit]: [u64; 2]) -> u32 {
    let mips = &self.layout.mips;
    if self.layout.slices != 1 || mips.is_empty() || mips.len() > 32 {
        return u32::MAX;
    }
    let tail = (self.layout.first_tail_mip as usize).min(mips.len());
    let there = |from: u64, to: u64| {
        to > from && to <= limit && committed(self.memory.wrapping_add(from as usize), (to - from) as usize)
    };
    let mut held = 0u32;
    for (level, m) in mips.iter().enumerate().take(tail) {
        let end = if level == 0 { self.layout.slice_size } else { mips[level - 1].offset };
        if level as u64 >= first && there(m.offset, end) {
            held |= 1 << level;
        }
    }
    if tail < mips.len() && there(0, self.layout.alignment.min(self.layout.slice_size)) {
        for level in tail..mips.len() {
            if level as u64 >= first {
                held |= 1 << level;
            }
        }
    }
    held
}

/// Forgets what the staging buffer was last filled from: the next
/// refresh detiles anew, whether the memory changed or not.
pub(super) fn forget(&self) {
    let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
    *last = Last { plane_pending: last.plane_pending, ..Last::default() };
}

/// The title memory the texture is read from: address and bytes.
pub(crate) fn memory(&self) -> (usize, usize) {
    (self.memory as usize, self.read)
}

/// The title's level and the array slice of the staging buffer's part
/// `i`.
pub(super) fn part(&self, i: usize) -> (u32, u32) {
    let mips = self.mips - self.first;
    (self.first + i as u32 % mips, i as u32 / mips)
}

/// The host copy holds what the staging buffer was filled from
/// ([`unchanged`]).
pub(super) fn note_held(&self) {
    let hash = self.last.lock().unwrap_or_else(|e| e.into_inner()).hash;
    *self.holds.lock().unwrap_or_else(|e| e.into_inner()) = hash.map(|hash| (self.first, hash));
}

/// Detiles the texture memory into the staging buffer if it changed
/// since the last time (and is mapped at all).
pub(crate) fn refresh(&self) {
    use std::sync::atomic::Ordering::Relaxed;
    let started = std::time::Instant::now();
    let _texture = crate::timeline::span("a texture's refresh");
    let read = self.refresh_now();
    let preparing = &crate::host::PREPARING;
    preparing[2].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
    preparing[3].fetch_add(read as u64, Relaxed);
}

pub(super) fn movie_plane(&self) -> bool {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8_UNORM;
    let desc = &self.layout.desc;
    let first = self.footprints.first();
    let plane = !self.on_demand
        && desc.dimension == victory_formats::texture::Dimension::Tex2d
        && desc.swizzle.0 == 0
        && desc.depth == 1
        && desc.mips == 1
        && desc.samples == 1
        && first.is_some_and(|f| f.Offset == 0 && f.Footprint.Format == DXGI_FORMAT_R8_UNORM);
    if plane {
        return true;
    }
    // Do not widen the upload path on a guess. A close match keeps its
    // old upload; only Bink's alpha plane is known to be a real decoder
    // plane, so it extends the movie gate on its own (the 2026-11-27
    // 22:12:09 near-miss was A8_UNORM and had only the Bink signal).
    let near = desc.dimension == victory_formats::texture::Dimension::Tex2d
        && desc.swizzle.0 == 0
        && desc.element_bytes == 1
        && desc.block == 1
        && first.is_some();
    if near {
        let f = first.expect("a first footprint");
        if movie_alpha_plane_format(f.Footprint.Format) {
            // Only an open Bink movie's alpha plane is a movie plane.
            // Ordinary CPU-written A8 UI textures refresh every frame and
            // would otherwise keep the four-present lease renewed forever
            // (and, through `note_movie_plane`, the 1,200-present Bink idle
            // lease too), leaving frame generation retired after a movie.
            crate::streamline::note_alpha_plane();
            once!(
                format = f.Footprint.Format.0,
                size = ?[desc.width, desc.height],
                "a CPU-written alpha movie plane was recognised by the movie gate"
            );
        } else {
            once!(
                on_demand = self.on_demand,
                depth = desc.depth,
                mips = desc.mips,
                samples = desc.samples,
                footprints = self.footprints.len(),
                offset = f.Offset,
                format = f.Footprint.Format.0,
                size = ?[desc.width, desc.height],
                "a CPU-written plane nearly matched the movie plane upload; frame generation is held off only by the Bink signal"
            );
        }
    }
    false
}

/// Whether the plane matches the last snapshot filled for a submission.
pub(super) fn plane_unchanged(&self, len: usize) -> bool {
    let frame = crate::frame::current();
    let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
    last.plane_step(frame, || with_title(self.memory, len, digest))
}

/// Returns the bytes of title memory read.
pub(super) fn refresh_now(&self) -> usize {
    let whole = std::time::Instant::now();
    let read = self.refresh_timed();
    REFRESH_WAITS[3].fetch_add(whole.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    read
}

pub(super) fn refresh_timed(&self) -> usize {
    let size = self.read;
    let start = self.memory as usize;
    let mut last = waited(0, || self.last.lock().unwrap_or_else(|e| e.into_inner()));
    let last = &mut *last;
    let exact = self.exact.swap(false, std::sync::atomic::Ordering::Relaxed);
    let alone = self.once.load(std::sync::atomic::Ordering::Relaxed);
    if alone && !exact && last.hash.is_some() {
        return 0;
    }
    if !alone && let Some((now, changed)) = waited(1, || crate::watch::writes_since(start, start + size, false, last.asked)) {
        if !exact && last.asked != 0 && !changed {
            return 0;
        }
        last.asked = now;
        // Read through the copy, which stands unmapped pages: memory of
        // big pools is too slow to ask page by page.
        with_read(size, |read| {
            crate::host::copy_mapped(read.as_mut_ptr(), self.memory, size, false);
            self.detile(read);
        });
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexWatched, size as u64);
        return size;
    }
    // View memory has no write-watch, and a texture there was hashed
    // whole at every check: 229 MB and 51 ms a frame in a gameplay view
    // where two textures change (run 58). It is guarded now, as buffers
    // in view memory are: a write of the title's to it faults once and
    // is noted, a mapping is announced by the runtime. While neither
    // happened the texture is as it was. What the guard cannot see (a
    // write to the same pages through another view) is still found by
    // the hash, which is taken every eighth frame only, by the
    // texture's address, so the textures take turns.
    // `VICTORY_TEXTURE_GUARD=0` hashes at every check, as before.
    static GUARD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // The guard saw no write: a change the hash finds came another way.
    let mut blind = false;
    // The guard saw a write since the last check.
    let mut seen = false;
    if !alone
        && *GUARD.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_GUARD").is_none_or(|v| v != "0"))
        && let Some((now, changed)) = waited(1, || crate::watch::writes_since(start, start + size, true, last.asked))
    {
        const HASH_EVERY: u64 = 8;
        let unwritten = last.asked != 0 && !changed;
        last.asked = now;
        let frame = crate::frame::current();
        let turn = frame
            .wrapping_add(turn_phase(start))
            .is_multiple_of(HASH_EVERY);
        // A texture starts hot: one written that way from its first
        // frames on changes before the hash has ever caught it.
        if last.hot_until == 0 {
            last.hot_until = frame + HOT_FRAMES;
        }
        let hot = hot_textures() && frame < last.hot_until;
        if !exact && unwritten && !turn && !hot {
            return 0;
        }
        blind = unwritten;
        seen = !unwritten && partial_written();
    }
    // A change the guard did not see: hashed at every check for a while.
    let found_blind = |last: &mut Last| {
        if blind && hot_textures() {
            last.hot_until = crate::frame::current() + HOT_FRAMES;
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexHot, 1);
        }
    };
    // From here on the texture's memory may be read in place. Held until
    // that read is done: the runtime changes what title memory shows
    // only with this taken alone, so what `committed` finds mapped
    // stays mapped (see `crate::watch::title_memory_reading`; without
    // it a page went between the asking and the read in runs 71 and
    // 74).
    static LOCKLESS: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("VICTORY_REFRESH_LOCKLESS").is_some_and(|v| v == "1")
    });
    if *LOCKLESS {
        let epoch = crate::watch::changes();
        if epoch.is_multiple_of(2) && with_read(size, |bytes| {
            if !crate::host::read_into(self.memory, bytes) || epoch != crate::watch::changes() {
                return false;
            }
            let hash = digest(bytes);
            if last.hash != Some(hash) {
                // Streamed mip selection still needs the mapping guard.
                if self.on_demand {
                    return false;
                }
                last.hash = Some(hash);
                found_blind(last);
                self.detile(bytes);
            }
            true
        }) {
            return size;
        }
    }
    let _mapped = if no_wait() && !exact {
        // Not waited for: while the runtime remaps title memory the
        // texture is read through the kernel instead, whole or not at
        // all (`no_wait`).
        let Some(mapped) = crate::watch::title_memory_reading_of_now(self.memory as usize, size) else {
            return self.refresh_unlocked(last, size);
        };
        mapped
    } else if exact && exact_unlocked() {
        match crate::watch::title_memory_reading_of_now(self.memory as usize, size) {
            Some(mapped) => mapped,
            None => match self.refresh_exact_unlocked(last, size) {
                Some(read) => {
                    if read {
                        found_blind(last);
                    }
                    return size;
                }
                None => waited(2, || crate::watch::title_memory_reading_of(self.memory as usize, size)),
            },
        }
    } else {
        waited(2, || crate::watch::title_memory_reading_of(self.memory as usize, size))
    };
    if !committed(self.memory, size) {
        // Partly mapped: a streamed texture with only some mips' pages
        // there, the usual state while it streams in. Read through the
        // copy, which stands unmapped pages (zeros), and upload what
        // is there; nothing at all mapped changes nothing.
        // shortcut: read again at most every 30 frames while the guards
        // see no write ([`partial_due`]): a change they miss shows up
        // to 30 frames late.
        let frame = crate::frame::current();
        if !exact && !partial_due(last.partial, frame, seen) {
            if seen {
                // Read in the next frame: the write is not forgotten.
                last.asked = 0;
            }
            return 0;
        }
        last.partial = Some(frame);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
        let changed = with_read(size, |read| {
            crate::host::copy_mapped(read.as_mut_ptr(), self.memory, size, false);
            let hash = digest(read);
            if last.hash == Some(hash) {
                return false;
            }
            last.hash = Some(hash);
            if read.iter().all(|&b| b == 0) {
                return false;
            }
            self.detile(read);
            true
        });
        #[cfg(feature = "diagnostics")]
        if changed {
            crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
        }
        if changed {
            found_blind(last);
        }
        return size;
    }
    // (A texture with pages in views the runtime keeps in its books
    // alone, `VICTORY_SOFT_VIEWS`, has no memory to read in place: its
    // bytes come from the pages, through the copy. `_mapped` is held: no
    // view becomes one of those before the read in place below is done.)
    if through_copy() || !crate::watch::soft_runs(start, size).is_empty() {
        return with_title(self.memory, size, |tiled| {
            let hash = digest(tiled);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
            if last.hash == Some(hash) {
                return size;
            }
            last.hash = Some(hash);
            found_blind(last);
            self.detile(tiled);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
            size
        });
    }
    // SAFETY: committed memory of the texture's layout size, and it
    // stays committed while `_mapped` is held.
    let tiled = unsafe { std::slice::from_raw_parts(self.memory, size) };
    let hash = digest(tiled);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
    if last.hash == Some(hash) {
        return size;
    }
    last.hash = Some(hash);
    found_blind(last);
    self.detile(tiled);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
    size
}

/// A refresh while the runtime is remapping title memory ([`no_wait`]):
/// the texture is read through the kernel, which fails if a page of it
/// is not there at this moment. Then a staging buffer that was filled
/// before keeps what it holds and the texture is looked at again at its
/// next refresh (what was learnt about writes to it is forgotten, so
/// that it is not passed over as unwritten); one never filled takes the
/// pages that are there ([`Staging::fill`]). Returns the bytes read.
pub(super) fn refresh_unlocked(&self, last: &mut Last, size: usize) -> usize {
    use std::sync::atomic::Ordering::Relaxed;
    let read = with_read(size, |read| {
        if !crate::host::read_into(self.memory, read) {
            return false;
        }
        let hash = digest(read);
        if last.hash != Some(hash) {
            last.hash = Some(hash);
            self.detile(read);
        }
        true
    });
    if read {
        UNLOCKED[0].fetch_add(1, Relaxed);
        size
    } else if last.hash.is_none() && fill_unlocked() {
        self.fill(last, size)
    } else {
        UNLOCKED[1].fetch_add(1, Relaxed);
        last.asked = 0;
        0
    }
}

/// An exact refresh (for a bake) that finds the runtime remapping
/// title memory ([`exact_unlocked`]): the texture is read whole through
/// the kernel, which needs no lock and fails if a page of it is not
/// there; read, it is what title memory holds now, as a read under the
/// lock would be. `Some(changed)` if read (and detiled if it changed),
/// `None` if a page was missing: then the refresh waits for the lock
/// as before.
pub(super) fn refresh_exact_unlocked(&self, last: &mut Last, size: usize) -> Option<bool> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut changed = false;
    let read = with_read(size, |read| {
        if !crate::host::read_into(self.memory, read) {
            return false;
        }
        let hash = digest(read);
        if last.hash != Some(hash) {
            last.hash = Some(hash);
            self.detile(read);
            changed = true;
        }
        true
    });
    EXACT_UNLOCKED[usize::from(!read)].fetch_add(1, Relaxed);
    read.then_some(changed)
}

/// The first filling of the staging buffer while the runtime is
/// remapping title memory, of a texture not all of which can be read:
/// with the pages that are there, zeros for the others, as a partly
/// mapped texture is filled under the lock. Pages that are away only
/// for the moment of a change (the runtime unmaps the rest of a view to
/// change one page of it) are read when that change is over. If less
/// was read than was mapped when the upload was recorded, or is mapped
/// now, the texture's slots are looked at again.
pub(super) fn fill(&self, last: &mut Last, size: usize) -> usize {
    use std::sync::atomic::Ordering::Relaxed;
    let start = self.memory as u64;
    let mut there = 0;
    let got = with_read(size, |read| {
        let mut got = 0;
        for _ in 0..4 {
            got = crate::host::read_there(self.memory, read) as u64;
            there = mapped_bytes(self.memory, size);
            if got >= there.max(self.expected.load(Relaxed)) {
                break;
            }
            crate::watch::change_over();
        }
        if got != 0 {
            last.hash = Some(digest(read));
            self.detile(read);
        }
        got
    });
    last.partial = Some(crate::frame::current());
    UNLOCKED[2].fetch_add(1, Relaxed);
    if got < there.max(self.expected.load(Relaxed)) {
        UNLOCKED[3].fetch_add(1, Relaxed);
        last.asked = 0;
        crate::descriptor::host::read_short(start);
    } else {
        crate::descriptor::host::read_all(start);
    }
    size
}

/// Whether this staging buffer is detiled on the card (`VICTORY_GPU_DETILE`).
pub(super) fn is_gpu(&self) -> bool {
    self.gpu.is_some()
}

/// The buffer the list copies the texture's subresources from.
pub(super) fn copy_source(&self) -> &ID3D12Resource {
    self.gpu.as_ref().map_or(&self.buffer, |g| &g.linear)
}

/// Offset in [`Staging::copy_source`] where the footprints begin.
pub(super) fn copy_base(&self) -> u64 {
    if self.gpu.is_some() { 0 } else { self.base }
}

/// On the card's way: records in `list` (the prelude of a list of
/// submission `submission`) the detiling of the staging buffer, unless
/// a prelude of the same submission already did. False if nothing was
/// recorded.
pub(crate) fn record_detile(&self, list: &ID3D12GraphicsCommandList, submission: u64) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let (Some(gpu), Some(detiler)) = (&self.gpu, crate::gpudetile::detiler()) else {
        return false;
    };
    if gpu.recorded.swap(submission, Relaxed) == submission {
        return false;
    }
    crate::gpudetile::record(list, detiler, &self.buffer, &gpu.linear, &gpu.jobs);
    crate::gpudetile::STATS[0].fetch_add(1, Relaxed);
    crate::gpudetile::STATS[1].fetch_add(gpu.jobs.len() as u64, Relaxed);
    true
}

/// Detiles `tiled` (the texture's memory) into the staging buffer.
pub(super) fn detile(&self, tiled: &[u8]) {
    self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
    // Levels on demand: which levels are the title's is judged here,
    // once, for what the staging buffer holds from now on. The step
    // that gives levels their memory goes by this answer.
    let held = if self.on_demand {
        use std::sync::atomic::Ordering::Relaxed;
        let judged = self.judgement();
        self.judged[0].store(judged[0], Relaxed);
        self.judged[1].store(judged[1], Relaxed);
        let held = self.held_levels(judged);
        self.detiled.store(held, Relaxed);
        held
    } else {
        u32::MAX
    };
    #[cfg(feature = "diagnostics")]
    if tiled.iter().all(|&b| b == 0) {
        tracing::debug!(
            memory = ?self.memory,
            desc = ?self.layout.desc,
            "a sampled texture's memory is all zero (not streamed yet, or a failed BCPack read)"
        );
    }
    use std::sync::atomic::Ordering::Relaxed;
    let started = std::time::Instant::now();
    let size = (self.layout.size as usize).min(tiled.len());
    if let Some(mode) = BY_MODE.get(self.layout.desc.swizzle.0 as usize) {
        mode.fetch_add(size as u64, Relaxed);
    }
    if let Some(gpu) = &self.gpu {
        // The card's way: the bytes as they are, and which levels are
        // the title's; the prelude's shader does the rest.
        // SAFETY: the staging buffer's mapping holds `gpu.raw.bytes`
        // (the layout's size, then the mask and the tables), written
        // only here, under `last`'s lock.
        unsafe {
            std::ptr::copy_nonoverlapping(tiled.as_ptr(), self.data, size);
            crate::gpudetile::write_mask(&gpu.raw, self.data, held);
        }
        crate::gpudetile::STATS[2].fetch_add(size as u64, Relaxed);
        crate::gpudetile::STATS[3].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
        return;
    }
    DETILED[1].fetch_add(size as u64, Relaxed);
    DETILED[2].fetch_add(1, Relaxed);
    let _timed = DetileTimed(started);
    for (i, (footprint, &rows)) in self.footprints.iter().zip(&self.rows).enumerate() {
        let (mip, slice) = self.part(i);
        let f = footprint.Footprint;
        let pitch = f.RowPitch as usize;
        // The last row of the last subresource is not padded to its pitch
        // (VIctory 4fc9d70): to the end of the buffer at most, where a
        // block of the pool goes on with another texture's.
        let len = (pitch * rows as usize * f.Depth as usize)
            .min(self.bytes.saturating_sub(footprint.Offset) as usize);
        // SAFETY: the subresource's part of the mapped staging buffer.
        let linear = unsafe {
            std::slice::from_raw_parts_mut(self.data.add(footprint.Offset as usize), len)
        };
        if mip < 32 && held & (1 << mip) == 0 {
            // Not the title's: zeros, not what lies in that memory.
            linear.fill(0);
            continue;
        }
        if let Err(e) =
            self.layout
                .detile(tiled, mip, slice, linear, pitch, pitch * rows as usize)
        {
            tracing::warn!(?e, mip, slice, "texture not detiled");
            return;
        }
    }
}
}
