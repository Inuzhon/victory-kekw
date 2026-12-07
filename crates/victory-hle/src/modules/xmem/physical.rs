use super::*;

/// The lowest `start` from [`FIRST_PAGE`] where `len` (a multiple of
/// [`FRAMES`]) numbers up to [`PAGE_LIMIT`] are all outside `used`
/// (sorted).
pub(crate) fn free_run(used: impl IntoIterator<Item = usize>, len: usize) -> Option<usize> {
    let mut start = FIRST_PAGE;
    for at in used.into_iter().chain([PAGE_LIMIT]) {
        if at.checked_sub(start).is_some_and(|gap| gap >= len) {
            return Some(start);
        }
        start = start.max(at.checked_add(FRAMES)?);
    }
    None
}

pub(crate) fn shown_mut() -> RwLockWriteGuard<'static, Shown> {
    SHOWN.write().unwrap_or_else(|e| e.into_inner())
}

/// See [`pages_written`].
pub(crate) fn stream_notice() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_STREAM_NOTICE").is_none_or(|v| v != "0"));
    *ON
}

pub(crate) fn physical() -> Held {
    let guard = PHYSICAL.lock().unwrap_or_else(|e| e.into_inner());
    HOLDING.set(true);
    Held(guard)
}

/// The change of mapping (`victory_gpu::title_memory_remapping`) for a
/// change of `wanted` (`(at, len)` each), then [`PHYSICAL`]: in that order,
/// as everywhere (a reader that holds the first may fault into a lazy view
/// and need the second, [`materialize`]).
///
/// With `VICTORY_RANGE_LOCK=1` the change holds only the pages it takes
/// away for its moment ([`Physical::touched`]), which only the views can
/// tell: they are looked at first, the change taken for what they say, the
/// views taken and looked at again; if the change has to reach further now
/// (the views changed in between), both go and it is taken again for all.
/// Without the switch: the whole of title memory, as before.
pub(crate) fn remapping_and_views(wanted: &[(usize, usize)]) -> (victory_gpu::Remapping, Held) {
    if !victory_gpu::title_memory_by_range() {
        let changing = victory_gpu::title_memory_remapping();
        return (changing, physical());
    }
    let mut ranges = physical().touched(wanted);
    loop {
        let changing = victory_gpu::title_memory_remapping_of(&ranges);
        let held = physical();
        let now = held.touched(wanted);
        if now.iter().all(|&(at, len)| ranges.iter().any(|&(a, l)| a <= at && at + len <= a + l)) {
            return (changing, held);
        }
        drop(held);
        drop(changing);
        ranges.extend(now);
    }
}

pub(crate) fn page_table() -> RwLockReadGuard<'static, Pages> {
    PAGES.read().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn page_table_mut() -> RwLockWriteGuard<'static, Pages> {
    PAGES.write().unwrap_or_else(|e| e.into_inner())
}

/// `count` is in and out (pages wanted, pages given); all or nothing here.
pub extern "system" fn XMemAllocatePhysicalPages(
    flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> BOOL {
    if count.is_null() || pages.is_null() {
        return 0;
    }
    // SAFETY: checked non-null.
    let n = unsafe { *count };
    let Some(size) = n.checked_mul(PAGE).filter(|&s| s > 0) else {
        return 0;
    };
    // The configured directory applies only under Wine. Native Windows
    // retains its existing pagefile sections even if it reads the same
    // cross-platform configuration.
    let dir = on_wine().then(|| PAGE_FILES.get()).flatten().map(PathBuf::as_path);
    let section = match Section::new(size, n, dir) {
        Ok(section) => Arc::new(section),
        Err(error) => {
            tracing::warn!(n, file_backed = dir.is_some(), %error, "XMemAllocatePhysicalPages failed");
            // Requested file backing is fail-closed: never retry this large
            // allocation against the pagefile and consume the host's RAM.
            // SAFETY: checked non-null.
            unsafe { count.write(0) };
            return 0;
        }
    };
    if dir.is_some() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::info!(
                pages = n,
                bytes = size,
                "XMem physical pages backed by temporary sparse files"
            )
        });
    }
    tracing::debug!(
        n,
        flags = format_args!("{flags:#x}"),
        "XMemAllocatePhysicalPages"
    );
    // Eligibility belongs to this exact section, not an environment flag.
    // Disk mappings under Wine have returned success from native GPU import
    // APIs while exposing corrupt bytes, so they are always excluded.
    victory_gpu::title_memory_section(
        section.handle as usize,
        size as u64,
        section.native_gpu_importable(),
    );
    victory_gpu::procmem::section_made(size as u64);
    let mut table = page_table_mut();
    let Some(first) = table.take(n) else {
        drop(table);
        // The title keeps 21 bits of a number (`FRAMES`).
        tracing::warn!(n, "XMemAllocatePhysicalPages: out of page numbers");
        // SAFETY: checked non-null. The section goes with `section`.
        unsafe { count.write(0) };
        return 0;
    };
    for index in 0..n {
        let slice = Slice {
            section: section.clone(),
            index,
        };
        table.pages.insert(first + index * FRAMES, slice);
    }
    // Title memory is touched without our locks: a fault there may wait for
    // a mapping call, which takes them.
    drop(table);
    if trace_sections() {
        tracing::info!(section = section.handle as usize, first_page = first, pages = n, "xmem physical pages allocated");
    }
    for index in 0..n {
        // SAFETY: the title passes room for `n` page numbers.
        unsafe { pages.add(index).write(first + index * FRAMES) };
    }
    1
}

/// Pages still mapped stay readable through their views until unmapped.
pub extern "system" fn XMemFreePhysicalPages(n: usize, pages: *const usize) -> BOOL {
    if pages.is_null() {
        return 0;
    }
    // SAFETY: the title passes `n` page numbers.
    let numbers = unsafe { std::slice::from_raw_parts(pages, n) }.to_vec();
    let mut table = page_table_mut();
    // Dropped without the lock: the last page of a section unmaps its window.
    let gone: Vec<Slice> = numbers.iter().filter_map(|number| table.pages.remove(number)).collect();
    drop(table);
    if trace_sections() {
        let mut by_section = BTreeMap::new();
        for slice in &gone {
            *by_section.entry(slice.section.handle as usize).or_insert(0usize) += 1;
        }
        for (section, pages) in by_section {
            tracing::info!(section, pages, "xmem physical pages freed");
        }
    }
    drop(gone);
    1
}

/// The pages behind bytes `[offset, offset + len)` of `pages` (64 KiB
/// each), as runs of consecutive slices of one section: each run's first
/// slice and its length in pages. One look at the page table. `None`
/// if a page is unknown or `pages` ends early.
pub(crate) fn runs(pages: &[usize], offset: usize, len: usize) -> Option<Vec<(Slice, usize)>> {
    let end = offset.checked_add(len)?;
    let pages = pages.get(offset / PAGE..end.div_ceil(PAGE))?;
    let table = page_table();
    let mut runs: Vec<(Slice, usize)> = Vec::new();
    for page in pages {
        let Some(slice) = table.pages.get(page) else {
            tracing::warn!(page, offset, len, "a physical page the title does not own (any more)");
            return None;
        };
        match runs.last_mut() {
            Some((first, n))
                if Arc::ptr_eq(&first.section, &slice.section)
                    && slice.index == first.index + *n =>
            {
                *n += 1;
            }
            _ => runs.push((slice.clone(), 1)),
        }
    }
    Some(runs)
}

/// Whether the title owns every page under bytes `[offset, offset + len)`.
pub(crate) fn pages_known(pages: &[usize], offset: usize, len: usize) -> bool {
    let table = page_table();
    pages
        .get(offset / PAGE..(offset + len).div_ceil(PAGE))
        .is_some_and(|pages| pages.iter().all(|page| table.pages.contains_key(page)))
}

/// Where the title sees the pages under bytes `[offset, offset + len)` now,
/// in order (for the streaming trace: whether that changed while a request
/// wrote them).
pub(crate) fn pages_shown(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let numbers = pages.get(offset / PAGE..(offset + len).div_ceil(PAGE)).unwrap_or_default();
    let slices: Vec<Slice> = {
        let table = page_table();
        numbers.iter().filter_map(|n| table.pages.get(n)).cloned().collect()
    };
    let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
    let mut at: Vec<(usize, usize)> = slices.iter().flat_map(|slice| shown.at(slice)).collect();
    at.sort_unstable();
    at
}

/// Copies `data` into physical pages, from `offset` bytes into the first,
/// whether or not they are mapped anywhere (DirectStorage destinations).
/// One view per run of consecutive pages, not one per page: each view
/// costs a map, a commit and an unmap (which flushes every core's TLB).
/// False if a page is unknown or the host fails.
pub(crate) fn write_physical(pages: &[usize], offset: usize, data: &[u8]) -> bool {
    let Some(runs) = runs(pages, offset, data.len()) else {
        return false;
    };
    let (mut within, mut done) = (offset % PAGE, 0);
    for (slice, n) in &runs {
        let k = (n * PAGE - within).min(data.len() - done);
        if let Some(at) = slice.section.window(slice.index, *n) {
            // SAFETY: committed bytes of the section's view, which `runs`
            // holds; the title's other uses of them race as on the console.
            unsafe { std::ptr::copy_nonoverlapping(data[done..].as_ptr(), (at + within) as *mut u8, k) };
        } else {
            let Some(mut view) = View::map(slice, *n) else {
                return false;
            };
            view.bytes()[within..within + k].copy_from_slice(&data[done..done + k]);
        }
        (within, done) = (0, done + k);
    }
    true
}

/// A window on bytes `[offset, offset + len)` of `pages` when they are
/// consecutive pages of one allocation (how titles usually hand them out);
/// `None` otherwise (pages of several allocations, out of order, or
/// unknown, or a host failure), which `write_physical` then handles or
/// reports.
pub(crate) fn page_window(pages: &[usize], offset: usize, len: usize) -> Option<PageWindow> {
    let runs = runs(pages, offset, len)?;
    let [(slice, n)] = runs.as_slice() else {
        return None;
    };
    let view = match slice.section.window(slice.index, *n) {
        Some(at) => Window::Kept(at, slice.section.clone()),
        None => Window::Own(View::map(slice, *n)?),
    };
    Some(PageWindow {
        view,
        within: offset % PAGE,
        len,
    })
}

/// The title addresses that show bytes `[offset, offset + len)` of `pages`
/// now, byte for byte, as runs (address, bytes) in address order: a write
/// to the pages through a view of our own ([`page_window`],
/// [`write_physical`]) lands there too, and nothing that watches those
/// addresses sees it. Empty if no view shows them. Byte for byte, not by
/// whole pages: the title packs several small textures into one page and
/// fills each with a request of its own.
pub(crate) fn shown_at(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let Some(end) = offset.checked_add(len) else {
        return Vec::new();
    };
    let first = offset / PAGE;
    let Some(touched) = pages.get(first..end.div_ceil(PAGE)) else {
        return Vec::new();
    };
    let slices: Vec<Option<Slice>> = {
        let table = page_table();
        touched.iter().map(|page| table.pages.get(page).cloned()).collect()
    };
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    {
        let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
        for (i, slice) in slices.iter().enumerate() {
            let Some(slice) = slice else { continue };
            // The bytes of this page that the write covers.
            let lo = if i == 0 { offset % PAGE } else { 0 };
            let hi = (end - (first + i) * PAGE).min(PAGE);
            pieces.extend(shown.at(slice).into_iter().map(|(at, _)| (at + lo, hi - lo)));
        }
    }
    pieces.sort_unstable();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (at, bytes) in pieces {
        match runs.last_mut() {
            Some((start, n)) if *start + *n == at => *n += bytes,
            _ => runs.push((at, bytes)),
        }
    }
    runs
}

/// DirectStorage has put bytes `[offset, offset + len)` of `pages` into
/// memory, through a view of our own: the GPU side is told where the title
/// sees them, so that what it copied there before they arrived (a texture
/// uploaded when its view was written holds whatever the pages held then)
/// is copied again. Call when the bytes are there.
/// `VICTORY_STREAM_NOTICE=0`: not told; what is then done is
/// `VICTORY_PAGE_WRITES`' to say (`victory_gpu::title_memory_written`).
pub(crate) fn pages_written(pages: &[usize], offset: usize, len: usize) {
    if len == 0 {
        return;
    }
    for (at, bytes) in shown_at(pages, offset, len) {
        if stream_notice() {
            victory_gpu::stream_memory_written(at, bytes, true);
        } else {
            victory_gpu::title_memory_written(at, bytes, true);
        }
    }
}

/// The streaming log's line of mapping costs ([`MAPPING`]), then, with
/// `VICTORY_LAZY_VIEWS=1` or `VICTORY_SOFT_VIEWS`, of the views kept in the
/// books alone, since the last line: noted, let go untouched, made real;
/// noted by the title's mapping calls and by page-mapping copies; made real
/// by a fault of the title's code, by a fault of other code, asked for by
/// the GPU side, by a call of the title's; reads of the GPU side served
/// from the pages and their KiB ([`Soft`]); and how many such views there
/// are now.
pub(crate) fn map_costs() -> Option<String> {
    static BEFORE: Mutex<[u64; SOFT_FIELDS]> = Mutex::new([0; SOFT_FIELDS]);
    let mapping: [u64; 17] = std::array::from_fn(|i| MAPPING[i].swap(0, Ordering::Relaxed));
    let mut soft = soft_since(&mut BEFORE.lock().unwrap_or_else(|e| e.into_inner())).to_vec();
    soft[Soft::ReadBytes as usize] >>= 10;
    soft.push(LAZY_N.load(Ordering::Relaxed) as u64);
    let books = lazy_views() || soft_views() != 0;
    let n: Vec<u64> = mapping.iter().chain(if books { &soft[..] } else { &[] }).copied().collect();
    let time = |i: usize| matches!(i, 2 | 3 | 4 | 6 | 8 | 10 | 12 | 14);
    (n[0] + n[5] > 0).then(|| {
        let all: Vec<String> = n
            .iter()
            .enumerate()
            .map(|(i, &n)| if time(i) { n / 1_000_000 } else { n })
            .map(|n| n.to_string())
            .collect();
        all.join("\t")
    })
}

/// Runs `f`, a system call, and counts it while the streaming log is on.
pub(crate) fn counted<T>(call: Call, f: impl FnOnce() -> T) -> T {
    if !super::super::dstorage::stream_log::on() {
        return f();
    }
    let started = std::time::Instant::now();
    let done = f();
    MAPPING[call as usize].fetch_add(1, Ordering::Relaxed);
    MAPPING[call as usize + 1].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    done
}


impl Physical {
/// What a change of `wanted` (`(at, len)` each) takes away for its moment:
/// each range, grown to every view that reaches into it ([`unmap`] takes
/// a view away whole and maps what stays of it again). For
/// `victory_gpu::title_memory_remapping_of` ([`remapping_and_views`]).
pub(super) fn touched(&self, wanted: &[(usize, usize)]) -> Vec<(usize, usize)> {
    wanted
        .iter()
        .map(|&(at, len)| {
            let end = at.saturating_add(len.max(1));
            let first = self
                .views
                .range(..=at)
                .next_back()
                .filter(|(base, (size, _))| *base + size > at)
                .map(|(base, (size, _))| (*base, *base + size));
            let (mut lo, mut hi) = (at, end);
            if let Some((b, e)) = first {
                lo = lo.min(b);
                hi = hi.max(e);
            }
            if let Some((b, (size, _))) = self.views.range(at.saturating_add(1)..end).next_back() {
                hi = hi.max(b + size);
            }
            (lo, hi - lo)
        })
        .collect()
}

/// What the page at `at` shows.
pub(super) fn slice_at(&self, at: usize) -> Option<Slice> {
    self.views
        .range(..=at)
        .next_back()
        .filter(|(base, (size, _))| at < *base + size)
        .map(|(base, (_, s))| Slice {
            index: s.index + (at - base) / PAGE,
            section: s.section.clone(),
        })
}

/// Whether a view shows `slice` at `at` now.
pub(super) fn shows(&self, at: usize, slice: &Slice) -> bool {
    self.slice_at(at).is_some_and(|shown| Arc::ptr_eq(&shown.section, &slice.section) && shown.index == slice.index)
}
}


impl Pages {
/// The first of `n` numbers, [`FRAMES`] apart, for new pages: after the
/// last given while they fit the title's 21 bits (as before), then the
/// lowest run of `n` freed ones. `None` if there is no such run.
pub(super) fn take(&mut self, n: usize) -> Option<usize> {
    let len = n.checked_mul(FRAMES)?;
    let end = self.next_page.checked_add(len);
    if let Some(end) = end.filter(|&end| end <= PAGE_LIMIT) {
        let first = self.next_page;
        self.next_page = end;
        return Some(first);
    }
    static REUSING: std::sync::Once = std::sync::Once::new();
    REUSING.call_once(|| {
        tracing::info!("page numbers reach the title's 21 bits: freed ones given again");
    });
    let mut used: Vec<usize> = self.pages.keys().copied().collect();
    used.sort_unstable();
    free_run(used, len)
}
}


impl Shown {
pub(super) fn note(&mut self, base: usize, len: usize, slice: &Slice) {
    let section = Arc::as_ptr(&slice.section) as usize;
    if len / PAGE > SHORT {
        self.long.push((base, len, section, slice.index));
        return;
    }
    for k in 0..len / PAGE {
        self.pages.entry((section, slice.index + k)).or_default().push(base + k * PAGE);
    }
}

pub(super) fn forget(&mut self, base: usize, len: usize, slice: &Slice) {
    if len / PAGE > SHORT {
        self.long.retain(|view| view.0 != base);
        return;
    }
    let section = Arc::as_ptr(&slice.section) as usize;
    for k in 0..len / PAGE {
        let key = (section, slice.index + k);
        if let Some(at) = self.pages.get_mut(&key) {
            at.retain(|&at| at != base + k * PAGE);
            if at.is_empty() {
                self.pages.remove(&key);
            }
        }
    }
}

/// Where the title sees the page at `slice`: addresses and bytes.
pub(super) fn at(&self, slice: &Slice) -> Vec<(usize, usize)> {
    let section = Arc::as_ptr(&slice.section) as usize;
    let mut out: Vec<(usize, usize)> =
        self.pages.get(&(section, slice.index)).into_iter().flatten().map(|&at| (at, PAGE)).collect();
    for &(base, len, of, index) in &self.long {
        if of == section && (index..index + len / PAGE).contains(&slice.index) {
            out.push((base + (slice.index - index) * PAGE, PAGE));
        }
    }
    out
}
}


impl View {
/// Maps `n` slices from `slice` on.
pub(super) fn map(slice: &Slice, n: usize) -> Option<View> {
    use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
    let (offset, len) = ((slice.index * PAGE) as u64, n * PAGE);
    // SAFETY: slices of a section we own; the view is ours until dropped.
    let at = unsafe {
        MapViewOfFile(
            slice.section.handle,
            FILE_MAP_WRITE,
            (offset >> 32) as u32,
            offset as u32,
            len,
        )
    };
    if at.Value.is_null() {
        tracing::warn!(error = %std::io::Error::last_os_error(), n, "physical pages not mapped for a write");
        return None;
    }
    let view = View {
        at,
        len,
        owner: slice.section.clone(),
    };
    if !slice.section.commit_view(at.Value as usize, len) {
        tracing::warn!(error = %std::io::Error::last_os_error(), n, "physical pages not committed for a write");
        return None;
    }
    Some(view)
}

pub(super) fn bytes(&mut self) -> &mut [u8] {
    // SAFETY: the view holds `len` committed read-write bytes, ours
    // alone while `self` lives (other views of the slices only alias
    // them, as the console's do).
    unsafe { std::slice::from_raw_parts_mut(self.at.Value.cast(), self.len) }
}
}


impl PageWindow {
pub(crate) fn bytes(&mut self) -> &mut [u8] {
    let (within, len) = (self.within, self.len);
    match &mut self.view {
        // SAFETY: committed bytes of the section's view, ours alone as
        // far as the runtime goes (other views alias them, as the
        // console's do).
        Window::Kept(at, _) => unsafe { std::slice::from_raw_parts_mut((*at + within) as *mut u8, len) },
        Window::Own(view) => &mut view.bytes()[within..within + len],
    }
}
}


impl Costed {
pub(super) fn begin(pages: Option<usize>) -> Option<Costed> {
    super::super::dstorage::stream_log::on().then(|| Costed { started: std::time::Instant::now(), pages, waited: 0 })
}
}
