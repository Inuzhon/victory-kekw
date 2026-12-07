use super::*;

/// The number in the name of a list of ours ("victory host list 7", which the
/// debug layer ends with a note of its own in brackets).
#[cfg(feature = "diagnostics")]
pub(crate) fn list_number(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("victory host list ")?;
    let digits = rest.split(' ').next()?;
    (rest.len() == digits.len() || rest[digits.len()..].starts_with(" (")).then(|| digits.parse().ok()).flatten()
}

/// Whether a list's indirect-work budget lives in the card's own memory
/// (`VICTORY_INDIRECT_CARD_BUDGET=0` keeps it in memory the CPU maps, as
/// before). The clamp charges it with atomics, at least two in a row for
/// every clamp; in mapped memory on a card of its own each of them
/// crosses the bus.
pub(crate) fn card_budget() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_INDIRECT_CARD_BUDGET").is_none_or(|v| v != "0"))
}

/// Whether host lists' indirect-work budgets in memory the CPU maps share
/// buffers (`VICTORY_BUDGET_PACK=1`; off by default). Those words are 256
/// bytes, and each list made a shared buffer of its own for them: a
/// committed buffer takes 64 KiB, and 602 of them held 37 MB in the first
/// area upstream. With the switch a list's mapped budget is a 256-byte slot
/// of a 64 KiB buffer of [`BUDGET_SLABS`], zeroed when taken, given back
/// behind the submissions running when its list goes ([`retire`]).
///
/// Only the mapped words are packed. Shaders reach them through their
/// address (a root view: no barrier names the buffer), and with the card's
/// copy ([`card_budget`], on by default) the list only copies its notes
/// into them at its end, with the buffer promoted from common as every
/// buffer is, never moved between states by a barrier of ours. The card's
/// copy is moved between states by the list's own barriers, so it stays a
/// buffer of its own: other lists sharing it would see those barriers.
pub(crate) fn budget_pack() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BUDGET_PACK").is_some_and(|v| v == "1"))
}

/// What a list leaves out when it closes (`VICTORY_CLOSE_LEAN`): `notes` 1,
/// the copy of the clamp's notes out of the card's budget and the barriers
/// around it (the notes only feed the log: largest mesh group count,
/// records refused); any other value but `0`, 2, also the moves of the
/// list's indirect scratch buffers back to common. Each of these buffers
/// is the list's own and decays to common when the submission finishes,
/// as every buffer does, so the next recording finds it there anyway.
pub(crate) fn close_lean() -> u8 {
    static LEAN: OnceLock<u8> = OnceLock::new();
    *LEAN.get_or_init(|| match std::env::var("VICTORY_CLOSE_LEAN").as_deref() {
        Err(_) | Ok("0") => 0,
        Ok("notes") => 1,
        Ok(_) => 2,
    })
}

/// Whether each list of a submission runs and is timed on its own, slow
/// ones logged with their commands and every command's time summed by
/// pipeline (`VICTORY_GPU_TIMING`, diagnostics builds).
#[cfg(feature = "diagnostics")]
pub(crate) fn timing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_GPU_TIMING"))
}

/// Whether every noted command is timed on the card with the submissions
/// left as they are, summed by pipeline for the five-second report
/// (`VICTORY_GPU_TIMES`, diagnostics builds). `VICTORY_GPU_TIMING` reads
/// about ten times the real frame, as the card stands between its lists.
#[cfg(feature = "diagnostics")]
pub(crate) fn gpu_times() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_GPU_TIMES"))
}

/// Names a host object for the device-removed report, which names the
/// allocations a page fault hit (only with device-removed data on), or for
/// the frame recorder (`VICTORY_RECORD`).
pub(crate) fn name(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::book::on()
        && let Ok(resource) = object.cast::<ID3D12Resource>()
    {
        let text = text();
        crate::book::made(&resource, || text.clone());
        return name_it(object, || text);
    }
    name_it(object, text);
}

pub(crate) fn name_it(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::replay::record::on() {
        let text = text();
        crate::replay::record::name(object, &text);
        if dred_any()
            && let Ok(object) = object.cast::<ID3D12Object>()
        {
            // SAFETY: a plain call on a live object.
            let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text)) };
        }
        return;
    }
    if dred_any()
        && let Ok(object) = object.cast::<ID3D12Object>()
    {
        // SAFETY: a plain call on a live object.
        let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text())) };
    }
}

/// Whether lists share their scratch chunks: a list takes a chunk when it
/// first needs one, a small one first, and gives all of them back when it
/// is reset or dropped, for the next list. Before, a list kept every chunk
/// it ever took (4 MiB each) for as long as it lived, used or not, and the
/// host lists of held submissions, which live for one submission, each
/// made theirs anew: some 57 upload buffers of 4 MiB made, zeroed and
/// freed per frame of gameplay (run 60).
/// `VICTORY_SCRATCH_POOL=0`: chunks of 4 MiB kept by their list, as before.
pub(crate) fn scratch_pool() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SCRATCH_POOL").is_none_or(|v| v != "0"))
}

/// Whether a list gives its scratch chunks back when its submission lands
/// ([`HostList::release_scratch`]; on by default, `VICTORY_SCRATCH_AT_LANDING=0`: at its reset).
pub(crate) fn scratch_at_landing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SCRATCH_AT_LANDING").is_none_or(|v| v != "0"))
}

/// Whether [`HostList::fill_scratch`] uses shared memory so [`card_steps`]
/// can fill root constant buffers on the card (`VICTORY_SCRATCH_SHARED=0`:
/// upload memory, as before).
pub(crate) fn scratch_shared() -> bool {
    crate::toggled!("VICTORY_SCRATCH_SHARED")
}

/// Whether pooled [`HostList`] scratch chunks (`<= SCRATCH_CHUNK`) use CPU
/// write-back (`L0`) memory: on by default on discrete NVIDIA adapters, or set
/// via `VICTORY_SCRATCH_WB=1`/`0`.
pub(crate) fn scratch_wb(host: &Host) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("VICTORY_SCRATCH_WB") {
        Some(v) if v == "0" => false,
        Some(_) => true,
        None => host.discrete_nvidia(),
    })
}

/// Picks a kept chunk of `size` bytes from `spare`: write-combined callers
/// (`wb == false`) only take write-combined chunks; write-back callers prefer
/// write-back chunks and reuse write-combined fallback chunks when none exist.
#[allow(dead_code)]
pub(crate) fn take_spare_wb<T>(spare: &mut Spare<T>, size: u64, wb: bool, is_wb: impl Fn(&T) -> bool) -> Option<T> {
    spare
        .take_if(size, |t| is_wb(t) == wb)
        .or_else(|| wb.then(|| spare.take(size)).flatten())
}

/// A scratch chunk of `size` bytes or more: one kept ([`SPARE`]) or a new
/// one; and its size. `wb` requests CPU write-back (`L0`) memory for hot
/// pooled scratch chunks; streaming callers (`plane_upload`) pass `false` so
/// they stay write-combined and never swap with write-back scratch chunks.
///
/// A small first chunk ([`SCRATCH_FIRST`]) asked for while none of them is
/// kept is a kept 4 MiB one of the same memory. Without that, on an RTX 5080
/// (Jason's balcony, Series S) the spares sat at their bound the whole time,
/// all of them 4 MiB ones, while some 35 small first chunks a frame were made
/// new and as many came back past the bound and were freed (about 1 ms each,
/// a committed upload buffer).
pub(crate) fn take_chunk(host: &Host, size: u64, wb: bool) -> Option<(Chunk, u64)> {
    take_chunk_kind(host, size, wb, false)
}

/// [`take_chunk`], from the shared-memory pool ([`SPARE_SHARED`]) with `shared`.
pub(crate) fn take_chunk_kind(host: &Host, size: u64, wb: bool, shared: bool) -> Option<(Chunk, u64)> {
    let pool = if shared { &SPARE_SHARED } else { &SPARE };
    if scratch_pool() {
        let mut spare = pool.lock().unwrap_or_else(|e| e.into_inner());
        // A write-back chunk asked for and none kept: a write-combined one
        // serves (`take_spare_wb`).
        let any = scratch_any_size();
        if let Some((chunk, size)) = take_kept(&mut spare, size, any, |c| shared || c.wb == wb)
            .or_else(|| (wb && !shared).then(|| take_kept(&mut spare, size, any, |_| true)).flatten())
        {
            ALIVE[3].fetch_sub(1, Ordering::Relaxed);
            ALIVE[4].fetch_sub(size, Ordering::Relaxed);
            ALIVE[5].fetch_add(1, Ordering::Relaxed);
            return Some((chunk, size));
        }
    }
    let (buffer, data, actual_wb) = if shared {
        let (b, d) = host.shared_buffer(size)?;
        (b, d, false)
    } else {
        host.upload_buffer_maybe_wb(size, wb)?
    };
    name(&buffer, || if shared { "list shared scratch" } else { "list scratch" }.into());
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    ALIVE[1].fetch_add(1, Ordering::Relaxed);
    ALIVE[2].fetch_add(size, Ordering::Relaxed);
    let chunk = Chunk {
        buffer,
        data: data as usize,
        gpu,
        wb: actual_wb,
    };
    Some((chunk, size))
}

/// A kept chunk matching `fits` for a list that asks for `size` bytes, and
/// its size: one of that size, else, for a small first chunk with `any`, a
/// kept 4 MiB one.
pub(crate) fn take_kept<T>(spare: &mut Spare<T>, size: u64, any: bool, fits: impl Fn(&T) -> bool) -> Option<(T, u64)> {
    spare.take_if(size, &fits).map(|c| (c, size)).or_else(|| {
        (any && size == SCRATCH_FIRST)
            .then(|| spare.take_if(SCRATCH_CHUNK, &fits).map(|c| (c, SCRATCH_CHUNK)))
            .flatten()
    })
}

/// Whether a list's small first chunk may be a kept 4 MiB one
/// (`VICTORY_SCRATCH_ANY_SIZE`, on; `=0`: only one of its own size).
pub(crate) fn scratch_any_size() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SCRATCH_ANY_SIZE").is_none_or(|v| v != "0"))
}

/// A list is done with `chunks` (it was reset after its submissions ran,
/// or dropped): kept for the next list, or freed past [`SPARE_MOST`] and
/// without the pool.
pub(crate) fn give_chunks(chunks: Vec<(Chunk, u64)>) {
    give_chunks_to(chunks, false);
}

pub(crate) fn give_chunks_to(chunks: Vec<(Chunk, u64)>, shared: bool) {
    if chunks.is_empty() {
        return;
    }
    let mut freed = Vec::new();
    {
        let pool = if shared { &SPARE_SHARED } else { &SPARE };
        let mut spare = pool.lock().unwrap_or_else(|e| e.into_inner());
        for (chunk, size) in chunks {
            let back = if scratch_pool() {
                let limit = if keep_freed() && !crate::residency::limited_host_ram() {
                    SPARE_KEPT
                } else {
                    SPARE_MOST
                };
                let other = ALIVE[4].load(Ordering::Relaxed).saturating_sub(spare.bytes);
                spare.give(chunk, size, limit.saturating_sub(other))
            } else {
                Some(chunk)
            };
            match back {
                None => {
                    ALIVE[3].fetch_add(1, Ordering::Relaxed);
                    ALIVE[4].fetch_add(size, Ordering::Relaxed);
                }
                Some(chunk) => {
                    ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                    freed.push(chunk);
                }
            }
        }
    }
    // With `VICTORY_ALLOCATOR_TRIM=1`, every ten seconds: the chunks kept all
    // that while and never taken go too (memory stack by skornuta,
    // skornuta/victory-memory-stack 57fb136, GPL-3.0). No list holds them.
    if allocator_trim().is_some() {
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = now_ms();
        let last = LAST.load(Ordering::Relaxed);
        if now >= last + 10_000 && LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            for pool in [&SPARE, &SPARE_SHARED] {
                let trimmed = pool.lock().unwrap_or_else(|e| e.into_inner()).trim();
                for (chunk, size) in trimmed {
                    ALIVE[3].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[4].fetch_sub(size, Ordering::Relaxed);
                    ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                    SPARE_TRIMMED.fetch_add(size, Ordering::Relaxed);
                    freed.push(chunk);
                }
            }
        }
    }
    // Freed outside the lock.
    drop(freed);
}

/// [`give_chunks`] for a list whose submission has landed but which is reset only after the
/// bury lag ([`HostList::release_scratch`]): the chunks the spare pool takes go there, and
/// the others are handed back, to be freed at that reset as before (nothing is freed earlier
/// than it was).
pub(crate) fn spare_what_fits(chunks: Vec<(Chunk, u64)>) -> Vec<(Chunk, u64)> {
    let mut kept = Vec::new();
    let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    let limit = if keep_freed() && !crate::residency::limited_host_ram() {
        SPARE_KEPT
    } else {
        SPARE_MOST
    };
    for (chunk, size) in chunks {
        match spare.give(chunk, size, limit) {
            None => {
                ALIVE[3].fetch_add(1, Ordering::Relaxed);
                ALIVE[4].fetch_add(size, Ordering::Relaxed);
            }
            Some(chunk) => kept.push((chunk, size)),
        }
    }
    kept
}

/// The most bytes [`UPLOAD_SPARE`] keeps of each kind
/// (`VICTORY_UPLOAD_POOL_MB`, 1024, 128 on a small host; 0: no pool, a
/// buffer per copy as before). Every copy a list recorded made a buffer of
/// its own and waited for it to be resident: 19,324 shared buffers and 9.3 s
/// of waits in a 5-minute session (RTX 4090). Two kinds of it sit in L0:
/// with under 24 GiB of RAM they add up past the 8 GiB Windows gives the
/// card (issue #1520).
pub(crate) fn upload_pool_most() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| {
        crate::residency::scaled_default(
            std::env::var("VICTORY_UPLOAD_POOL_MB").ok().and_then(|v| v.trim().parse().ok()),
            128,
            1024,
        )
    }) << 20
}

pub(crate) fn take_upload(shared: bool, class: u64) -> Option<Chunk> {
    UPLOAD_SPARE[usize::from(shared)].lock().unwrap_or_else(|e| e.into_inner()).take_if(class, |c| !c.wb)
}

/// The copy sources of a list whose submissions have run.
pub(crate) fn give_uploads(pooled: Vec<(Chunk, u64, bool)>) {
    if pooled.is_empty() {
        return;
    }
    let most = upload_pool_most();
    let mut freed = Vec::new();
    for (chunk, class, shared) in pooled {
        if let Some(chunk) = UPLOAD_SPARE[usize::from(shared)].lock().unwrap_or_else(|e| e.into_inner()).give(chunk, class, most) {
            freed.push(chunk);
        }
    }
    // Freed outside the lock.
    drop(freed);
}

/// Under memory pressure: the kept copy sources down to [`SPARE_MOST`] of
/// each kind, the ones given last kept, while plenty of the PC's memory is
/// free ([`keeps_under_pressure`]); else down to a hot floor, all of them
/// gone only when commit is critical ([`spare_trim_to`]).
pub(crate) fn trim_spare_uploads() {
    let most = spare_trim_to(keeps_under_pressure(), crate::residency::critical_commit());
    for spare in &UPLOAD_SPARE {
        let freed = spare.lock().unwrap_or_else(|e| e.into_inner()).trim_to(most);
        drop(freed); // Release D3D12 objects outside the lock.
    }
}

/// The bytes spares of copy sources are trimmed to. With plenty of the PC's
/// memory free ([`keeps_under_pressure`]) the usual [`SPARE_MOST`]; with
/// memory short a hot floor, all gone only when commit is critical: on a
/// 16 GB PC the host's memory pressure never clears (recovering needs 5 GiB
/// free), and wiping the spares whole at 1 Hz made each second's first
/// copies wait for fresh allocations (#1520). Every input is a parameter,
/// so a test can replay it.
pub(crate) fn spare_trim_to(keeps: bool, critical: bool) -> u64 {
    if keeps {
        SPARE_MOST
    } else if critical {
        0
    } else {
        SPARE_FLOOR
    }
}

/// Whether spares are kept, down to [`SPARE_MOST`], under memory pressure:
/// with 8 GiB or more of the PC's memory free. The pressure is then the
/// commit limit's, not the memory's: with 64 GB and a system-managed page
/// file the commit headroom stays under 4 GiB while the title runs, with
/// 20 GB of memory free, and the spares freed every second were made again
/// at once (RTX 4090: 12,925 chunks, 13.5 GB and 7.7 s of waits in a
/// 5-minute session). With memory short they all go, as before: on a
/// 16 GB PC keeping them cost some 40 ms a frame of waits for flights
/// (PR #57).
pub(crate) fn keeps_under_pressure() -> bool {
    crate::residency::physical_free() >= 8 << 30
}

/// [`trim_spare_chunks`] for a hard flush (F7).
pub(crate) fn drop_spare_chunks() {
    trim_spare_chunks();
}

/// Drops spare scratch chunks kept idle when host memory is pressured (down
/// to [`spare_trim_to`]'s line, over both pools).
/// Returns the bytes freed; zero if the pools were already empty.
pub fn trim_spare_chunks() -> u64 {
    uav_pool::trim_uav_spare_pressure();
    let mut left = spare_trim_to(keeps_under_pressure(), crate::residency::critical_commit());
    let mut freed: Vec<(Chunk, u64)> = Vec::new();
    for pool in [&SPARE, &SPARE_SHARED] {
        let mut spare = pool.lock().unwrap_or_else(|e| e.into_inner());
        if left == 0 {
            spare.bytes = 0;
            spare.low = 0;
            freed.append(&mut spare.kept);
        } else {
            // The chunks given last are kept.
            while spare.bytes > left && !spare.kept.is_empty() {
                let (chunk, size) = spare.kept.remove(0);
                spare.bytes -= size;
                freed.push((chunk, size));
            }
            spare.low = spare.low.min(spare.bytes);
            left = left.saturating_sub(spare.bytes);
        }
    }
    if freed.is_empty() {
        return 0;
    }
    let count = freed.len() as u64;
    let bytes: u64 = freed.iter().map(|(_, s)| *s).sum();
    ALIVE[1].fetch_sub(count, Ordering::Relaxed);
    ALIVE[2].fetch_sub(bytes, Ordering::Relaxed);
    ALIVE[3].fetch_sub(count, Ordering::Relaxed);
    ALIVE[4].fetch_sub(bytes, Ordering::Relaxed);
    drop(freed);
    bytes
}

/// Drain both idle scratch pools and the pooled copy sources ([`UPLOAD_SPARE`])
/// after an upload allocation runs out of memory. Shared scratch also uses the
/// PC memory budget available to the card. Drop the resources outside the locks
/// and count the bytes released before retrying the allocation.
pub(crate) fn free_all_spares() -> u64 {
    let chunks = [&SPARE, &SPARE_SHARED].map(|pool| {
        pool.lock().unwrap_or_else(|e| e.into_inner()).trim_to(0)
    });
    let count = chunks.iter().map(|pool| pool.len() as u64).sum();
    let mut bytes: u64 = chunks.iter().flatten().map(|(_, size)| *size).sum();
    ALIVE[1].fetch_sub(count, Ordering::Relaxed);
    ALIVE[2].fetch_sub(bytes, Ordering::Relaxed);
    ALIVE[3].fetch_sub(count, Ordering::Relaxed);
    ALIVE[4].fetch_sub(bytes, Ordering::Relaxed);
    drop(chunks);
    for spare in &UPLOAD_SPARE {
        let uploads = spare.lock().unwrap_or_else(|e| e.into_inner()).trim_to(0);
        bytes += uploads.iter().map(|(_, size)| *size).sum::<u64>();
    }
    bytes
}

/// What `make` gives, and when it failed for want of memory (`E_OUTOFMEMORY`)
/// what it gives once more after `free` gave memory back; with the bytes
/// `free` gave back (0: not asked again).
pub(crate) fn make_or_free_and_retry<T>(
    make: impl Fn() -> windows::core::Result<T>,
    free: impl FnOnce() -> u64,
) -> (windows::core::Result<T>, u64) {
    match make() {
        Err(e) if e.code() == windows::Win32::Foundation::E_OUTOFMEMORY => match free() {
            0 => (Err(e), 0),
            freed => (make(), freed),
        },
        made => (made, 0),
    }
}

/// Whether the compare of a flight's ranges also captures the pieces it
/// finds differing, in the same submission (`VICTORY_LAND_CAPTURE=1`; off
/// by default), so that the relay merges them without a fetch.
///
/// Why: the relay read the compare's results once the flight had run, and
/// then fetched the pieces flagged with a list of its own: a second trip to
/// the card. On the drawing queue that fetch ran behind everything sent
/// meanwhile, most of a frame; the thread that lands stood 18 ms of a 57 ms
/// frame waiting for fetches (run behind-1), and every wait for a landing
/// with it. A capture is done when the flight's work is, in the flight's
/// own place on the queue: it holds exactly what the flight left, behind
/// exactly the sends of title bytes ahead of it (`CardPlan::sent_as`).
///
/// A plan gets slots for as many pieces as its flown ranges hold, up to an
/// eighth of the buffer (`VICTORY_LAND_CAPTURE_MB`, 128); pieces past them,
/// and pieces of plans that got none, are fetched as before.
pub(crate) fn land_capture() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LAND_CAPTURE").is_some_and(|v| v == "1") && relay())
}

pub(crate) fn land_capture_bytes() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| std::env::var("VICTORY_LAND_CAPTURE_MB").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(128).clamp(4, 2048))
        << 20
}

/// Takes `n` entries of [`CardShared::jobs`] for the plan being made, or
/// `None` when fewer are left. The first a plan takes counts it as out
/// (`counted`, which the plan's compare then does not count again), so
/// that `Host::card_done` of another plan does not start the entries again
/// under it: the lock is not held while a plan records its lists.
pub(crate) fn take_card_jobs(n: u32, cap: u32, counted: &mut bool) -> Option<u32> {
    let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
    let work = work.as_mut()?;
    if n > cap.saturating_sub(work.jobs_taken) {
        return None;
    }
    if !*counted {
        work.out += 1;
        *counted = true;
    }
    let first = work.jobs_taken;
    work.jobs_taken += n;
    Some(first)
}
