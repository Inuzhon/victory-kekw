use super::*;

/// Mirrors records copied directly into placed shader-visible heaps. Calls
/// to `Create*View` are already mirrored by [`mirror`]; raw CPU copies leave
/// only write-watch pages to reveal which slots changed.
///
/// Upstream VIctory 86a5ed6 does the same and counts 1,300 to 14,400 such
/// slots a frame in the world of the title this fork works on, against a
/// few hundred views made by calls; without it those host slots stayed
/// null, or went on showing what they showed before.
/// `VICTORY_HEAP_SYNC=0`: not done, as before. [`SYNCED`] counts.
#[cfg(windows)]
pub(crate) fn sync_heaps() {
    use std::sync::atomic::Ordering::Relaxed;
    if !sync_on() {
        return;
    }
    let started = std::time::Instant::now();
    let (mut pages, mut looked, mut mirrored, mut tabled, mut later) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut views, mut bytes) = (0u64, 0u64);
    let mut spent = [0u64; 3];
    let since = |at: std::time::Instant| at.elapsed().as_nanos() as u64;
    let mut kinds = [0u64; 5];
    let mut short = 0u64;
    let mut wait: Vec<u32> = Vec::new();
    let frame = crate::frame::current();
    let (pages_a_job, records_a_job) = sync_jobs();
    let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
    for &(start, end, at) in heaps.iter() {
        // SAFETY: registered heaps are live (removed when dropped).
        let heap = unsafe { &*(at as *const Heap) };
        let (Some(Some(host)), Some(written), Some(step)) =
            (heap.host.get(), &heap.written, increment(heap.desc.kind))
        else {
            continue;
        };
        let step = u64::from(step);
        // Capped host heaps have no counterparts for the title slots reserved
        // for per-draw tables; raw writes there must not be mirrored.
        let mirrored_count = heap.desc.count.min(host.count());
        // The records of some frames ago that no draw read through a table
        // since: a shader may pick them by index.
        let before = host.copied_before(frame);
        let of_tables = std::sync::atomic::AtomicU64::new(0);
        crate::land::each_view(true, before.len().div_ceil(records_a_job), &|n| {
            let mut batch = host::QueueFlusher::new(host);
            for &index in before.chunks(records_a_job).nth(n).unwrap_or_default() {
                if host.copied_tabled(index, frame) {
                    of_tables.fetch_add(1, Relaxed);
                } else {
                    batch.mirror(index, start + u64::from(index) * step, false);
                }
            }
        });
        let of_tables = of_tables.into_inner();
        tabled += of_tables;
        mirrored += before.len() as u64 - of_tables;
        kinds[4] += before.len() as u64 - of_tables;
        // Those of the changed pages, made together at the end.
        let mut make: Vec<u32> = Vec::new();
        // Ranges of the heap to look at.
        let mut parts: Vec<(usize, usize)> = Vec::new();
        // Descriptor heap hooks: the slots the title's hooked writers and our own
        // calls wrote records into, in place of the changed pages.
        let hooked = crate::heap_hooks::adopted(start);
        if hooked {
            // First, a block that is not guarded any more (a change of mapping
            // opened it) is guarded again, and what was written there meanwhile is
            // noted: every write into the heap is a hooked one, or faults.
            let began = std::time::Instant::now();
            crate::heap_hooks::reguard(start, |from, to| written.take(from, to));
            spent[0] += since(began);
            for (first, n) in crate::heap_hooks::take(start).unwrap_or_default() {
                let from = start as usize + first as usize * step as usize;
                parts.push((from, from + n as usize * step as usize));
            }
        } else {
            let began = std::time::Instant::now();
            let taken = written.take(start as usize, end as usize);
            spent[0] += since(began);
            for (range_from, range_end) in taken {
                let mut page = range_from & !(crate::watch::PAGE - 1);
                while page < range_end {
                    parts.push((page.max(range_from), (page + crate::watch::PAGE).min(range_end)));
                    page += crate::watch::PAGE;
                }
            }
        }
        // The hooks' runs are short: more of them a job.
        let pages_a_job = if hooked { pages_a_job.max(parts.len() / 48) } else { pages_a_job };
        // A few pages a thread at a time: read, compared with what was last
        // seen there and sorted out, beside one another (14 ms a frame of one
        // thread at 160 pages, run faults-6).
        let began = std::time::Instant::now();
        let copied = host.copied_begin(step as usize);
        let samplers = heap.samplers();
        // (A hooked round is read through the kernel, as the donor's: a run of
        // marked slots is no page, and the heap's memory is read-only at the
        // title's addresses by design.)
        let in_place = sync_in_place() && step == 32 && crate::safecopy::on() && !hooked;
        let found: Vec<std::sync::Mutex<SyncPart>> = parts.chunks(pages_a_job).map(|_| Default::default()).collect();
        crate::land::each_view(true, found.len(), &|n| {
            let mut out = SyncPart::default();
            let mut page_bytes: Vec<u8> = Vec::new();
            let mut changed: Vec<u32> = Vec::new();
            let mut bits: Vec<u64> = Vec::new();
            for &(from, to) in parts.chunks(pages_a_job).nth(n).unwrap_or_default() {
                let slots = changed_slots(from, to, start as usize, step, mirrored_count);
                // A record that straddles the range's ends is left
                // to the range that holds its first byte.
                let first = ((from - start as usize) as u64).div_ceil(step).max(slots.start);
                let lead = (start + first * step) as usize;
                let records: &[u8] = if in_place {
                    // Read where they are, each record once, and compared
                    // as it is read (`host::Copied::changes_in_place`).
                    let count = (to.saturating_sub(lead) as u64 / step).min(slots.end.saturating_sub(first));
                    changed.clear();
                    // SAFETY: as below; title memory is read by a copy that
                    // fails where a page is not there.
                    let whole =
                        unsafe { copied.changes_in_place(first as u32, lead as *const u8, count as usize, &mut bits, &mut changed) };
                    out.pages += 1;
                    out.views += u64::from(crate::watch::guarded(from, to));
                    out.bytes += (to - from) as u64;
                    out.looked += count;
                    out.short += u64::from(!whole);
                    // What was read of the changed records is in the records
                    // last seen now.
                    // SAFETY: this part's records alone, which nothing else
                    // writes meanwhile.
                    unsafe { copied.seen(first as u32, count as usize) }
                } else {
                    // The page's records are read through the kernel, into a
                    // copy: a page the title unmaps meanwhile fails the read
                    // where 2,048 reads in place would fault.
                    page_bytes.resize(to - from, 0);
                    if !crate::host::read_into(from as *const u8, &mut page_bytes) {
                        continue;
                    }
                    // (A hooked run of marked slots is no page; nor does it ask
                    // the guards.)
                    if !hooked {
                        out.pages += 1;
                        out.views += u64::from(crate::watch::guarded(from, to));
                    }
                    out.bytes += (to - from) as u64;
                    let Some(records) = page_bytes.get(lead.wrapping_sub(from)..) else {
                        continue;
                    };
                    let count = (records.len() as u64 / step).min(slots.end.saturating_sub(first));
                    out.looked += count;
                    // Only the records that are not the ones last seen
                    // there (`host::Copied::changes`).
                    changed.clear();
                    // SAFETY: the parts are ranges of the heap apart from one
                    // another, and only records that lie whole in one are its.
                    unsafe { copied.changes(first as u32, &records[..(count * step) as usize], &mut changed) };
                    records
                };
                for &index in &changed {
                    let at = (u64::from(index) - first) as usize * step as usize;
                    let word = |n: usize| {
                        records
                            .get(at + 4 * n..at + 4 * n + 4)
                            .and_then(|b| b.try_into().ok())
                            .map_or(0, u32::from_le_bytes)
                    };
                    if !samplers && word(0) == VIEW_TAG {
                        let record = [VIEW_TAG, word(1), word(2)];
                        // A draw's own table: the draw makes what it
                        // reads of it (`draw.rs` `tables`).
                        if host.copied_tabled(index, frame) {
                            host.copied_view_address_sync(index, start + u64::from(index) * step, record, in_place);
                            out.tabled += 1;
                            continue;
                        }
                        // Buffer views and placed textures get no host
                        // slot from this anyway, they wait for a draw
                        // or a pass: noted some frames on, unless a
                        // draw's table turns out to hold them.
                        if matches!(word(2) >> KIND_SHIFT, CONSTANT | PLACED) && host.copied_waits() {
                            host.copied_view_address_sync(index, start + u64::from(index) * step, record, in_place);
                            out.wait.push(index);
                            continue;
                        }
                    }
                    // No view, in a slot that shows none: nothing to make or
                    // unmake (32,000 of 41,000 a frame on the water, run
                    // b2-water).
                    if word(0) != VIEW_TAG && host.shows_none(index) {
                        out.nothing += 1;
                        continue;
                    }
                    out.make.push(index);
                    out.kinds[if samplers {
                        3
                    } else if word(0) != VIEW_TAG {
                        0
                    } else if word(2) >> KIND_SHIFT == 0 {
                        1
                    } else {
                        2
                    }] += 1;
                }
            }
            *found[n].lock().unwrap_or_else(|e| e.into_inner()) = out;
        });
        drop(copied);
        for part in found {
            let mut part = part.into_inner().unwrap_or_else(|e| e.into_inner());
            pages += part.pages;
            views += part.views;
            bytes += part.bytes;
            looked += part.looked;
            short += part.short;
            tabled += part.tabled;
            kinds[0] += part.nothing;
            later += part.wait.len() as u64;
            mirrored += part.make.len() as u64;
            wait.append(&mut part.wait);
            make.append(&mut part.make);
            for (kind, n) in kinds.iter_mut().zip(part.kinds) {
                *kind += n;
            }
        }
        spent[1] += since(began);
        let began = std::time::Instant::now();
        crate::land::each_view(true, make.len().div_ceil(records_a_job), &|n| {
            let mut batch = host::QueueFlusher::new(host);
            for &index in make.chunks(records_a_job).nth(n).unwrap_or_default() {
                batch.mirror(index, start + u64::from(index) * step, false);
            }
        });
        spent[2] += since(began);
        if !wait.is_empty() {
            host.copied_wait(frame, std::mem::take(&mut wait));
        }
    }
    drop(heaps);
    let micros = started.elapsed().as_micros() as u64;
    for (count, n) in SYNCED.iter().zip([pages, looked, mirrored, micros, tabled, later]) {
        count.fetch_add(n, Relaxed);
    }
    let [taking, reading, making] = spent;
    for (count, n) in SYNC_SPLIT.iter().zip([views, bytes, taking, reading, making]) {
        count.fetch_add(n, Relaxed);
    }
    for (count, n) in SYNCED_KINDS.iter().zip(kinds) {
        count.fetch_add(n, Relaxed);
    }
    SYNC_SHORT.fetch_add(short, Relaxed);
}

/// Whether [`sync_heaps`] reads a changed page's records where they are, each
/// once, and compares each with the one last seen as it reads it, 32 bytes at
/// a time (`VICTORY_SYNC_IN_PLACE=1`; off by default: into a copy of the page
/// first, through the kernel, then compared, as before).
///
/// Ported from Belobug/VIctory-Belobug-AMD 15ab94e (measured there: the copy
/// and the compare were each a pass over all of the page, 7.4 and 5.3 ms a
/// frame of the six threads for 35 MB, run heapsync-ab1; on by default there
/// since 8822ed4). Here the round's "reading and comparing" was 2.6-3.1 ms a
/// frame (release run 233354), and the submitting thread waits for the
/// round. A page the title unmaps meanwhile fails where the copy failed; the
/// records before the place are taken as they were read.
#[cfg(windows)]
pub(crate) fn sync_in_place() -> bool {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_SYNC_IN_PLACE") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SYNC_IN_PLACE").is_some_and(|v| v != "0"))
}

/// Pages and records [`sync_heaps`] gives a thread at a time
/// (`VICTORY_SYNC_FINE=1`: [`SYNC_PAGES_FINE`] and [`SYNC_AT_A_TIME_FINE`];
/// off by default: [`SYNC_PAGES`] and [`SYNC_AT_A_TIME`], as before).
///
/// Ported from Belobug/VIctory-Belobug-AMD a284ca7: a round for a submission
/// finds a dozen pages or so; by eight a job that was two jobs, on two of the
/// six threads, while the submission waited for the round (2 to 3.4 ms at a
/// time, their run city4).
#[cfg(windows)]
pub(crate) fn sync_jobs() -> (usize, usize) {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(fine) = crate::ab::pick("VICTORY_SYNC_FINE") {
        return if fine { (SYNC_PAGES_FINE, SYNC_AT_A_TIME_FINE) } else { (SYNC_PAGES, SYNC_AT_A_TIME) };
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("VICTORY_SYNC_FINE").is_some_and(|v| v != "0")) {
        (SYNC_PAGES_FINE, SYNC_AT_A_TIME_FINE)
    } else {
        (SYNC_PAGES, SYNC_AT_A_TIME)
    }
}

/// With the frame line: what [`sync_heaps`] did per frame over `frames`.
/// Nothing while no heap page changed.
#[cfg(windows)]
pub(crate) fn sync_line(frames: f64) {
    crate::heap_hooks::line(frames);
    let [twins, moved, lost] = [0, 1, 2].map(|i| host::TWINS[i].swap(0, std::sync::atomic::Ordering::Relaxed));
    if twins > 0 {
        tracing::info!(
            "raw twins of buffer views made per frame (VICTORY_RAW_VIEWS=0: none): {:.0}, of them {:.1} that do not begin on 16 bytes ({:.1} null)",
            twins as f64 / frames,
            moved as f64 / frames,
            lost as f64 / frames
        );
    }
    let [pages, looked, mirrored, micros, tabled, later, waited] = [0, 1, 2, 3, 4, 5, 6].map(|i| SYNCED[i].swap(0, std::sync::atomic::Ordering::Relaxed));
    let split = [0, 1, 2, 3, 4].map(|i| SYNC_SPLIT[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64);
    let kinds = [0, 1, 2, 3, 4].map(|i| SYNCED_KINDS[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / frames);
    let short = SYNC_SHORT.swap(0, std::sync::atomic::Ordering::Relaxed);
    let quick = [0, 1].map(|i| host::SPANS_QUICK[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / frames);
    if quick[0] > 0.0 || sync_jobs().0 == SYNC_PAGES_FINE {
        tracing::info!(
            "writes of view slots per frame (VICTORY_SPANS_QUICK=1): {:.0} leaving the placed views' spans alone, {:.0} under \
             their lock; the heaps' records in jobs of {} pages (VICTORY_SYNC_FINE)",
            quick[0],
            quick[1],
            sync_jobs().0
        );
    }
    if pages == 0 {
        return;
    }
    if sync_in_place() {
        tracing::info!(
            "the heaps' records read where they are (VICTORY_SYNC_IN_PLACE=1): {:.1} pages per frame, {short} of them not all \
             there since the last line",
            pages as f64 / frames
        );
    }
    tracing::info!(
        "descriptor records the title copied into its heap as bytes (VICTORY_HEAP_SYNC=0: not looked for): per frame \
         {:.1} changed heap pages, {:.0} slots looked at, {:.1} whose record was new and was mirrored, {:.1} new ones of \
         draws' tables left to the draws, {:.1} that waited for a draw first, {:.2} ms ({:.2} ms waited for); of the mirrored \
         {:.0} no views (with those of slots that show none), {:.0} of objects, {:.0} others, {:.0} samplers, {:.0} that waited and no draw came; \
         {:.1} of the pages guarded views, {:.1} MB read; {:.2} ms asking, {:.2} reading and comparing, {:.2} making",
        pages as f64 / frames,
        looked as f64 / frames,
        mirrored as f64 / frames,
        tabled as f64 / frames,
        later as f64 / frames,
        micros as f64 / 1000.0 / frames,
        waited as f64 / 1000.0 / frames,
        kinds[0],
        kinds[1],
        kinds[2],
        kinds[3],
        kinds[4],
        split[0] / frames,
        split[1] / (1 << 20) as f64 / frames,
        split[2] / 1e6 / frames,
        split[3] / 1e6 / frames,
        split[4] / 1e6 / frames
    );
}

/// Title descriptor slots in a changed byte range that have host counterparts.
/// `range_end` is exclusive.
#[cfg(windows)]
pub(crate) fn changed_slots(
    range_from: usize,
    range_end: usize,
    heap_start: usize,
    step: u64,
    mirrored_count: u32,
) -> std::ops::Range<u64> {
    let from = (range_from - heap_start) as u64;
    let to = (range_end - heap_start) as u64;
    let first = from / step;
    let last = to.div_ceil(step).min(u64::from(mirrored_count));
    first.min(last)..last
}

/// The title's view heap that shaders of a list without one get their views
/// from (`draw.rs`, `bind`): the title's structure builder binds root views
/// only, and the host shows those, and memory by address, through heap slots.
/// The biggest there is. `VICTORY_LENT_HEAP=0`: none, such a dispatch is
/// dropped, as before.
#[cfg(windows)]
pub(crate) fn lent_heap() -> Option<usize> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_LENT_HEAP").is_none_or(|v| v != "0")) {
        return None;
    }
    let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
    heaps
        .iter()
        // SAFETY: registered heaps are live (removed when dropped).
        .map(|&(_, _, h)| (h, unsafe { &*(h as *const Heap) }))
        .filter(|(_, heap)| !heap.samplers() && matches!(heap.host.get(), Some(Some(_))))
        .max_by_key(|(_, heap)| heap.desc.count)
        .map(|(h, _)| h)
}

/// `f` of the title heap at `heap`, if that heap still exists; it stays
/// until `f` is done.
#[cfg(windows)]
pub(crate) fn with_heap<T>(heap: usize, f: impl FnOnce(&Heap) -> T) -> Option<T> {
    let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
    // SAFETY: registered heaps are live (removed when dropped).
    heaps.iter().any(|&(_, _, h)| h == heap).then(|| f(unsafe { &*(heap as *const Heap) }))
}

/// Gives back dynamic slots of the host heap behind the title heap at
/// `heap`, if that host heap instance (`id`) still exists.
/// Only retire their resources when the host recording cannot run again.
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn release_dynamic(heap: usize, id: u64, first: u32, n: u32, retire_resources: bool) {
    let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
    if heaps.iter().any(|&(_, _, h)| h == heap)
        // SAFETY: registered heaps are live (removed when dropped).
        && let Some(Some(host)) = unsafe { &*(heap as *const Heap) }.host.get()
    {
        host.release(id, first, n, retire_resources);
    }
}

/// Gives back a batch of `(heap, id, first, n)` dynamic slot ranges, acquiring
/// `SHADER_HEAPS` once for the whole batch and each host heap's dynamic-slot
/// lock once per distinct `(heap, id)` pair. `retire_resources` as for
/// [`release_dynamic`].
#[cfg(windows)]
pub(crate) fn release_dynamic_batch(ranges: &[(usize, u64, u32, u32)], retire_resources: bool) {
    let Some(&(first_heap, first_id, _, _)) = ranges.first() else {
        return;
    };
    let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
    let host_for = |heap: usize| -> Option<&host::HostHeap> {
        if heaps.iter().any(|&(_, _, h)| h == heap) {
            // SAFETY: registered heaps are live (removed when dropped, which
            // takes the `SHADER_HEAPS` write lock we hold shared here).
            unsafe { &*(heap as *const Heap) }.host.get()?.as_ref()
        } else {
            None
        }
    };

    // Fast path (the 99% case): every entry belongs to the same `(heap, id)`.
    // Single `SHADER_HEAPS` lookup, single `HostHeap` lock, zero allocations.
    if ranges
        .iter()
        .all(|&(h, id, _, _)| h == first_heap && id == first_id)
    {
        if let Some(host) = host_for(first_heap) {
            host.release_batch(first_id, ranges.iter().map(|&(_, _, first, n)| (first, n)), retire_resources);
        }
        return;
    }

    // General path: group entries by `(heap, id)` so each distinct live host
    // heap is looked up and locked at most once per identity.
    let mut grouped = ranges.to_vec();
    grouped.sort_unstable_by_key(|&(h, id, _, _)| (h, id));
    for group in grouped.chunk_by(|a, b| a.0 == b.0 && a.1 == b.1) {
        let (heap, id, _, _) = group[0];
        if let Some(host) = host_for(heap) {
            host.release_batch(id, group.iter().map(|&(_, _, first, n)| (first, n)), retire_resources);
        }
    }
}

/// Runs `f` with the host heap of the title's largest view heap, if there is
/// one (nothing is waited for).
#[cfg(windows)]
pub(crate) fn with_view_heap<T>(f: impl FnOnce(&host::HostHeap) -> T) -> Option<T> {
    let heaps = SHADER_HEAPS.try_read().ok()?;
    let host = heaps
        .iter()
        // SAFETY: registered heaps are live (removed when dropped).
        .map(|&(_, _, at)| unsafe { &*(at as *const Heap) })
        .filter(|heap| !heap.samplers())
        .filter_map(|heap| heap.host.get()?.as_ref())
        .max_by_key(|host| host.count())?;
    Some(f(host))
}

/// Makes dynamic slot `index` of the host heap behind the title heap at
/// `heap`, if that heap still exists, the constant buffer view of `size`
/// bytes of `buffer` at `gpu`.
#[cfg(windows)]
pub(crate) fn constant_slot(
    heap: usize,
    index: u32,
    buffer: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    gpu: u64,
    size: u32,
) {
    let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
    if heaps.iter().any(|&(_, _, h)| h == heap)
        // SAFETY: registered heaps are live (removed when dropped).
        && let Some(Some(host)) = unsafe { &*(heap as *const Heap) }.host.get()
    {
        host.constant_at(index, buffer, gpu, size);
    }
}

/// Makes dynamic slot `index` of each host heap behind the title heap at
/// `heap`, if that heap still exists, the constant buffer view of `size` bytes
/// of `buffer` at `gpu`, acquiring `SHADER_HEAPS` once and caching the last
/// resolved `HostHeap`.
#[cfg(windows)]
pub(crate) fn constant_slots_batch(
    buffer: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    buffer_gpu: u64,
    slots: impl IntoIterator<Item = (usize, u32, u64, u32)>,
) {
    let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
    let mut cached: (usize, Option<&host::HostHeap>) = (0, None);
    for (heap, index, gpu, size) in slots {
        let host = if heap == cached.0 && heap != 0 {
            cached.1
        } else {
            let resolved = if heaps.iter().any(|&(_, _, h)| h == heap) {
                // SAFETY: registered heaps are live while `SHADER_HEAPS` is held.
                unsafe { &*(heap as *const Heap) }.host.get().and_then(|h| h.as_ref())
            } else {
                None
            };
            cached = (heap, resolved);
            resolved
        };
        if let Some(host) = host {
            host.constant_at_with_base(index, buffer, buffer_gpu, gpu, size);
        }
    }
}

/// Hardware ray tracing: points the shader-visible heaps' slots that view the
/// console structure at `console_va` at the host structure `host_va`, just
/// built or made again elsewhere ([`host::HostHeap::refresh_tlas`]). (Ported
/// from Leslie-d-a/VIctory-NVIDIA-HWRT 61e389e0; original by dakisback2 ecc49d5b.)
#[cfg(windows)]
#[allow(dead_code)] // called by the hardware ray tracing path, which this build may not include
pub(crate) fn refresh_tlas_views(
    console_va: u64,
    host_va: u64,
    kept: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
) {
    let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
    for &(_, _, at) in heaps.iter() {
        // SAFETY: registered heaps stay alive until `Heap::drop`, which takes
        // the write lock on `SHADER_HEAPS`.
        let heap = unsafe { &*(at as *const Heap) };
        if !heap.samplers()
            && let Some(Some(host)) = heap.host.get()
        {
            host.refresh_tlas(console_va, host_va, kept);
        }
    }
}


impl Heap {
/// Whether this is a sampler heap.
pub(crate) fn samplers(&self) -> bool {
    self.desc.kind == SAMPLERS
}

/// The host heap, made on first use from what the title wrote so far.
/// Made late because a host view heap the size of the title's
/// costs over 100 MB of commit, which its boot needs for its page pool.
#[cfg(windows)]
pub(crate) fn host(&self) -> Option<&host::HostHeap> {
    if let Some(h) = self.host.get() {
        return h.as_ref();
    }
    if self.desc.flags & SHADER_VISIBLE == 0 || !matches!(self.desc.kind, VIEWS_KIND | SAMPLERS)
    {
        return None;
    }
    let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
    // A recorder can take the fast path as soon as the OnceLock is
    // initialized. Publish only after replaying the queued writes.
    self.host
        .get_or_init(|| {
            let step = u64::from(increment(self.desc.kind)?);
            let h = host::HostHeap::new(self.samplers(), self.desc.count)?;
            {
                let mut batch = host::QueueFlusher::new(&h);
                for i in pending.drain(..) {
                    batch.mirror(i, self.start + u64::from(i) * step, false);
                }
            }
            Some(h)
        })
        .as_ref()
}

/// The handle of descriptor `index` of this heap.
#[cfg(windows)]
pub(crate) fn handle(&self, index: u32) -> Option<u64> {
    let step = u64::from(increment(self.desc.kind)?);
    (index < self.desc.count).then(|| self.start + u64::from(index) * step)
}

/// The descriptor index of `handle` in this heap, if it lies in it.
pub(crate) fn index(&self, handle: u64) -> Option<u32> {
    let step = u64::from(increment(self.desc.kind)?);
    let at = handle.checked_sub(self.start)?;
    let index = at / step;
    (index < u64::from(self.desc.count)).then_some(index as u32)
}
}
