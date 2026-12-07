use super::*;

/// Whether the address space is walked for the memory map line
/// ([`log_memory_map`]). On by default (this module is in diagnostics
/// builds only); `VICTORY_MEMORY_MAP=0` leaves the walk out.
pub(crate) fn memory_map() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_MEMORY_MAP").is_none_or(|v| v != "0"))
}

/// Asks which of the pages in `asked` (address, answer) are in physical
/// memory and adds the bytes each stands for (kind, allocation, bytes) to its
/// kind, and those of the kinds the sizes below group to their allocation.
pub(crate) fn in_memory(
    asked: &mut Vec<[usize; 2]>,
    stands: &mut Vec<(usize, usize, u64)>,
    present: &mut [u64; 10],
    present_by_base: &mut HashMap<usize, u64>,
) {
    use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: our own process; `asked` holds that many entries of two
    // words each, as the call fills them in.
    let ok = unsafe {
        K32QueryWorkingSetEx(GetCurrentProcess(), asked.as_mut_ptr().cast(), (asked.len() * 16) as u32)
    } != 0;
    if ok {
        for (a, &(kind, base, bytes)) in asked.iter().zip(stands.iter()) {
            // Bit 0 of the answer: the page is in the process's memory.
            if a[1] & 1 != 0 {
                present[kind] += bytes;
                // Only the kinds the sizes below group, so their map stays
                // small.
                if kind == 5 || kind == 6 {
                    *present_by_base.entry(base).or_default() += bytes;
                }
            }
        }
    }
    asked.clear();
    stands.clear();
}

/// Logs what the process has committed by kind, from a walk of its address
/// space, and how much of each kind is in physical memory (one page in
/// sixteen is asked about). The kinds tell the title's own memory from
/// ours: the title's heaps and page views lie at console addresses (below
/// 1 TiB), everything the host allocates lies far above. Run 30, seen
/// from outside at 18.0 GB private: 4.6 GB the title's heaps, 2.6 GB in
/// 162 segments of the process heap, 2.7 GB in 707 allocations of 4 MiB
/// (windows of title memory), 0.46 GB the pipeline library's file; mapped
/// and so not private: 6.2 GB the title's page pool, 2.0 GB the driver's
/// shader cache file.
/// shortcut: the walk takes about 0.6 s on a thread of its own, and a
/// query of a region of gigabytes holds up other threads' memory calls
/// for its length (89 ms for the 6.2 GB pool), so it runs with every
/// sixth memory line only.
pub(crate) fn log_memory_map() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_FREE, MEM_IMAGE, MEM_MAPPED, MEMORY_BASIC_INFORMATION, PAGE_WRITECOMBINE,
        VirtualQuery,
    };
    const KINDS: [&str; 10] = [
        "the title's heaps (private, console addresses)",
        "views of the title's pages (mapped, console addresses)",
        "the title's page pool (mapped, 1 GB and more)",
        "process heap segments (private, 15.8 MB each)",
        "windows of title memory and other 4 MiB allocations",
        "write-combined (buffers shared with the card)",
        "other private allocations of 1 MB and more",
        "other private allocations under 1 MB",
        "files and other mappings at host addresses",
        "programs and libraries",
    ];
    /// Console addresses lie below this.
    const HOST: usize = 1 << 40;
    /// One page asked about stands for this much.
    const STEP: usize = 64 << 10;
    let started = std::time::Instant::now();
    // Allocation, start, bytes, committed, type, protection.
    type Region = (usize, usize, usize, bool, u32, u32);
    let mut regions: Vec<Region> = Vec::new();
    let mut at = 0usize;
    loop {
        // SAFETY: plain data filled in by the query.
        let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(at as *const _, &mut m, size_of_val(&m)) } == 0 {
            break;
        }
        if m.State != MEM_FREE {
            regions.push((
                m.AllocationBase as usize,
                m.BaseAddress as usize,
                m.RegionSize,
                m.State == MEM_COMMIT,
                m.Type,
                m.Protect,
            ));
        }
        let next = (m.BaseAddress as usize).saturating_add(m.RegionSize);
        if next <= at {
            break;
        }
        at = next;
    }
    // Each allocation's whole size, reserved parts included.
    let mut whole: HashMap<usize, usize> = HashMap::new();
    for r in &regions {
        *whole.entry(r.0).or_default() += r.2;
    }
    let kind = |r: &Region| -> usize {
        let size = whole.get(&r.0).copied().unwrap_or(0);
        let console = r.0 < HOST;
        if r.4 == MEM_IMAGE {
            9
        } else if r.4 == MEM_MAPPED {
            match (console, size >= 1 << 30) {
                (false, _) => 8,
                (true, true) => 2,
                (true, false) => 1,
            }
        } else if console {
            0
        } else if size == 0xfd_0000 {
            3
        } else if size == 4 << 20 {
            4
        } else if r.5 & PAGE_WRITECOMBINE != 0 {
            5
        } else if size >= 1 << 20 {
            6
        } else {
            7
        }
    };
    let mut committed = [0u64; 10];
    let mut present = [0u64; 10];
    let mut asked: Vec<[usize; 2]> = Vec::with_capacity(4096);
    let mut stands: Vec<(usize, usize, u64)> = Vec::with_capacity(4096);
    // What lies in the PC's memory, by allocation, for the kinds the sizes
    // below group.
    let mut present_by_base: HashMap<usize, u64> = HashMap::new();
    for r in regions.iter().filter(|r| r.3) {
        let k = kind(r);
        committed[k] += r.2 as u64;
        let mut offset = 0;
        while offset < r.2 {
            asked.push([r.1 + offset, 0]);
            stands.push((k, r.0, STEP.min(r.2 - offset) as u64));
            if asked.len() == 4096 {
                in_memory(&mut asked, &mut stands, &mut present, &mut present_by_base);
            }
            offset += STEP;
        }
    }
    if !asked.is_empty() {
        in_memory(&mut asked, &mut stands, &mut present, &mut present_by_base);
    }
    let text: Vec<String> = (0..KINDS.len())
        .filter(|&k| committed[k] > 0)
        .map(|k| format!("{} {} MB ({} MB in memory)", KINDS[k], committed[k] >> 20, present[k] >> 20))
        .collect();
    tracing::info!(
        "memory map ({} regions, {} ms): {}",
        regions.len(),
        started.elapsed().as_millis(),
        text.join("; ")
    );
    // The private allocations the kinds above leave as "other" (and the
    // write-combined ones), grouped by their size: the sizes name their
    // owners (the pipeline library's file to the byte, a snapshot buffer
    // of a title heap's size, the driver's blocks). Committed bytes by
    // allocation first, then allocations by (kind, whole size), each with
    // what of it is in the PC's memory: the driver's own `DEFAULT` blocks
    // (video memory the card holds, here `PAGE_WRITECOMBINE`) show 0 MB
    // there, the uploads and staging buffers that sit in RAM their own.
    let mut by_allocation: HashMap<usize, (usize, u64)> = HashMap::new();
    for r in regions.iter().filter(|r| r.3) {
        let k = kind(r);
        if k == 5 || k == 6 {
            by_allocation.entry(r.0).or_insert((k, 0)).1 += r.2 as u64;
        }
    }
    let (total, biggest) = format_biggest_groups(&by_allocation, &whole, &present_by_base, 20);
    tracing::info!(
        "memory map, other private allocations by size, the {} biggest groups of {total} \
         (committed, in memory): {}",
        biggest.len(),
        biggest.join("; ")
    );
    log_console_private(&regions, &whole);
}

/// Groups `by_allocation` by (kind, whole size), sums each group's committed
/// and in-memory bytes, and returns how many groups there are beside the
/// `limit` biggest, as the sizes line prints them: the biggest first, equal
/// sizes by kind and by size, so that the line does not move between runs.
pub(crate) fn format_biggest_groups(
    by_allocation: &HashMap<usize, (usize, u64)>,
    whole: &HashMap<usize, usize>,
    present_by_base: &HashMap<usize, u64>,
    limit: usize,
) -> (usize, Vec<String>) {
    let mut groups: HashMap<(usize, usize), Group> = HashMap::new();
    for (base, &(k, bytes)) in by_allocation {
        let group = groups.entry((k, whole.get(base).copied().unwrap_or(0))).or_default();
        group.count += 1;
        group.committed += bytes;
        group.present += present_by_base.get(base).copied().unwrap_or(0);
    }
    let mut groups: Vec<((usize, usize), Group)> = groups.into_iter().collect();
    groups.sort_by_key(|entry| (std::cmp::Reverse(entry.1.committed), entry.0.0, entry.0.1));
    let total = groups.len();
    let biggest: Vec<String> = groups
        .iter()
        .take(limit)
        .map(|entry| {
            let (k, size) = entry.0;
            let group = &entry.1;
            let n = group.count;
            let mb = group.committed >> 20;
            let present = group.present >> 20;
            let wc = if k == 5 { " write-combined" } else { "" };
            format!(
                "{n} of {:.2} MB{wc}: {mb} MB ({present} MB in memory)",
                size as f64 / (1 << 20) as f64
            )
        })
        .collect();
    (total, biggest)
}

/// Splits the title's heaps of [`log_memory_map`] (private memory at console
/// addresses) by who made them. The title's allocations from
/// `XMemVirtualAlloc` at an address of our choosing are write-watched, as are
/// the arenas of lists' uploads and of memory read by address; what is not
/// was made by someone else (the driver, a library, a call that went round
/// the runtime). With the card's buffers off this kind grew from 3 to 33 GB
/// in 20 minutes of play, about 265 MB a heavy frame, while the title asked
/// for no memory. Then the others by whole size
/// and protection, the biggest of them, and what came, grew and went since
/// the last map.
pub(crate) fn log_console_private(regions: &[(usize, usize, usize, bool, u32, u32)], whole: &HashMap<usize, usize>) {
    use windows_sys::Win32::System::Memory::{GetWriteWatch, MEM_PRIVATE};
    const HOST: usize = 1 << 40;
    let mb = |v: u64| v >> 20;
    // Committed bytes and the first committed region's protection, by allocation.
    let mut allocations: HashMap<usize, (u64, u32, usize)> = HashMap::new();
    for r in regions.iter().filter(|r| r.3 && r.0 < HOST && r.4 == MEM_PRIVATE) {
        allocations.entry(r.0).or_insert((0, r.5, r.1)).0 += r.2 as u64;
    }
    let watched = |at: usize| {
        let mut address = std::ptr::null_mut();
        let mut count = 1usize;
        let mut granularity = 0u32;
        // SAFETY: a read of one committed page's state, without a reset
        // (flags 0); fails on memory that is not write-watched.
        unsafe { GetWriteWatch(0, at as *const _, 4096, &mut address, &mut count, &mut granularity) == 0 }
    };
    let (mut ours, mut ours_bytes) = (0u64, 0u64);
    let mut others: HashMap<usize, (u64, u32, usize)> = HashMap::new();
    for (&base, &(bytes, protect, first)) in &allocations {
        if watched(first) {
            ours += 1;
            ours_bytes += bytes;
        } else {
            others.insert(base, (bytes, protect, whole.get(&base).copied().unwrap_or(0)));
        }
    }
    let group = |list: &mut dyn Iterator<Item = (usize, u32, u64)>, most: usize| -> (usize, usize, String) {
        let mut groups: HashMap<(usize, u32), (u64, u64)> = HashMap::new();
        for (size, protect, bytes) in list {
            let g = groups.entry((size, protect)).or_default();
            g.0 += 1;
            g.1 += bytes;
        }
        let n = groups.len();
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by_key(|g| std::cmp::Reverse(g.1.1));
        let text: Vec<String> = groups
            .iter()
            .take(most)
            .map(|&((size, protect), (n, bytes))| {
                format!("{n} of {:.2} MB protection {protect:#x}: {} MB", size as f64 / (1 << 20) as f64, mb(bytes))
            })
            .collect();
        (n, text.len(), text.join("; "))
    };
    let others_bytes: u64 = others.values().map(|o| o.0).sum();
    let (kinds, shown, by_size) = group(&mut others.values().map(|&(bytes, protect, size)| (size, protect, bytes)), 12);
    let mut biggest: Vec<(&usize, &(u64, u32, usize))> = others.iter().collect();
    biggest.sort_by_key(|(_, o)| std::cmp::Reverse(o.0));
    let biggest: Vec<String> = biggest
        .iter()
        .take(8)
        .map(|&(base, &(bytes, protect, size))| {
            format!("{:#x}: {} of {} MB, protection {protect:#x}", *base, mb(bytes), mb(size as u64))
        })
        .collect();
    tracing::info!(
        "memory map, the title's heaps by maker: write-watched (the title's allocations, our arenas) {ours} \
         allocations, {} MB; others {} allocations, {} MB, by size and protection, the {shown} biggest groups of \
         {kinds}: {by_size}; the biggest: {}",
        mb(ours_bytes),
        others.len(),
        mb(others_bytes),
        biggest.join("; ")
    );
    static BEFORE: Mutex<Option<HashMap<usize, (u64, u32, usize)>>> = Mutex::new(None);
    let mut before = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(was) = before.as_ref() {
        let came: Vec<(usize, u32, u64)> = others
            .iter()
            .filter(|(base, _)| !was.contains_key(base))
            .map(|(_, &(bytes, protect, size))| (size, protect, bytes))
            .collect();
        let came_bytes: u64 = came.iter().map(|c| c.2).sum();
        let (mut grew, mut grew_bytes) = (0u64, 0u64);
        for (base, o) in &others {
            if let Some(w) = was.get(base)
                && o.0 > w.0
            {
                grew += 1;
                grew_bytes += o.0 - w.0;
            }
        }
        let (mut went, mut went_bytes) = (0u64, 0u64);
        for (base, w) in was {
            if !others.contains_key(base) {
                went += 1;
                went_bytes += w.0;
            }
        }
        let (_, _, came_by_size) = group(&mut came.iter().copied(), 8);
        tracing::info!(
            "memory map, the title's heaps not write-watched since the last map: {} allocations came, {} MB \
             ({came_by_size}); {grew} grew by {} MB; {went} went, {} MB",
            came.len(),
            mb(came_bytes),
            mb(grew_bytes),
            mb(went_bytes)
        );
    }
    *before = Some(others);
}

/// How often the census is taken: `VICTORY_CENSUS_S` seconds, 60 by default
/// (it was every memory line, 5 s, on the presenting thread, and holding the
/// textures' lock for its whole walk it made at least 12 of 41 hitches a
/// minute in one play run on an 8 GB card); 0 never takes it.
pub(crate) fn census_period() -> Option<std::time::Duration> {
    static PERIOD: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *PERIOD.get_or_init(|| {
        let s = std::env::var("VICTORY_CENSUS_S").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(60);
        (s > 0).then(|| std::time::Duration::from_secs(s))
    })
}

/// `VICTORY_CENSUS_INLINE=1`: take the census on the thread that logs, with
/// the lock held for the whole walk, as before (with `VICTORY_CENSUS_S=5`
/// the old behaviour).
pub(crate) fn census_inline() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_CENSUS_INLINE").is_ok_and(|v| v == "1"))
}

pub(crate) fn take_census(inline: bool) -> Census {
    let start = std::time::Instant::now();
    let chunk = (!inline).then_some(CENSUS_CHUNK);
    let textures = crate::resource::census(chunk);
    let targets = crate::resource::targets_census(chunk);
    Census { textures, targets, at: std::time::Instant::now(), took_us: start.elapsed().as_micros() as u64, inline }
}

/// The census for this memory line: the last one taken; when the period has
/// passed, a new one, taken here (inline) or started on a thread of its own
/// for the next lines.
pub(crate) fn census_for_line() -> Option<Census> {
    static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let last = *CENSUS.lock().unwrap_or_else(|e| e.into_inner());
    let period = census_period()?;
    // Half a second of slack: memory lines come every 5 s, give or take.
    let due = last.is_none_or(|c| c.at.elapsed() + std::time::Duration::from_millis(500) >= period);
    if !due {
        return last;
    }
    if census_inline() {
        let c = take_census(true);
        *CENSUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
        return Some(c);
    }
    if !RUNNING.swap(true, Relaxed) {
        let walk = std::thread::Builder::new().name("victory-census".into()).spawn(|| {
            let c = take_census(false);
            *CENSUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
            RUNNING.store(false, Relaxed);
        });
        if walk.is_err() {
            RUNNING.store(false, Relaxed);
        }
    }
    last
}

/// Logs where the memory is: the process and the PC, then what this crate
/// holds by kind (alive now), then the host buffers made since the start.
pub(crate) fn log_memory() {
    use std::sync::atomic::Ordering::Relaxed;
    crate::memprobe::start();
    let (working, private) = process_memory();
    let (free, left) = system_memory();
    let copies = crate::shadow::memory();
    let staged = crate::texture::memory();
    let textures = [0, 1].map(|i| crate::resource::HOST_TEXTURES[i].load(Relaxed));
    let made: Vec<u64> = crate::host::MADE.iter().map(|m| m.load(Relaxed)).collect();
    let windows = crate::shadow::windows();
    let stagings = crate::texture::let_go();
    let taken = census_for_line();
    let census = taken.map_or([0; 10], |c| c.textures);
    let kinds: Vec<u64> = crate::resource::KINDS.iter().map(|k| k.load(Relaxed)).collect();
    let card = crate::host::host()
        .and_then(|h| h.video_memory())
        .unwrap_or_default();
    // Everything the system says of the two memory groups, beside the
    // budget and use the lines below print.
    if let Some(h) = crate::host::host() {
        h.log_video_memory("with the memory line");
    }
    // What else holds memory: the map, on a thread of its own, with every
    // sixth line; and what the shader table and the pipeline library keep.
    static LINES: AtomicU64 = AtomicU64::new(0);
    static WALKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if memory_map() && LINES.fetch_add(1, Relaxed) % 6 == 5 && !WALKING.swap(true, Relaxed) {
        let walk = std::thread::Builder::new().name("victory-memory-map".into()).spawn(|| {
            log_memory_map();
            WALKING.store(false, Relaxed);
        });
        if walk.is_err() {
            WALKING.store(false, Relaxed);
        }
    }
    let kept = crate::pipeline::kept();
    tracing::info!(
        "memory kept beside the lines below: {} shader containers {:.0} MB, {} translations \
         {:.0} MB; the pipeline library's file {:.0} MB (its last save wrote {:.0} MB)",
        kept[0],
        mb(kept[1]),
        kept[2],
        mb(kept[3]),
        mb(kept[4]),
        mb(kept[5]),
    );
    tracing::info!(
        "memory of textures: {} title textures have no host copy yet ({:.0} MB of title memory); \
         host copies the host renders to or writes: {} alive {:.0} MB; host copies the title \
         fills: {} alive {:.0} MB ({} of them placed), {} let go {:.0} MB and {} made again \
         {:.0} MB since the start; {} host copies made in all; passes that made none for lack of \
         room: {}; the card: {:.0} MB in use of a budget of {:.0} MB, {:.0} MB of the PC's memory \
         shared with it in use",
        census[2],
        mb(census[3]),
        census[0],
        mb(census[1]),
        census[4],
        mb(census[5]),
        census[6],
        kinds[2],
        mb(kinds[3]),
        kinds[4],
        mb(kinds[5]),
        kinds[6],
        crate::draw::HEAP_TEXTURES_FULL.load(Relaxed),
        mb(card[1]),
        mb(card[0]),
        mb(card[3]),
    );
    {
        let out = crate::resource::STREAMED_OUT.each_ref().map(|n| n.load(Relaxed));
        let gone = crate::descriptor::host::GONE_NEUTRAL.each_ref().map(|n| n.load(Relaxed));
        tracing::info!(
            "memory of streamed-out textures: host copies of placed textures the title fills whose memory is not mapped \
             now {:.0} MB, of them {:.0} MB still shown by a slot (estimates from every 16th); since the start the sweep \
             let go {} such copies first ({:.0} MB; VICTORY_SWEEP_UNMAPPED=0: not); slots given up as streamed out {} \
             shown the neutral texture, {} of them put first in the queue when their memory came back \
             (VICTORY_GONE_NEUTRAL=0: null, as before)",
            mb(census[8]),
            mb(census[9]),
            out[0],
            mb(out[1]),
            gone[0],
            gone[1],
        );
        let stood = crate::descriptor::host::NEUTRAL_KINDS.each_ref().map(|n| n.load(Relaxed));
        tracing::info!(
            "texture slots shown a gray stand-in since the start, by kind: 2D {} 1D {} 3D {} cube {} \
             (VICTORY_NEUTRAL_ALL_KINDS=0: 1D, 3D and cubes a null view, as before)",
            stood[0],
            stood[1],
            stood[2],
            stood[3],
        );
        tracing::info!(
            "texture memory kept: soft budget {} (VICTORY_TEXTURE_SOFT_MB), sweeps past it {}; empty texture blocks kept now at most {} (VICTORY_SPARE_BLOCKS)",
            crate::resource::soft_budget().map_or("off".to_owned(), |b| format!("{} MB", b >> 20)),
            crate::resource::SOFT_SWEEPS.load(Relaxed),
            crate::pool::spares_now(),
        );
        let h = crate::resource::unmapped_holders();
        tracing::info!(
            "what holds host copies of placed textures whose memory is not mapped now (every 4th): all {} {:.0} MB; \
             a list not reset {} {:.0} MB; another reference (slot, transition, twin) {} {:.0} MB; never asked for {} \
             {:.0} MB; asked for within 5 s {} {:.0} MB; within 5-30 s {} {:.0} MB; written by the host {} {:.0} MB; \
             held by nothing, idle 30 s+ {} {:.0} MB",
            h[0],
            mb(h[1]),
            h[2],
            mb(h[3]),
            h[4],
            mb(h[5]),
            h[6],
            mb(h[7]),
            h[8],
            mb(h[9]),
            h[10],
            mb(h[11]),
            h[12],
            mb(h[13]),
            h[14],
            mb(h[15]),
        );
        let s = crate::resource::SWEEP_LIMITED.each_ref().map(|n| n.load(Relaxed));
        tracing::info!(
            "sweeps with a limit since the start (card over its line): {}, asked to let go {:.0} MB, let go {:.0} MB, \
             {} old enough copies looked at",
            s[0],
            mb(s[1]),
            mb(s[2]),
            s[3],
        );
    }
    {
        let [textures, staging] = crate::pool::memory();
        tracing::info!("memory in blocks (VICTORY_TEXTURE_POOL=0 turns them off): {textures} MB of textures, {staging} MB of their staging buffers");
        let [q0, q1, q2, q3] = crate::pool::texture_fullness();
        tracing::info!(
            "texture blocks by how full they are (VICTORY_POOL_FULLEST=0: pieces from the first block with room): \
             under 25 % {q0}, 25-50 % {q1}, 50-75 % {q2}, 75 % and more {q3}"
        );
    {
        let [copies, bytes] = crate::resource::host_pressure_reclaimed();
        let [blocks, block_bytes] = crate::pool::let_go();
        tracing::info!(
            "host memory reclamation since the start: {copies} unmapped texture copies let go under host pressure ({:.0} MB); {blocks} empty pool blocks let go to Windows ({:.0} MB)",
            mb(bytes),
            mb(block_bytes)
        );
    }
    }
    match taken {
        Some(c) => tracing::info!(
            "memory census (title textures, for the two lines that follow and 'memory, more'): taken {:.0} s ago in \
             {:.1} ms, {} (VICTORY_CENSUS_S={} sets the period, VICTORY_CENSUS_INLINE=1 takes it on this thread)",
            c.at.elapsed().as_secs_f64(),
            c.took_us as f64 / 1e3,
            if c.inline { "on the presenting thread" } else { "on a thread of its own, in chunks" },
            census_period().map_or(0, |p| p.as_secs()),
        ),
        None => tracing::info!(
            "memory census (title textures): none yet, the counts that follow are 0 (VICTORY_CENSUS_S={}; 0 = never)",
            census_period().map_or(0, |p| p.as_secs()),
        ),
    }
    let targets = taken.map_or([0; 16], |c| c.targets);
    let [targets_made, targets_released] = crate::resource::TARGET_TEXTURES.each_ref().map(|n| n.load(Relaxed));
    tracing::info!(
        "host copies the sweep never lets go: {} the host renders to or writes {:.0} MB ({} of them placed {:.0} MB);          of them {} have title memory that is not mapped now {:.0} MB, {} were not used for 30 s and are held by no          list and no slot {:.0} MB, {} are both {:.0} MB; and {} copies of textures the title fills that the host          copied into {:.0} MB. Of the first, {} whose title memory has a newer target now {:.0} MB and {} whose title          memory is not mapped now, placed or not, {:.0} MB; title textures the host renders to or writes since the          start: {targets_made} made, {targets_released} released",
        targets[0],
        mb(targets[1]),
        targets[10],
        mb(targets[11]),
        targets[2],
        mb(targets[3]),
        targets[4],
        mb(targets[5]),
        targets[6],
        mb(targets[7]),
        targets[8],
        mb(targets[9]),
        targets[12],
        mb(targets[13]),
        targets[14],
        mb(targets[15]),
    );
    let w = crate::shadow::windows_by_use();
    tracing::info!(
        "windows outside buffers by use (idle: no draw for 10 s, no list or slot): on the card {} in use {:.0} MB, {} idle {:.0} MB; in the PC's memory {} in use {:.0} MB, {} idle {:.0} MB; turned away from the card since the start {} {:.0} MB (VICTORY_CARD_WINDOWS_IDLE_MS lets idle ones on the card go sooner)",
        w[0],
        mb(w[1]),
        w[2],
        mb(w[3]),
        w[4],
        mb(w[5]),
        w[6],
        mb(w[7]),
        w[8],
        mb(w[9])
    );
    tracing::info!(
        "memory let go since the start: {} windows outside buffers {:.0} MB, {} staging buffers \
         {:.0} MB; of the windows alive, {:.0} MB lie between the lowest and highest address \
         asked for in each",
        windows[0],
        mb(windows[1]),
        stagings[0],
        mb(stagings[1]),
        mb(windows[2]),
    );
    tracing::info!(
        "memory: {:.0} MB private ({:.0} MB of it in memory; the PC has {:.0} MB free and {:.0} MB \
         left to commit); host copies of title memory: {} alive {:.0} MB, of them {} windows \
         outside buffers {:.0} MB; snapshot buffers kept: {} reserving {:.0} MB; staging of \
         textures: {} alive {:.0} MB, {} kept by their texture; host textures: {} alive {:.0} MB, \
         {} placed in title memory; made so far: {} upload buffers {:.0} MB, {} shared buffers \
         {:.0} MB, {} card buffers {:.0} MB",
        mb(private),
        mb(working),
        mb(free),
        mb(left),
        copies[0],
        mb(copies[1]),
        copies[2],
        mb(copies[3]),
        copies[4],
        mb(copies[5]),
        staged[0],
        mb(staged[1]),
        staged[2],
        textures[0],
        mb(textures[1]),
        crate::resource::placed_textures(),
        made[0],
        mb(made[1]),
        made[2],
        mb(made[3]),
        made[4],
        mb(made[5]),
    );
    tracing::info!(
        "memory, placed textures: {} of them were asked for again with other filler words in their description          (one resource and host copy each since the filler left the key; VICTORY_PLACED_FILLER=1 keeps it)",
        crate::resource::placed_filler_twins()
    );
    // What the line above leaves open: what is alive of the buffers "made
    // so far", what the windows hold and what holds them, and what our own
    // code has allocated.
    let alive: Vec<u64> = crate::host::ALIVE.iter().map(|a| a.load(Relaxed)).collect();
    let window = crate::shadow::window_use();
    let views = crate::descriptor::views_kept();
    let own: Vec<u64> = (0..8).map(owned).collect();
    tracing::info!(
        "memory, what holds it: {} host lists alive; their scratch memory: {} chunks {:.0} MB, of          them {} chunks {:.0} MB spare ({} taken from the spare ones so far); their other upload          buffers: {} alive {:.0} MB; windows outside buffers (grid {} KiB): {:.0} MB of their          pages ever copied, {} shown by descriptor slots {:.0} MB, {} held by lists or the pass          over the heap {:.0} MB, {} asked for without a length {:.0} MB; buffer views of the heap          whose slot showed another copy than the one brought up to date: {}; distinct views          kept: {} ({} free) {:.0} MB; our own allocations: {:.0} MB in {} blocks (under 4 KiB          {:.0} MB in {}, to 64 KiB {:.0} MB in {}, to 1 MiB {:.0} MB in {}, larger {:.0} MB in {})",
        alive[0],
        alive[1],
        mb(alive[2]),
        alive[3],
        mb(alive[4]),
        alive[5],
        alive[6],
        mb(alive[7]),
        window[7] >> 10,
        mb(window[0]),
        window[1],
        mb(window[2]),
        window[3],
        mb(window[4]),
        window[5],
        mb(window[6]),
        crate::draw::HEAP_VIEWS_ELSEWHERE.load(Relaxed),
        views[0],
        views[1],
        mb(views[2]),
        mb(own[..4].iter().sum()),
        own[4..].iter().sum::<u64>(),
        mb(own[0]),
        own[4],
        mb(own[1]),
        own[5],
        mb(own[2]),
        own[6],
        mb(own[3]),
        own[7],
    );
    // Round 2: what the view table still holds and what goes around it,
    // what host lists cost, the card's share that is the layer's own or
    // the title's no more, and which big blocks are ours.
    let lists: Vec<u64> = crate::host::LISTS.iter().map(|l| l.load(Relaxed)).collect();
    tracing::info!(
        "memory, more: views named whole in their records since the start: {} constant buffer \
         views, {} views of placed memory; of the view table's entries {} are constant buffer \
         views and {} views of placed memory; shapes of placed views kept: {}; host lists: {} \
         made by the host, {} preludes made for them ({} alive), private bytes grew {:.0} MB while \
         lists were made; twins of depth textures: {:.0} MB; host copies of \
         placed textures whose title memory is not mapped any more (estimate): {:.0} MB, of \
         them still shown by a descriptor slot {:.0} MB; the pipeline library's mapped file \
         let go from memory so far: {:.0} MB; our own blocks of 32 MB and more, in MB: {}",
        views[6],
        views[7],
        views[3],
        views[4],
        views[5],
        lists[0],
        lists[1],
        crate::host::PRELUDES_ALIVE.load(Relaxed),
        lists[2] as i64 as f64 / (1 << 20) as f64,
        mb(census[7]),
        mb(census[8]),
        mb(census[9]),
        mb(kept[6]),
        big_blocks(),
    );
    // Round 3: whether windows hold the same memory more than once (they
    // can, once they are cut finer than 4 MiB), and how many host lists
    // the title made and never used.
    tracing::info!(
        "memory, windows: the {:.0} MB of windows lie over {:.0} MB of title memory (the rest is \
         memory that is in more than one window, and is copied once for each); host lists never \
         reset since they were made: {}; windows grown (VICTORY_WINDOW_GROW): {} since the start, \
         {} taken over and still held {:.0} MB, {} slots of the heap and {} of draws' tables moved \
         to the longer one",
        mb(copies[3]),
        mb(crate::shadow::window_cover()),
        lists[3],
        crate::shadow::GROWN[0].load(Relaxed),
        crate::shadow::taken_over_held().0,
        mb(crate::shadow::taken_over_held().1),
        crate::shadow::GROWN[1].load(Relaxed),
        crate::shadow::GROWN[2].load(Relaxed),
    );
    if crate::shadow::grow() {
        log_heap_elsewhere();
    }
}
