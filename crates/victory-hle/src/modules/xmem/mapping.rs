use super::*;

pub(crate) fn arrange(base: usize, pages: &[usize]) {
    low_hit_said("XMemMapPhysicalPages", base, pages.len() * PAGE, format_args!("first page {:?}", pages.first()));
    let Some((first, bytes)) = LOW_RESERVATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .find(|&(at, len)| at <= base && base + pages.len() * PAGE <= at + len)
    else {
        return;
    };
    let mut table = page_table_mut();
    let Some(section) = pages.first().and_then(|p| table.pages.get(p)).map(|s| s.section.clone()) else {
        tracing::info!(at = format_args!("{base:#x}"), "renderer port 1: arrange: first page unknown");
        return;
    };
    if section.pages * PAGE < bytes
        || !pages.iter().all(|p| table.pages.get(p).is_some_and(|s| Arc::ptr_eq(&s.section, &section)))
    {
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 4 {
            tracing::warn!(
                at = format_args!("{base:#x}"),
                pages = pages.len(),
                section_pages = section.pages,
                reservation = bytes / PAGE,
                "renderer port 1: pages mapped into the 32-bit heap are not of one section as big as it: left where they are"
            );
        }
        return;
    }
    let fresh = |index: usize| section.committed[index / 64].load(Ordering::Acquire) >> (index % 64) & 1 == 0;
    // Which number has which slice of the section.
    let mut owner: HashMap<usize, usize> = table
        .pages
        .iter()
        .filter(|(_, s)| Arc::ptr_eq(&s.section, &section))
        .map(|(&number, s)| (s.index, number))
        .collect();
    let mut moved = 0u64;
    for (i, number) in pages.iter().enumerate() {
        let want = (base - first) / PAGE + i;
        let Some(have) = table.pages.get(number).map(|s| s.index) else {
            continue;
        };
        if have == want {
            continue;
        }
        if !fresh(have) || !fresh(want) {
            ARRANGED[1].fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if let Some(other) = owner.get(&want).copied()
            && let Some(slice) = table.pages.get_mut(&other)
        {
            slice.index = have;
            owner.insert(have, other);
        }
        if let Some(slice) = table.pages.get_mut(number) {
            slice.index = want;
        }
        owner.insert(want, *number);
        moved += 1;
    }
    if moved == 0 {
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::info!(
                at = format_args!("{base:#x}"),
                pages = pages.len(),
                not_fresh = ARRANGED[1].load(Ordering::Relaxed),
                "renderer port 1: pages mapped into the 32-bit heap: none given another slice (in order already, or not fresh)"
            );
        }
    }
    if moved > 0 {
        let all = ARRANGED[0].fetch_add(moved, Ordering::Relaxed) + moved;
        tracing::info!(
            at = format_args!("{base:#x}"),
            pages = pages.len(),
            moved,
            all,
            not_fresh = ARRANGED[1].load(Ordering::Relaxed),
            "renderer port 1: the title's 32-bit graphics pages given their section's slices in address order"
        );
    }
}

/// Whether a page mapping that shows the pages asked for already, at those
/// addresses, is left alone (`VICTORY_REMAP_SAME`, on unless `0`). The views
/// stay as they are, and their guards too (a guard says the title wrote the
/// pages, and the pages are the same).
pub(crate) fn remap_same() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_REMAP_SAME").is_none_or(|v| v != "0"));
    *ON
}

/// Counts a mapping left alone; said in the log on the first and every
/// 4,096th.
pub(crate) fn remap_saved(pages: usize) {
    let calls = REMAP_SAVED[0].fetch_add(1, Ordering::Relaxed) + 1;
    let all = REMAP_SAVED[1].fetch_add(pages as u64, Ordering::Relaxed) + pages as u64;
    if calls == 1 || calls.is_multiple_of(4096) {
        tracing::info!(calls, pages = all, "page mappings that showed the same pages already were left alone (VICTORY_REMAP_SAME=0 maps them again)");
    }
}

/// Maps `n` pages at `address`, in place of what is mapped there; null
/// `pages` unmaps. Returns `address`, or null if a page or the host fails.
pub extern "system" fn XMemMapPhysicalPages(
    address: *mut c_void,
    n: usize,
    pages: *const usize,
) -> *mut c_void {
    map_pages(address, n, pages, lazy_views() || soft_views() & SOFT_POOL != 0)
}

/// [`XMemMapPhysicalPages`]; `lazy`: views are mapped on the host when first
/// touched ([`lazy_views`], [`soft_views`]).
pub(crate) fn map_pages(address: *mut c_void, n: usize, pages: *const usize, lazy: bool) -> *mut c_void {
    let base = address as usize;
    // Read before any lock is taken: a fault in title memory may wait for
    // the mapping call that holds them.
    // SAFETY: the title passes `n` page numbers, or null.
    let pages = (!pages.is_null()).then(|| unsafe { std::slice::from_raw_parts(pages, n) }.to_vec());
    if port_on()
        && let Some(pages) = &pages
    {
        arrange(base, pages);
    }
    let mut costed = Costed::begin(Some(n));
    let _called = victory_gpu::timeline::span("the title's XMemMapPhysicalPages");
    let _busy = Busy::begin();
    // Until the pages are mapped again: `unmap` takes whole views away and
    // maps what stays of them again, and a mapped view is a reservation
    // until it is committed. A read of title memory in place must not fall
    // into that gap (`victory_gpu::title_memory_remapping`). Taken before
    // the views, as everywhere: a reader that holds it may fault into a
    // lazy view and need the views to make it real ([`materialize`]).
    let (_changing, mut physical) = remapping_and_views(&[(base, n * PAGE)]);
    if let Some(costed) = &mut costed {
        costed.waited = costed.started.elapsed().as_nanos() as u64;
    }
    // Pages that show the pages asked for already, at these addresses:
    // nothing to do (`VICTORY_REMAP_SAME`).
    if let Some(pages) = &pages
        && n > 0
        && remap_same()
        && {
            let table = page_table();
            pages.iter().enumerate().all(|(i, page)| table.pages.get(page).is_some_and(|slice| physical.shows(base + i * PAGE, slice)))
        }
    {
        remap_saved(n);
        return address;
    }
    let Some(pages) = pages else {
        unmap(&mut physical, base, n * PAGE);
        return address;
    };
    // Every page is looked at before the destination is touched: a title
    // keeps what its buffer showed on a remap that failed (it returns
    // null), and a page number its list kept after XMemFreePhysicalPages,
    // or one whose allocation was late, must not leave that buffer a hole
    // its next access faults on.
    let slices: Vec<Option<Slice>> = {
        let table = page_table();
        pages.iter().map(|page| table.pages.get(page).cloned()).collect()
    };
    if let Some(i) = (0..n).find(|&i| slices[i].is_none()) {
        tracing::warn!(page = pages[i], "XMemMapPhysicalPages: unknown page, nothing changed");
        return std::ptr::null_mut();
    }
    unmap(&mut physical, base, n * PAGE);
    let mut i = 0;
    while i < n {
        let Some(first) = slices[i].clone() else {
            tracing::warn!(page = pages[i], "XMemMapPhysicalPages: unknown page");
            return std::ptr::null_mut();
        };
        // One view per run of consecutive slices of one section.
        let run = 1 + slices[i + 1..]
            .iter()
            .zip(1..)
            .take_while(|&(slice, k)| {
                slice.as_ref().is_some_and(|s| {
                    Arc::ptr_eq(&s.section, &first.section) && s.index == first.index + k
                })
            })
            .count();
        if !place(&mut physical, base + i * PAGE, run * PAGE, first, lazy.then_some(Soft::NotedPool)) {
            return std::ptr::null_mut();
        }
        i += run;
    }
    address
}

/// One page at each address; null `pages`, or a page number 0, unmaps
/// (the title passes 0 for addresses to clear).
pub extern "system" fn XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    n: usize,
    pages: *const usize,
) -> BOOL {
    if addresses.is_null() {
        return 0;
    }
    lift_thread();
    if side_by_side() > 1 && n > 1 {
        // Read before any lock is taken, as in `XMemMapPhysicalPages`.
        let wanted: Vec<(usize, usize)> = (0..n)
            // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
            .map(|i| unsafe { (*addresses.add(i) as usize, if pages.is_null() { 0 } else { *pages.add(i) }) })
            .collect();
        if wanted.iter().all(|w| w.0 % PAGE == 0) {
            return scatter(&wanted).into();
        }
    }
    for i in 0..n {
        // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
        let (address, page) = unsafe {
            (
                *addresses.add(i),
                if pages.is_null() || *pages.add(i) == 0 {
                    std::ptr::null()
                } else {
                    pages.add(i)
                },
            )
        };
        if XMemMapPhysicalPages(address, 1, page).is_null() {
            return 0;
        }
    }
    1
}

/// Maps the physical pages shown at `[from, from + len)` at `to` as well,
/// in place of what `to` shows; `from` 0 unmaps. The GPU's page-mapping
/// copies (`victory_gpu`, queue `CopyPageMappingsBatchX`):
/// the title maps pages into a pool view, then has the GPU map them into its tiled
/// heap. Page by page; false if a source page is not mapped physical memory,
/// with the destination left as it was.
pub fn map_alias(to: u64, from: u64, len: u64) -> bool {
    let _costed = Costed::begin(None);
    alias(to, from, len)
}

/// [`map_alias`], not counted as a call of its own.
pub(crate) fn alias(to: u64, from: u64, len: u64) -> bool {
    alias_as(to, from, len, alias_runs(), soft_views() & SOFT_COPIES != 0)
}

/// [`alias`]; `runs`: a view per run of consecutive section pages
/// ([`alias_runs`]), else a view per page; `lazy`: the views are kept in the
/// books alone ([`soft_views`]), a page each.
pub(crate) fn alias_as(to: u64, from: u64, len: u64, runs_in_one: bool, lazy: bool) -> bool {
    let (to, from, len) = (to as usize, from as usize, len as usize);
    let lazy = lazy.then_some(Soft::NotedCopies);
    let _busy = Busy::begin();
    // As in `XMemMapPhysicalPages`: no read in place meets the gap (taken
    // before the views, as there).
    let (_changing, mut physical) = remapping_and_views(&[(to, len)]);
    alias_held(&mut physical, to, from, len, runs_in_one, lazy)
}

/// [`alias_as`] with the change of mapping and [`PHYSICAL`] held by the
/// caller ([`remapping_and_views`] of `[to, to + len)` at least).
pub(crate) fn alias_held(physical: &mut Physical, to: usize, from: usize, len: usize, runs_in_one: bool, lazy: Option<Soft>) -> bool {
    low_hit_said("page-mapping copy", to, len, format_args!("from {from:#x}"));
    // Every page of `to` shows what `from` shows there already: nothing to do
    // (`VICTORY_REMAP_SAME`).
    if from != 0
        && len > 0
        && remap_same()
        && (0..len).step_by(PAGE).all(|k| physical.slice_at(from + k).is_some_and(|slice| physical.shows(to + k, &slice)))
    {
        remap_saved(len.div_ceil(PAGE));
        return true;
    }
    // Every source page is looked at before the destination is touched:
    // `unmap` takes whole views away, so a source range that overlaps the
    // destination lost its pages with it, and a source page that is not
    // mapped physical memory left the destination a hole. The slices keep
    // their sections alive meanwhile.
    let mut slices = Vec::with_capacity(len / PAGE);
    if from != 0 {
        for k in (0..len).step_by(PAGE) {
            let Some(slice) = physical.slice_at(from + k) else {
                return false;
            };
            slices.push(slice);
        }
    }
    unmap(physical, to, len);
    if from == 0 {
        return true;
    }
    // A range mapped onto itself (shifted) is mapped page by page from the
    // pages looked at above.
    if to < from + len && from < to + len {
        for (k, slice) in slices.into_iter().enumerate() {
            if !place(physical, to + k * PAGE, PAGE, slice, lazy) {
                return false;
            }
        }
        return true;
    }
    // A single page cannot join another into a run. CopyPageMappingsBatchX
    // sends constant-source mappings a page at a time.
    if len == PAGE
        && let Some(slice) = slices.pop()
    {
        if super::super::dstorage::stream_log::on() {
            MAPPING[15].fetch_add(1, Ordering::Relaxed);
        }
        return place(physical, to, PAGE, slice, lazy);
    }
    let runs = runs_of(&slices);
    if super::super::dstorage::stream_log::on() {
        MAPPING[15].fetch_add(slices.len() as u64, Ordering::Relaxed);
        MAPPING[16].fetch_add((slices.len() - runs.len()) as u64, Ordering::Relaxed);
    }
    if runs_in_one && lazy.is_none() {
        // One view per run of consecutive section pages, where its
        // addresses are one placeholder or can be joined into one; else a
        // view a page, as before.
        let mut k = 0;
        for run in runs {
            let base = to + k * PAGE;
            let len = run * PAGE;
            if run > 1 && one_placeholder(physical, base, len) {
                if !map(physical, base, len, slices[k].clone()) {
                    return false;
                }
            } else {
                // Memory no view of ours left holes in: mostly part of
                // one placeholder the title reserved, which is cut there
                // (else nothing is changed, and it goes page by page).
                let one = run > 1
                    && (k..k + run).all(|page| !physical.holes.contains_key(&(to + page * PAGE)))
                    && map_as(physical, base, len, slices[k].clone(), true);
                if !one {
                    for page in k..k + run {
                        if !map(physical, to + page * PAGE, PAGE, slices[page].clone()) {
                            return false;
                        }
                    }
                }
            }
            k += run;
        }
        return true;
    }
    for (k, slice) in slices.into_iter().enumerate() {
        if !place(physical, to + k * PAGE, PAGE, slice, lazy) {
            return false;
        }
    }
    true
}

/// Whether `[base, base + len)`, all placeholders after an unmapping, is
/// one placeholder of exactly that length now, so that a view of it all can
/// be mapped there: one already (the hole a view of that length left), or
/// several such holes side by side that cover it exactly, joined into one
/// here (one system call, counted as a split). Anything else (memory never
/// mapped, holes not known, a hole reaching past it) says no: the caller
/// maps page by page, as before.
pub(crate) fn one_placeholder(physical: &mut Physical, base: usize, len: usize) -> bool {
    // (`VirtualFree`'s flag to join placeholders; not in windows-sys.)
    const MEM_COALESCE_PLACEHOLDERS: u32 = 0x1;
    if physical.holes.get(&base) == Some(&len) {
        return true;
    }
    let mut parts = Vec::new();
    let mut at = base;
    while at < base + len {
        match physical.holes.get(&at) {
            Some(&part) if part > 0 && at + part <= base + len => {
                parts.push(at);
                at += part;
            }
            _ => return false,
        }
    }
    if parts.len() < 2 {
        return false;
    }
    // SAFETY: acts only on placeholders, which our views left there.
    let joined = counted(Call::Split, || unsafe {
        VirtualFree(base as *mut c_void, len, MEM_RELEASE | MEM_COALESCE_PLACEHOLDERS)
    }) != 0;
    if joined {
        for part in parts {
            physical.holes.remove(&part);
        }
        physical.holes.insert(base, len);
    }
    joined
}

/// The lengths of the runs of `slices` that are consecutive pages of one
/// section, in order.
pub(crate) fn runs_of(slices: &[Slice]) -> Vec<usize> {
    let mut runs: Vec<usize> = Vec::new();
    for (k, slice) in slices.iter().enumerate() {
        let continues = k > 0 && {
            let before = &slices[k - 1];
            Arc::ptr_eq(&before.section, &slice.section) && before.index + 1 == slice.index
        };
        match runs.last_mut() {
            Some(run) if continues => *run += 1,
            _ => runs.push(1),
        }
    }
    runs
}

/// Whether a page-mapping copy ([`map_alias`]) shows a run of consecutive
/// section pages through one view rather than a view a page
/// (`VICTORY_MAP_RUNS=1`; off by default: one view a page, as before).
///
/// Each view is a system call to map and one to unmap again (unmapping is
/// the dearest: 110 us a view in a cutscene, 330,000 of them in 4 minutes
/// of run x1440-streamlog), so a run of n pages in one view costs 2 calls
/// where it cost 2n. The streaming log's last two fields say how many of
/// the copies' pages continue a run. What it may cost: a later change of a
/// single page inside such a view unmaps all of it and maps the rest again
/// (`unmap`), three calls where one page alone took one.
pub(crate) fn alias_runs() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_MAP_RUNS").is_some_and(|v| v == "1"));
    *ON
}

/// [`map_alias`] of many ranges, in order. Every source page is looked at
/// before the first destination is unmapped, as in [`map_alias`]: false
/// leaves the destination as it showed it.
pub fn map_aliases(ranges: &[(u64, u64, u64)]) -> bool {
    let _costed = Costed::begin(None);
    lift_thread();
    if side_by_side() <= 1 {
        return one_after_another(ranges);
    }
    // By the page: the address, and the one whose page it is to show.
    let pages: Vec<(usize, Option<usize>)> = ranges
        .iter()
        .flat_map(|&(to, from, len)| {
            (0..len as usize).step_by(PAGE).map(move |k| (to as usize + k, (from != 0).then_some(from as usize + k)))
        })
        .collect();
    if pages.iter().any(|p| p.0 % PAGE != 0 || p.1.is_some_and(|from| from % PAGE != 0)) {
        return one_after_another(ranges);
    }
    if map_once() {
        // The texture pass's notes of every group at the end, at once.
        return victory_gpu::title_memory_notes_gathered(|| map_aliases_by_page(&pages));
    }
    map_aliases_by_page(&pages)
}

/// [`map_aliases`] a range after the other, as [`map_alias`] would each:
/// with [`map_once`], under the locks taken once for them all.
pub(crate) fn one_after_another(ranges: &[(u64, u64, u64)]) -> bool {
    if map_once() {
        return alias_all(ranges, alias_runs(), soft_views() & SOFT_COPIES != 0);
    }
    ranges.iter().all(|&(to, from, len)| alias(to, from, len))
}

/// Whether a page-mapping copy of many ranges (`CopyPageMappingsBatchX`,
/// [`map_aliases`]) takes the locks once for all of them rather than once a
/// range (`VICTORY_MAP_ONCE=1`; off by default: a range at a time, as
/// before).
///
/// Why: while the title streams, its render thread stood in such copies up
/// to 64 ms a call (433 ms in 3.2 s of a timeline), every other title thread
/// waiting for it. Each range (and each page of one mapped from a constant
/// page, which comes as a range of its own) took the change of mapping
/// (`victory_gpu::title_memory_remapping`, which waits for every read of
/// title memory in place to end) and [`PHYSICAL`] again, and its notes for
/// the texture pass took that queue's lock again, against 16 DirectStorage
/// workers that take it for every request. With it: the change and
/// [`PHYSICAL`] once, for every destination of the call, in the same order
/// as one range takes them ([`remapping_and_views`]); the notes into the
/// queue at the end, at once (`victory_gpu::title_memory_notes_gathered`);
/// and the pages mapped from one constant page side by side unmapped as one
/// range ([`alias_constant`]). Each range is done as [`alias_held`] did it
/// alone, in order; the first that fails ends the call, as before.
///
/// What it costs: the readers of title memory in place (the GPU side's
/// copies) wait for the whole call where they waited for a range of it; no
/// change between the ranges can get in, which is the order the console
/// keeps anyway. With several mapping threads (`VICTORY_MAP_THREADS` over
/// 1) only the notes are gathered; the groups take their locks as before.
pub(crate) fn map_once() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_MAP_ONCE").is_some_and(|v| v == "1"));
    *ON
}

/// Whether slow page-mapping copies say how long they waited for the locks
/// and how long they mapped (`VICTORY_REMAP_TIMING=1`, the switch that
/// times the copy as a whole in `victory_gpu`'s queue).
pub(crate) fn remap_timing() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_REMAP_TIMING").is_some_and(|v| v == "1"));
    *ON
}

/// `ranges` as [`alias_all`] does them: in order, with pages side by side
/// mapped from one and the same page joined into one range.
pub(crate) fn aliases_of(ranges: &[(u64, u64, u64)]) -> Vec<Alias> {
    let mut out: Vec<Alias> = Vec::with_capacity(ranges.len());
    for &(to, from, len) in ranges {
        let (to, from, len) = (to as usize, from as usize, len as usize);
        if len == PAGE
            && from != 0
            && let Some(last) = out.last_mut()
            && last.from == from
            && last.to.checked_add(last.len) == Some(to)
            && (last.constant || last.len == PAGE)
        {
            last.len += PAGE;
            last.constant = true;
            continue;
        }
        out.push(Alias { to, from, len, constant: false });
    }
    out
}

/// [`map_aliases`] with [`map_once`]: the change of mapping and
/// [`PHYSICAL`] taken once for every destination of `ranges`, then each
/// range as [`alias_as`] does it alone, in order, until one fails. `runs`
/// and `lazy` as for [`alias_as`].
pub(crate) fn alias_all(ranges: &[(u64, u64, u64)], runs_in_one: bool, lazy: bool) -> bool {
    let lazy = lazy.then_some(Soft::NotedCopies);
    let aliases = aliases_of(ranges);
    if aliases.is_empty() {
        return true;
    }
    // The destinations, those side by side as one.
    let mut wanted: Vec<(usize, usize)> = Vec::with_capacity(aliases.len());
    for one in &aliases {
        match wanted.last_mut() {
            Some((at, len)) if at.checked_add(*len) == Some(one.to) => *len += one.len,
            _ => wanted.push((one.to, one.len)),
        }
    }
    let _busy = Busy::begin();
    let started = remap_timing().then(std::time::Instant::now);
    // As one range takes them ([`alias_as`]): the change first, then the
    // views.
    let (_changing, mut physical) = remapping_and_views(&wanted);
    let held = started.map(|_| std::time::Instant::now());
    let ok = victory_gpu::title_memory_notes_gathered(|| {
        aliases.iter().all(|one| match one.constant {
            true => alias_constant(&mut physical, one.to, one.from, one.len / PAGE, lazy),
            false => alias_held(&mut physical, one.to, one.from, one.len, runs_in_one, lazy),
        })
    });
    if let (Some(started), Some(held)) = (started, held) {
        let total = started.elapsed();
        if total >= std::time::Duration::from_millis(5) {
            tracing::info!(
                ranges = ranges.len(),
                joined = aliases.len(),
                ok,
                total_us = total.as_micros() as u64,
                locks_us = held.duration_since(started).as_micros() as u64,
                map_us = held.elapsed().as_micros() as u64,
                "slow page-mapping copy, mapped at once (VICTORY_MAP_ONCE)"
            );
        }
    }
    ok
}

/// `n` pages from `to` on to show the one page at `from`, as `n` ranges of
/// a page each would ([`alias_held`]), with the locks held: the pages that
/// show it already are left alone (`VICTORY_REMAP_SAME`), the others
/// unmapped side by side as one range (a view over several of them goes in
/// one unmapping, not cut down a page at a time), then each given its own
/// view of the page. (One difference: if the host refuses a view, the pages
/// after it are unmapped already, where they kept what they showed. The
/// call fails either way.)
pub(crate) fn alias_constant(physical: &mut Physical, to: usize, from: usize, n: usize, lazy: Option<Soft>) -> bool {
    let len = n * PAGE;
    // The page among the destinations: a page after the other, as they came.
    if from < to + len && to < from + PAGE {
        return (0..n).all(|k| alias_held(physical, to + k * PAGE, from, PAGE, false, lazy));
    }
    let Some(slice) = physical.slice_at(from) else {
        return false;
    };
    let mut todo: Vec<usize> = Vec::with_capacity(n);
    for k in 0..n {
        let at = to + k * PAGE;
        if remap_same() && physical.shows(at, &slice) {
            remap_saved(1);
        } else {
            todo.push(at);
        }
    }
    let mut k = 0;
    while k < todo.len() {
        let first = k;
        while k + 1 < todo.len() && todo[k + 1] == todo[k] + PAGE {
            k += 1;
        }
        k += 1;
        unmap(physical, todo[first], (k - first) * PAGE);
    }
    if super::super::dstorage::stream_log::on() {
        MAPPING[15].fetch_add(todo.len() as u64, Ordering::Relaxed);
    }
    todo.into_iter().all(|at| place(physical, at, PAGE, slice.clone(), lazy))
}

/// [`map_aliases`]' batched path, page by page: the address each page is
/// to show, and the page whose section it takes (`None`: unmap). A group of
/// pages is changed at once, under the locks ([GROUP]).
pub(crate) fn map_aliases_by_page(pages: &[(usize, Option<usize>)]) -> bool {
    // The groups the pages are changed in, at once and a lock at a time.
    let groups = groups_of(pages);
    // Every source page the copy will show is looked at before the first
    // destination is changed, as one copy alone does ([`alias_as`]): a copy
    // that cannot serve one of them leaves every destination as it showed
    // it. A page an earlier range of the call maps (or unmaps) counts as it
    // will be then.
    {
        let _busy = Busy::begin();
        let _changing = victory_gpu::title_memory_remapping();
        let physical = physical();
        if let Some(from) = missing_source(pages, |page| physical.slice_at(page).is_some()) {
            tracing::warn!(from = format_args!("{from:#x}"), "a page-mapping copy from a page that is not mapped: nothing changed");
            return false;
        }
    }
    let mut ok = true;
    for &(start, end) in &groups {
        let _busy = Busy::begin();
        let next: Vec<(usize, usize)> = pages[start..end].iter().map(|p| (p.0, PAGE)).collect();
        let (_changing, mut physical) = remapping_and_views(&next);
        let mut ops: Vec<Op> = Vec::with_capacity(end - start);
        for &(to, from) in &pages[start..end] {
            let slice = match from {
                Some(from) => match physical.slice_at(from) {
                    Some(slice) => Some(slice),
                    // `missing_source` found every source page before a
                    // destination was touched; another thread took this one
                    // away since: the copy fails before the group changes
                    // more.
                    None => return false,
                },
                None => None,
            };
            ops.push(Op::new(to, slice));
        }
        ok &= change(&mut physical, ops);
    }
    ok
}

/// The pages [`map_aliases_by_page`] changes at once: up to [`GROUP`], no
/// page showing one the group changes already or is mapped from (those go
/// after it).
pub(crate) fn groups_of(pages: &[(usize, Option<usize>)]) -> Vec<(usize, usize)> {
    let mut groups = Vec::new();
    let mut at = 0;
    while at < pages.len() {
        let start = at;
        let mut touched = std::collections::HashSet::new();
        for &(to, from) in &pages[at..] {
            // A page the group changes already, or one it would be mapped
            // from: after it.
            if at - start == GROUP || touched.contains(&to) || from.is_some_and(|from| touched.contains(&from)) {
                break;
            }
            touched.insert(to);
            at += 1;
        }
        groups.push((start, at));
    }
    groups
}

/// Of `pages` (each address, and the address whose page it is to show, or
/// `None` to unmap), done in order: the first source that will not be
/// mapped physical memory when its turn comes. `mapped` says whether an
/// address shows a page now; one an earlier entry changes shows what that
/// entry left.
pub(crate) fn missing_source(pages: &[(usize, Option<usize>)], mapped: impl Fn(usize) -> bool) -> Option<usize> {
    let mut will: std::collections::HashMap<usize, bool> = std::collections::HashMap::new();
    for &(to, from) in pages {
        if let Some(from) = from
            && !will.get(&from).copied().unwrap_or_else(|| mapped(from))
        {
            return Some(from);
        }
        will.insert(to, from.is_some());
    }
    None
}

/// Maps (page number not 0) or unmaps each address; false if a page is not
/// the title's or the host refuses one.
pub(crate) fn scatter(wanted: &[(usize, usize)]) -> bool {
    if let Some(&(to, page)) = wanted.first() {
        low_hit_said("XMemMapPhysicalPagesScatter (side by side)", to, wanted.len() * PAGE, format_args!("first page {page:#x}, {} pages", wanted.len()));
    }
    let mut ok = true;
    let mut at = 0;
    while at < wanted.len() {
        let _busy = Busy::begin();
        let mut costed = Costed::begin(None);
        let mut ops: Vec<Op> = Vec::new();
        // (The group's pages are among the next `GROUP`.)
        let next: Vec<(usize, usize)> = wanted[at..].iter().take(GROUP).map(|w| (w.0, PAGE)).collect();
        let (_changing, mut physical) = remapping_and_views(&next);
        if let Some(costed) = &mut costed {
            costed.waited = costed.started.elapsed().as_nanos() as u64;
        }
        {
            let table = page_table();
            let mut touched = std::collections::HashSet::new();
            for &(to, page) in &wanted[at..] {
                if ops.len() == GROUP || !touched.insert(to) {
                    break;
                }
                let slice = table.pages.get(&page).cloned();
                if page != 0 && slice.is_none() {
                    tracing::warn!(page, "XMemMapPhysicalPagesScatter: unknown page");
                    ok = false;
                }
                ops.push(Op::new(to, slice));
                at += 1;
            }
        }
        if let Some(costed) = &mut costed {
            costed.pages = Some(ops.len());
        }
        ok &= change(&mut physical, ops);
    }
    ok
}

/// How many threads map a group of pages side by side (`VICTORY_MAP_THREADS`;
/// 8 unless set; 1: the caller alone, a page after the other; `auto`: 1 while
/// mapping takes little of the time, [`WIDE`] while the title streams as fast
/// as its pages are mapped, [`Busy`]).
///
/// shortcut: `auto` is not the default. The intro's diner was there in time
/// with it (one run, textures-d3), but in the dorm, where each call takes 0.3
/// ms of something that only one at a time gets (until a step of the mission,
/// after which it takes 0.01), 16 threads map no more pages than one, and the
/// groups hold the mapping lock: 260 ms a frame against 125 (textures-d4, -d2).
///
/// Mapping and unmapping a view wait for a lock that every protection change
/// of a view takes too, and our guards make 100,000 of those a second, from
/// many threads, in the world: 0.2 to 4 ms a page. One thread stands in that
/// queue once at a time. In a bench (60,000 views, five threads changing
/// protections) one thread mapped 1,500 pages a second, eight 30,000.
pub(crate) fn side_by_side() -> usize {
    // Views kept in the books alone are noted by the caller, one after the
    // other, with no call to stand in the host's queue for.
    if soft_views() != 0 {
        return 1;
    }
    // Diagnostics: 1 and 8 by turns.
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(on) = victory_gpu::switched("VICTORY_MAP_THREADS") {
        return if on { 8 } else { 1 };
    }
    match asked_threads() {
        Some(n) => n,
        None if BUSY.2.load(Ordering::Relaxed) => WIDE,
        None => 1,
    }
}
