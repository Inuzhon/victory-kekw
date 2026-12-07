use super::*;

impl Meter {
pub(super) fn new() -> Self {
    let now = std::time::Instant::now();
    let drawn = crate::draw::drawn();
    Meter {
        frame_log: frame_log::FrameLog::open(now, drawn),
        since: now,
        frames: 0,
        #[cfg(feature = "diagnostics")]
        copy_stats_frames: 0,
        #[cfg(feature = "diagnostics")]
        each: FrameTimes::default(),
        drawn: crate::draw::drawn(),
        logged: now,
        table_slot_frames: 0,
        last: now,
        seen_present: false,
        trace_cursor: victory_trace::FrameCursor::default(),
        window: 0,
        budget: pacing::Window::default(),
        samples: std::env::var_os("VICTORY_FRAME_SAMPLES").filter(|v| v == "1").map(|_| Vec::new()),
        intervals: Vec::with_capacity(512),
        caption: None,
    }
}

pub(super) fn report_budget(&mut self) {
    let w = std::mem::take(&mut self.budget);
    if w.attempts == 0 { return; }
    self.window += 1;
    let window = self.window;
    tracing::info!("present budget: window={window} intervals={} elapsed_ns={} over_60hz={} over_30hz={} attempts={} refused_attempts={} retried={} accepted={} status={} failed={}",
        w.intervals, w.elapsed_ns, w.over_60hz, w.over_30hz, w.attempts, w.refused_attempts,
        w.retried, w.accepted, w.status, w.failed);
    if let Some(samples) = &mut self.samples {
        tracing::info!("present intervals ns: window={window} {samples:?}");
        samples.clear();
    }
}

/// Counts a presented frame.
pub(super) fn frame(&mut self, hwnd: HWND, first: i32, retry: Option<i32>, output: (u32, u32), panel: &mut panel::Panel) {
    crate::pipeline::presented();
    #[cfg(feature = "diagnostics")]
    tracing::debug!(target: "victory_gpu::frame", token = crate::frame::current(), "present");
    #[cfg(feature = "diagnostics")]
    crate::copystat::presented();
    // Launch time as the player sees it: from the process's creation,
    // which is before anything of ours runs.
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user, mut now) = (zero, zero, zero, zero, zero);
        // SAFETY: our own process and valid out pointers.
        let ok = unsafe {
            GetSystemTimeAsFileTime(&mut now);
            GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user)
        } != 0;
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        if ok {
            let ms = ticks(now).saturating_sub(ticks(created)) / 10_000;
            tracing::info!(ms, "first frame presented");
        }
    });
    self.frames += 1;
    crate::cardmeter::collect();
    self.table_slot_frames += 1;
    #[cfg(feature = "diagnostics")]
    {
        self.copy_stats_frames += 1;
    }
    let now = std::time::Instant::now();
    if let Some(log) = &mut self.frame_log
        && let Err(error) = log.present(now, crate::draw::drawn())
    {
        tracing::warn!(%error, "stopped writing frame CSV");
        self.frame_log = None;
    }
    let elapsed_frame = now - self.last;
    let interval = self.seen_present.then_some(elapsed_frame);
    if retry.unwrap_or(first) >= 0 {
        victory_trace::tracy::start_after_present();
        #[cfg(feature = "tracy")]
        victory_trace::tracy::streaming::sample(crate::draw::drawn(), crate::texture::ahead::in_flight());
        victory_trace::tracy::frame_mark();
        if let Some(dt) = interval {
            victory_trace::tracy_plot!("Frame interval (ms)", dt.as_secs_f64() * 1000.0);
        }
        victory_trace::tracy_plot!("Pending pipelines", crate::pipeline::making());
    }
    if let Some(trace) = crate::run_trace::recorder() {
        let (cache_hits, cache_misses) = crate::shader_cache::counts();
        let work = victory_trace::Work {
            draws: crate::draw::drawn(), dispatches: crate::draw::dispatched(),
            dropped_commands: crate::draw::dropped_all(), cache_hits, cache_misses,
            submit_work_us: worked(), ..Default::default()
        };
        let present = victory_trace::Present {
            pending_pipelines: crate::pipeline::making(), first_hresult: first, retry_hresult: retry,
        };
        self.trace_cursor.present(trace, now, interval, crate::frame::current(), work, present);
    }
    self.seen_present = true;
    self.budget.observe(interval, first, retry);
    if let Some(dt) = interval {
        if let Some(samples) = &mut self.samples {
            samples.push(dt.as_nanos());
        }
        self.intervals.push(dt.as_secs_f32() * 1000.0);
    }
    crate::hot::presented(elapsed_frame.as_secs_f32() * 1000.0);
    self.last = now;
    let elapsed = self.since.elapsed();
    if elapsed < std::time::Duration::from_secs(1) {
        return;
    }
    crate::run_trace::tracy_memory();
    #[cfg(feature = "diagnostics")]
    self.each.add(&self.intervals);
    let tail_ms = frame_times_line(&mut self.intervals);
    {
        // The placement ledger, every 5 seconds (see docs/memory-separation.md).
        static LAST_PLACEMENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = crate::host::now_ms();
        if LAST_PLACEMENT.try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
            (now.saturating_sub(last) >= 5_000).then_some(now)
        }).is_ok() {
            crate::residency::placement_line(host().and_then(Host::video_memory_groups));
        }
    }

    self.report_budget();
    static TRACE_MEMORY: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("VICTORY_MEMORY_TRACE").is_some_and(|v| v == "1")
    });
    if *TRACE_MEMORY {
        let (resident, committed) = panel::process_memory();
        tracing::info!(
            process_resident_mib = resident >> 20,
            process_commit_mib = committed >> 20,
            physical_free_mib = crate::residency::physical_free() >> 20,
            "frame memory sample"
        );
        if let Some(host) = host() {
            host.log_video_memory("with the frame memory sample");
        }
    }
    let drawn = crate::draw::drawn();
    let frames = f64::from(self.frames);
    let fps = frames / elapsed.as_secs_f64();
    let ms = elapsed.as_secs_f64() * 1000.0 / frames;
    METER_FPS_TENTHS.store((fps * 10.0).round() as u32, Ordering::Relaxed);
    let draws = (drawn - self.drawn) as f64 / frames;
    (self.since, self.frames, self.drawn) = (std::time::Instant::now(), 0, drawn);
    // Of a frame, ms preparing submissions and ms waiting for the GPU.
    let [cpu, gpu] = [0, 1].map(|i| {
        SUBMISSION_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames
    });
    let [copy_ms, copy_mb, texture_ms, texture_mb] = [0, 1, 2, 3].map(|i| {
        let scale = if i % 2 == 0 { 1e3 } else { 1e6 };
        PREPARING[i].swap(0, Ordering::Relaxed) as f64 / scale / frames
    });
    let [back_ms, back_mb] = [0, 1].map(|i| {
        COPY_BACK[i].swap(0, Ordering::Relaxed) as f64 / [1e3, 1e6][i] / frames
    });
    let dropped = crate::draw::take_dropped() as f64 / frames;
    let indirect = crate::list::take_indirect() as f64 / frames;
    let left_out = crate::pipeline::take_left_out() as f64 / frames;
    let mesh_largest = MESH_GROUPS[0].swap(0, Ordering::Relaxed);
    let mesh_groups = MESH_GROUPS[1].swap(0, Ordering::Relaxed) as f64 / frames;
    let refused = BUDGET_NOTES[0].swap(0, Ordering::Relaxed) as f64 / frames;
    let biggest = BUDGET_NOTES[1].swap(0, Ordering::Relaxed);
    tracing::info!(
        "indirect mesh dispatches: the largest group count asked for {mesh_largest} (run: at most 65535), {mesh_groups:.0} groups asked per frame; {refused:.2} indirect records a frame ran empty for want of their list's budget (2^27), the largest cost of one {biggest} (0: under 2^22)"
    );
    crate::indirect::merge::line(frames);
    crate::launch::line(frames);
    upq::line(frames);
    crate::shadow::exact_line(frames);
    crate::shadow::class_line(frames);
    crate::descriptor::sync_line(frames);
    late_line(frames);
    crate::queue::behind_line(frames);
    crate::streamline::line(frames);
    crate::resource::slot_evict_line();
    let [gpu_ms, wait_ms] = card_clock_line(frames, ms);
    panel.refresh(panel::FrameStats { fps, ms, tail_ms, gpu_ms, wait_ms, draws, dropped, texture_ms }, output);
    crate::cardmeter::line(frames);
    two_queues::line(frames);
    #[cfg(feature = "diagnostics")]
    spans::line(frames);
    crate::shadow::back_line(frames);
    submit_split_line(frames);
    fresh_open_line(frames);
    crate::mesh_rest::line(frames);
    crate::heap_marks::line(frames);
    #[cfg(feature = "diagnostics")]
    split_line(frames);
    {
        let [passes, pieces, compares] = [0, 1, 2].map(|i| CARD_PASSES[i].swap(0, Ordering::Relaxed) as f64 / frames);
        let wc_left = crate::shadow::WC_LEFT.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames;
        let gpu_ro_left = crate::shadow::GPU_RO_LEFT.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames;
        if passes + compares + wc_left + gpu_ro_left > 0.0 {
            tracing::info!(
                "our passes over copies in the card's memory per frame: {passes:.0} hash passes over {pieces:.0} pieces after \
                 ranges were sent up (VICTORY_CARD_REHASH_RUNS=1 joins them: now {}), {compares:.0} compare passes; \
                 {wc_left:.1} MB declared written in write-combined memory left on the card (VICTORY_WC_NO_BACK); \
                 {gpu_ro_left:.1} MB declared written in GPU-read-only memory clipped (VICTORY_GPU_RO_SKIP)",
                if rehash_runs() { "on" } else { "off" }
            );
        }
    }
    {
        let [own, asking, still, all] =
            [0, 1, 2, 3].map(|i| crate::texture::REFRESH_WAITS[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
        if all >= 1.0 {
            tracing::info!(
                "texture refreshes per frame, all threads: {all:.1} ms, of them {own:.1} ms waiting for a texture another thread \
                 is refreshing, {asking:.1} ms asking the write watch and the guards, {still:.1} ms waiting for title memory to \
                 hold still (the runtime remapping it); the rest is reading, hashing and detiling"
            );
        }
        let [cpu_us, cpu_bytes, cpu_textures] =
            [0, 1, 2].map(|i| crate::texture::DETILED[i].swap(0, Ordering::Relaxed) as f64 / frames);
        let [card_textures, card_dispatches, card_bytes, card_us, card_made, card_refused] =
            std::array::from_fn::<f64, 6, _>(|i| crate::gpudetile::STATS[i].swap(0, Ordering::Relaxed) as f64 / frames);
        let modes: Vec<String> = crate::texture::BY_MODE
            .iter()
            .enumerate()
            .filter_map(|(mode, bytes)| {
                let mb = bytes.swap(0, Ordering::Relaxed) as f64 / frames / 1e6;
                (mb >= 0.05).then(|| format!("{} {mb:.1}", victory_formats::texture::Swizzle(mode as u32).name()))
            })
            .collect();
        if cpu_bytes + card_bytes > 0.0 {
            tracing::info!(
                "texture detiling per frame: on the PC {:.2} ms for {:.1} MB ({cpu_textures:.1} textures); on the card \
                 (VICTORY_GPU_DETILE={}) {card_textures:.1} textures in {card_dispatches:.0} dispatches, the PC copying \
                 {:.1} MB as laid out in {:.2} ms, {card_made:.1} stagings made for the card, {card_refused:.1} refused; \
                 MB by swizzle mode: {}",
                cpu_us / 1e3,
                cpu_bytes / 1e6,
                std::env::var("VICTORY_GPU_DETILE").unwrap_or_else(|_| "0".into()),
                card_bytes / 1e6,
                card_us / 1e3,
                modes.join(", ")
            );
        }
        let [through, left, filled, short] =
            [0, 1, 2, 3].map(|i| crate::texture::UNLOCKED[i].swap(0, Ordering::Relaxed) as f64 / frames);
        if through + left + filled > 0.0 {
            tracing::info!(
                "texture refreshes that did not wait for title memory to hold still, per frame (VICTORY_TEXTURE_NO_WAIT=1): \
                 {through:.1} read through the kernel, {left:.1} left for the next refresh (a page was not there), \
                 {filled:.1} first fillings from the pages there (VICTORY_TEXTURE_FILL=0: left empty), {short:.1} of them \
                 with less than was mapped (looked at again)"
            );
        }
        let [read, waited] =
            [0, 1].map(|i| crate::texture::EXACT_UNLOCKED[i].swap(0, Ordering::Relaxed) as f64 / frames);
        if read + waited > 0.0 {
            tracing::info!(
                "exact texture refreshes (uploads before a bake) that found title memory being remapped, per frame: \
                 {read:.1} read whole through the kernel without waiting, {waited:.1} waited (a page was not there) \
                 (VICTORY_EXACT_NO_WAIT=0: all wait)"
            );
        }
    }
    {
        let [copies, joined] = [0, 1].map(|i| COPIES_JOINED[i].swap(0, Ordering::Relaxed) as f64 / frames);
        if copies > 0.0 {
            tracing::info!(
                "title buffer copies recorded per frame: {copies:.0}, of them {joined:.0} continue the one before \
                 (VICTORY_JOIN_COPIES=1 makes those one copy with it: now {})",
                if join_copies() { "on" } else { "off" }
            );
        }
    }
    // Passes over the heap's buffer views for shaders that pick them by index.
    let picked = crate::draw::HEAP_BUFFER_PASSES.swap(0, Ordering::Relaxed) as f64 / frames;
    let picked_ms =
        crate::draw::HEAP_BUFFER_MICROS.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames;
    // Copies between depth textures and their colour twins, each way.
    let [twin_to_depth, twin_to_colour] =
        [2, 3].map(|i| crate::resource::TWINS[i].swap(0, Ordering::Relaxed) as f64 / frames);
    // Depth planes drawn from their twins.
    let planes = crate::resource::PLANES[0].swap(0, Ordering::Relaxed) as f64 / frames;
    // Copies in the card's memory (`crate::shadow::cards`).
    let card = crate::shadow::card_stats();
    #[cfg(feature = "diagnostics")]
    let slow = crate::watch::slow_asks();
    // Over the same frames as the counts above.
    #[cfg(feature = "diagnostics")]
    let drops = crate::pipeline::take_drops();
    if self.logged.elapsed() >= std::time::Duration::from_secs(5) {
        self.logged = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        self.each.line();
        crate::procmem::line();
        crate::hwrt::report_line(frames);
        let table_slot_drops = crate::draw::take_table_slot_drops();
        let table_slot_frames = std::mem::take(&mut self.table_slot_frames);
        let table_slot_drops_per_frame = table_slot_drops as f64 / table_slot_frames as f64;
        tracing::info!(
            "placed texture views: {} writes of another view of the texture a slot showed (it kept the old view until the new was made)",
            crate::descriptor::host::KEPT_VIEWS.load(Ordering::Relaxed)
        );
        crate::tiles::status();
        {
            let [queued, due, away, partly, oldest, again] =
                [0, 1, 2, 3, 4, 5].map(|i| crate::draw::HEAP_TEXTURES_QUEUE[i].load(Ordering::Relaxed));
            let [same, parts, tails] =
                [0, 1, 2].map(|i| crate::draw::HEAP_TEXTURES_PARTLY[i].load(Ordering::Relaxed));
            tracing::info!(
                "textures picked by index, the queue: {queued} slots, {due} of them due (the oldest not uploaded yet written \
                 {oldest} frames ago), {away} waiting for their memory, {partly} uploaded in part, {again} uploaded whole and \
                 waiting to be looked at again; since the start: {} slots found uploaded already by \
                 the draws that read them through tables, {} writes of tables' slots (due some frames later), {} slots taken out \
                 as read through a table, {parts} uploads of textures not all mapped ({tails} of them without their first page), \
                 {same} looks that found no more mapped; {} slots made stale by a newer view of other memory there, \
                 {} ranges of memory mapped, unmapped or written under texture views ({} evicted from history), {} slots made due by them, \
                 {} made slots found unmapped and made null",
                crate::draw::HEAP_TEXTURES_TABLED.load(Ordering::Relaxed),
                crate::descriptor::host::TABLED_WRITES[0].load(Ordering::Relaxed),
                crate::descriptor::host::TABLED_WRITES[1].load(Ordering::Relaxed),
                crate::descriptor::host::STALE[0].load(Ordering::Relaxed),
                crate::descriptor::host::STALE[1].load(Ordering::Relaxed),
                crate::descriptor::host::STALE[2].load(Ordering::Relaxed),
                crate::descriptor::host::STALE[3].load(Ordering::Relaxed),
                crate::descriptor::host::STALE[4].load(Ordering::Relaxed)
            );
            let video = host().and_then(|h| h.video_memory());
            crate::shadow::log_heap_feed();
            static MEMORY_LOG: OnceLock<bool> = OnceLock::new();
            if *MEMORY_LOG.get_or_init(|| std::env::var_os("VICTORY_GPU_MEMORY_LOG").is_some_and(|v| v == "1"))
                && let Some([budget, local, _, shared]) = video
            {
                let [empty_textures, empty_staging] = crate::pool::empty_pool_bytes();
                tracing::info!(
                    local_mib = local >> 20,
                    target_mib = budget >> 20,
                    shared_mib = shared >> 20,
                    texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                    empty_texture_pool_mib = empty_textures >> 20,
                    empty_staging_pool_mib = empty_staging >> 20,
                    "GPU memory"
                );
                crate::shadow::log_take_blocks();
                crate::shadow::log_tiled_memory();
            }
            // What the queue's room test (`crate::resource::room`) weighs.
            if let Some([budget, used, blocks, buffers, targets, line, effective, filled]) =
                crate::resource::room_terms(video)
            {
                let weighed = used.saturating_sub(blocks) + buffers + targets;
                tracing::info!(
                    "the texture queue's room: {used} MB in use - {blocks} MB free in texture blocks + {buffers} MB kept for \
                     card copies of title buffers + {targets} MB kept for render targets = {weighed} MB against a line of \
                     {line} MB ({:.1} % of a budget of {budget} MB; {effective} MB after face headroom, {filled} MB in texture \
                     copies): {}",
                    line as f64 * 100.0 / budget.max(1) as f64,
                    if weighed < effective { "room" } else { "no room, new textures wait" }
                );
                {
                    let s = crate::resource::SMALL_COUNTS.each_ref().map(|n| n.load(Ordering::Relaxed));
                    let w = crate::resource::SMALL_WHY.each_ref().map(|n| n.load(Ordering::Relaxed));
                    let v = crate::resource::SMALL_NO_VIEW.each_ref().map(|n| n.load(Ordering::Relaxed));
                    if s[0] > 0 || w.iter().any(|&n| n > 0) {
                        tracing::info!(
                            "textures made from their small levels for want of room (VICTORY_SMALL_WHEN_FULL), since the \
                             start: {}, grown to their levels since {}, gone before they grew {}; waiting to grow now {}; \
                             not made small: switch off {}, not filled by the title {}, not placed {}, an alias {}, refused \
                             {}, no smaller level {}, the pass's count reached {}, the card past 97 % {}, no texture view {} \
                             (none {}, of a buffer {}, unordered {}, other {}); shown from the host copy they had {}; made \
                             whole, small whole {}",
                            s[0],
                            s[1],
                            s[2],
                            crate::resource::small_waiting(),
                            w[0],
                            w[1],
                            w[2],
                            w[3],
                            w[5],
                            w[6],
                            w[7],
                            w[8],
                            w[9],
                            v[0],
                            v[1],
                            v[2],
                            v[3],
                            w[4],
                            crate::resource::SMALL_COUNTS_WHOLE.load(Ordering::Relaxed)
                        );
                    }
                }
            }
            let first_full = crate::draw::HEAP_TEXTURES_FIRST_FULL.swap(0, Ordering::Relaxed);
            let [allow, explicit, no_memory, allowance_off, filled, whole] =
                crate::resource::first_upload_reasons();
            tracing::info!(
                "first host textures admitted just over the room line in the last 5 seconds: {first_full}; \
                 first-upload room decisions: {allow} allowed, {explicit} refused by an explicit byte limit, {no_memory} without memory info, \
                 {allowance_off} with the allowance off, {filled} at the texture-copy ceiling, {whole} at the whole-card budget"
            );
            let [looks, mapped, same, staged, all, made, views] =
                [0, 1, 2, 3, 4, 5, 6].map(|i| crate::draw::HEAP_TEXTURE_NANOS[i].swap(0, Ordering::Relaxed) / 1_000_000);
            let rest = all.saturating_sub(looks + mapped + same + staged + made + views);
            let parts = crate::draw::HEAP_TEXTURE_REST.each_ref().map(|n| n.swap(0, Ordering::Relaxed) / 1_000_000);
            let waits = crate::descriptor::LOCK_WAITS.each_ref().map(|n| n.swap(0, Ordering::Relaxed) / 1_000_000);
            let passes = crate::draw::HEAP_TEXTURE_PASSES.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
            let slots = crate::draw::HEAP_TEXTURE_SLOTS.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
            if all > 0 {
                tracing::info!(
                    "the pass over textures picked by index, in the last 5 seconds: {all} ms in all, of them {looks} ms looking \
                     again at slots uploaded whole, {mapped} ms asking what of a texture's memory is mapped, {same} ms asking \
                     whether a host copy holds what memory holds, {made} ms making host copies (creation and residency), \
                     {views} ms making the slots' views, {staged} ms staging uploads, {} ms the rest; uploaded since the start: \
                     {} textures, {} MB",
                    all.saturating_sub(looks + mapped + same + staged + made + views),
                    crate::draw::HEAP_TEXTURES.load(Ordering::Relaxed),
                    crate::draw::HEAP_TEXTURE_BYTES.load(Ordering::Relaxed) >> 20
                );
            }
            let served = crate::descriptor::host::SERVED.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
            if served[0] + served[3] > 0 {
                tracing::info!(
                    "textures picked by index served for the first time in the last 5 seconds: {} at their first look, \
                     {:.1} frames after they were due ({} at most: the pass's own lateness), {} after their memory was \
                     found not there, {:.1} frames after their write ({} at most)",
                    served[0],
                    served[1] as f64 / served[0].max(1) as f64,
                    served[2],
                    served[3],
                    served[4] as f64 / served[3].max(1) as f64,
                    served[5]
                );
            }
            if all > 0 || parts[7] > 0 {
                let [queue, records, prints, ahead, shown, whole, checks, before] = parts;
                let [n_frame, n_early, n_bake, t_frame, t_early, t_bake, at_time, at_bytes] = passes;
                tracing::info!(
                    "the pass over textures picked by index, its rest in the last 5 seconds: {queue} ms telling the queue \
                     what came of each slot, {records} ms reading the slots' records, {prints} ms fingerprints after uploads \
                     and looks that found the host copy the same, {ahead} ms handing first uploads to the copy queue ahead, \
                     {shown} ms slots shown after their upload, flipped or made at once, {whole} ms asking whether a staged \
                     texture's memory is all there, {checks} ms other checks, {} ms not told apart; waited for locks: the \
                     queue's {} ms by the pass ({} ms by other threads), the views' {} ms by the pass ({} ms by other threads); \
                     {before} ms before the passes' loops (not in the line above); passes: {n_frame} the frame's ({} ms), \
                     {n_early} early ({} ms), {n_bake} before bakes ({} ms), {at_time} stopped at their time, {at_bytes} at their \
                     bytes; slots taken {}: {} looked at again and unchanged, {} memory not there, {} no more of it there, \
                     {} nothing to bring up to date, {} held back for room, {} the same as their host copy, {} uploaded \
                     ahead, {} uploaded in the pass's list, {} read through tables",
                    rest.saturating_sub(queue + records + prints + ahead + shown + whole + checks),
                    waits[0],
                    waits[1],
                    waits[2],
                    waits[3],
                    t_frame / 1_000_000,
                    t_early / 1_000_000,
                    t_bake / 1_000_000,
                    slots[0],
                    slots[1],
                    slots[2],
                    slots[3],
                    slots[4],
                    slots[5],
                    slots[6],
                    slots[7],
                    slots[8],
                    slots[9],
                );
            }
            let shown = crate::draw::HEAP_TEXTURE_SHOWN.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
            let nothing = crate::draw::HEAP_TEXTURE_NOTHING.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
            let ahead_of = crate::draw::HEAP_TEXTURE_BEFORE.each_ref().map(|n| n.swap(0, Ordering::Relaxed) / 1_000_000);
            if all > 0 || parts[7] > 0 {
                let [made_ns, after_ns, flipped_ns, made, after, flipped] = shown;
                let [due_by_memory, remade, due_list] = ahead_of;
                tracing::info!(
                    "the pass over textures picked by index, its parts in the last 5 seconds: slots shown: {} ms made at \
                     once ({made}), {} ms shown after their upload ({after}), {} ms flipped ({flipped}); nothing to bring \
                     up to date: {} views of textures the host writes, {} without a texture, {} the host's own texture, {} of \
                     them made at once; before the loops: {due_by_memory} ms making slots due, {remade} ms views made again \
                     and slots flipped, {due_list} ms taking the slots due, {} ms the rest",
                    made_ns / 1_000_000,
                    after_ns / 1_000_000,
                    flipped_ns / 1_000_000,
                    nothing[0],
                    nothing[1],
                    nothing[2],
                    nothing[3],
                    parts[7].saturating_sub(due_by_memory + remade + due_list),
                );
            }
            if crate::descriptor::host::show_new_later() {
                tracing::info!(
                    "slots of textures made while lists sent before them ran, shown once those had run \
                     (VICTORY_SHOW_NEW_LATER=1), since the start: {}",
                    crate::descriptor::host::NEW_LATER.load(Ordering::Relaxed)
                );
            }
            // The queue's lock by place (`crate::descriptor::queue_site`).
            let lock = crate::descriptor::QUEUE_LOCK.each_ref().map(|row| row.each_ref().map(|n| n.swap(0, Ordering::Relaxed)));
            let [taken, waited, held, skipped] = lock;
            if taken.iter().sum::<u64>() + skipped.iter().sum::<u64>() > 0 {
                let ms = |ns: u64| ns / 1_000_000;
                tracing::info!(
                    "the texture queue's lock in the last 5 seconds: taken {} times ({} by the pass asking of or telling of a \
                     slot, {} taking the slots due, {} making slots due, {} noting a slot's record, {} by table reads, {} for \
                     stale views, {} else); waited for {} ms ({}, {}, {}, {}, {}, {}, {} ms by the same places); held {} ms \
                     taking the slots due, {} ms making slots due, {} ms for stale views; not taken {} times, as nothing would \
                     have changed ({} noting a slot's record, {} by table reads, {} for stale views); since the start, {} slots \
                     taken out by a table read after the first of their frame (VICTORY_TABLED_REREAD=1), {} records of textures \
                     the host writes left out of the queue (VICTORY_QUEUE_HOST_TEXTURES=0)",
                    taken.iter().sum::<u64>(),
                    taken[0],
                    taken[1],
                    taken[2],
                    taken[3],
                    taken[4],
                    taken[5],
                    taken[6],
                    ms(waited.iter().sum::<u64>()),
                    ms(waited[0]),
                    ms(waited[1]),
                    ms(waited[2]),
                    ms(waited[3]),
                    ms(waited[4]),
                    ms(waited[5]),
                    ms(waited[6]),
                    ms(held[1]),
                    ms(held[2]),
                    ms(held[5]),
                    skipped.iter().sum::<u64>(),
                    skipped[3],
                    skipped[4],
                    skipped[5],
                    crate::descriptor::host::TABLED_WRITES[2].load(Ordering::Relaxed),
                    crate::descriptor::host::HOST_TEXTURES_LEFT_OUT.load(Ordering::Relaxed),
                );
            }
        }
        if crate::resource::held_only() {
            let [copies, bytes, grown, whole] = [0, 1, 2, 3].map(|i| crate::resource::HELD[i].load(Ordering::Relaxed));
            let [flipped, missed] = [0, 1].map(|i| crate::descriptor::host::FLIPPED[i].load(Ordering::Relaxed));
            tracing::info!(
                "textures from the first level viewed (VICTORY_HELD_LEVELS=0: whole), since the start: {copies} host copies of the \
                 levels viewed alone ({} MB on the card, {} MB of title memory whole), {grown} replaced by one with more levels, \
                 {flipped} slots made from their new view after its upload had run ({missed} written again first); {} uploads left \
                 out as the host copy held those bytes (VICTORY_TEXTURE_SAME=0: made); {} MB of texture blocks free; \
                 {} looks for textures to let go, {:.2} ms each, the longest {:.1}",
                bytes >> 20,
                whole >> 20,
                crate::draw::HEAP_TEXTURES_SAME.load(Ordering::Relaxed),
                crate::pool::texture_room() >> 20,
                crate::resource::SWEPT_US[0].load(Ordering::Relaxed),
                crate::resource::SWEPT_US[1].load(Ordering::Relaxed) as f64
                    / 1e3
                    / crate::resource::SWEPT_US[0].load(Ordering::Relaxed).max(1) as f64,
                crate::resource::SWEPT_US[2].load(Ordering::Relaxed) as f64 / 1e3
            );
        }
        // `SLOT_EVICT` and `SLOT_STATE` were counted but never said: whether
        // the memory stack's eviction frees anything on a small card was not
        // to be seen.
        if crate::resource::slot_evict_on() {
            let e = crate::resource::SLOT_EVICT.each_ref().map(|a| a.load(Ordering::Relaxed));
            let s = crate::resource::SLOT_STATE.each_ref().map(|a| a.load(Ordering::Relaxed));
            tracing::info!(
                "textures let go with their slots under pressure (VICTORY_SLOT_EVICT), since the start: {} textures ({} MB), \
                 {} slots put back to waiting, {} made again ({} of them within 2 s, away {:.1} s on average), {} given up \
                 as a draw used them meanwhile; the last look: {}, of {} idle-looking textures {} kept as a table showed \
                 them lately and {} not to be taken (a slot shaders pick by index shows them)",
                e[0],
                e[1] >> 20,
                e[2],
                e[3],
                e[4],
                e[5] as f64 / 10.0 / e[3].max(1) as f64,
                e[6],
                if s[0] != 0 { "evicting" } else { "not evicting" },
                s[3],
                s[1],
                s[2]
            );
        }
        {
            let mode = crate::watch::page_writes();
            let [writes, bytes, guarded, plain] = [0, 1, 2, 3].map(|i| crate::watch::WRITTEN[i].load(Ordering::Relaxed));
            let [kept, dropped, slots, uploaded] =
                [0, 1, 2, 3].map(|i| crate::descriptor::host::PAGE_WRITES[i].load(Ordering::Relaxed));
            tracing::info!(
                "writes behind the guards, since the start: {writes} DirectStorage writes into physical pages at addresses the                      title had mapped ({} MB); {guarded} guarded 64 KiB blocks of host copies lay under them ({}); {plain} reads to                      plain addresses finished ({}); {kept} ranges under texture views kept for the texture pass ({dropped} dropped);                      {slots} slots of placed textures held their bytes, {uploaded} of them uploaded before the write ({})                      (VICTORY_PAGE_WRITES: unset or guards opens the guarded blocks, 0 counts only, 1, slots, all)",
                bytes >> 20,
                if mode & 1 != 0 { "opened, taken again" } else { "left as they were" },
                if mode & 4 != 0 { "told as well" } else { "counted only" },
                if mode & 2 != 0 { "made due again" } else { "left as they were" }
            );
        }
        #[cfg(feature = "diagnostics")]
        tracing::info!(
            "write-watch askings of a millisecond or more: {:.1} a frame, {:.1} ms a frame; the longest asking {:.1} ms",
            slow[0] as f64 / frames,
            slow[1] as f64 / 1e3 / frames,
            slow[2] as f64 / 1e3
        );
        if crate::shadow::cards() {
            let per_frame = |i: usize| card[i] as f64 / frames;
            tracing::info!(
                "host copies in the card's memory: {} copies {} MB, their bytes from before {} MB; per frame: \
                 {:.1} MB sent up in {:.0} ranges, {:.0} pieces compared on the card, {:.0} of them fetched \
                 ({:.1} MB) with {:.1} more waits for the card ({:.1} ms)",
                card[7],
                card[8] >> 20,
                card[9] >> 20,
                per_frame(0) / 1e6,
                per_frame(1),
                per_frame(2),
                per_frame(3),
                per_frame(4) / 1e6,
                per_frame(5),
                per_frame(6) / 1e3
            );
        }
        {
            // What the copies' memo of ranges taken whole saved
            // (`crate::shadow::range_memo`): the proof of its saving is
            // this line's MB beside the frame line's "copies ... MB".
            let [looks, look_bytes, kept] =
                [0, 1, 2].map(|i| crate::shadow::MEMO_SAVED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if looks != 0.0 || kept != 0.0 {
                tracing::info!(
                    "ranges of copies known as taken whole by the memo alone, per frame (VICTORY_RANGE_MEMO=0: \
                     the last and the longest only): {looks:.0} refreshes found to copy nothing ({:.1} MB not read \
                     again), {:.1} MB more left out of refreshes that copied",
                    look_bytes / 1e6,
                    kept / 1e6
                );
            }
        }
        let [raw_srv, raw_uav] = crate::descriptor::host::raw_view_counts();
        tracing::info!(
            "{fps:.1} fps, {ms:.1} ms/frame ({cpu:.1} preparing: copies {copy_ms:.1} ms \
             {copy_mb:.1} MB, textures {texture_ms:.1} ms {texture_mb:.1} MB; {gpu:.1} on the \
             GPU; {back_ms:.1} copying back {back_mb:.1} MB), {draws:.0} draws/frame, \
             dropped {dropped:.0} draws or dispatches ({making} being made) and \
             {indirect:.0} indirect ({left_out:.0} of all these left out on purpose: \
             ray-tracing passes without the structure builder); heap buffers {picked:.1} passes {picked_ms:.1} ms;                  texture slots written so far: {placed} placed, {objects} of objects; \
             textures picked by index: {picked_textures} uploaded so far ({picked_mb} MB), \
             {picked_waiting} waiting, {picked_away} passed over unmapped; depth textures with                  unordered access: {du0} made, bound as depth {du1}x, cleared as depth {du2}x,                  unordered views refused {du3}x; buffer views left null as the host would refuse them: {refused}; \
             raw view clamp (past end, shortened, sub-dword, unaligned) since start: SRV {raw_srv:?}, UAV {raw_uav:?}; \
             binds dropped for lack of contiguous slots for fresh descriptor tables: {table_slot_drops_per_frame:.2}/frame \
             ({table_slot_drops} direct and indirect in this interval)",
            picked_textures = crate::draw::HEAP_TEXTURES.load(Ordering::Relaxed),
            picked_mb = crate::draw::HEAP_TEXTURE_BYTES.load(Ordering::Relaxed) >> 20,
            picked_waiting = crate::draw::HEAP_TEXTURES_WAITING.load(Ordering::Relaxed),
            picked_away = crate::draw::HEAP_TEXTURES_AWAY.load(Ordering::Relaxed),
            du0 = crate::resource::DEPTH_UNORDERED[0].load(Ordering::Relaxed),
            du1 = crate::resource::DEPTH_UNORDERED[1].load(Ordering::Relaxed),
            du2 = crate::resource::DEPTH_UNORDERED[2].load(Ordering::Relaxed),
            du3 = crate::resource::DEPTH_UNORDERED[3].load(Ordering::Relaxed),
            refused = format!(
                "{} ({} copies made of views off their buffer's elements); depth twins: {} alive, {} depth textures left without one; twin copies per frame: {twin_to_depth:.1} into depth textures, {twin_to_colour:.1} into twins; depth planes: {planes:.1} drawn from their twins per frame, {} times not given back to a twin, {} times used before the pass",
                crate::descriptor::host::REFUSED_VIEWS.load(Ordering::Relaxed),
                crate::shadow::OWN_MADE.load(Ordering::Relaxed),
                crate::resource::TWINS[0].load(Ordering::Relaxed),
                crate::resource::TWINS[1].load(Ordering::Relaxed),
                crate::resource::PLANES[1].load(Ordering::Relaxed),
                crate::resource::PLANES[2].load(Ordering::Relaxed)
            ),
            making = crate::pipeline::making(),
            placed = crate::descriptor::host::PLACED_TEXTURE_SLOTS.load(Ordering::Relaxed),
            objects = crate::descriptor::host::OBJECT_TEXTURE_SLOTS.load(Ordering::Relaxed)
        );
        let (defrag_dispatches, defrag_groups, defrag_indirect) = crate::draw::defrag_counts();
        if defrag_dispatches > 0 || defrag_indirect > 0 {
            tracing::info!(
                dispatches = defrag_dispatches,
                groups = defrag_groups,
                indirect = defrag_indirect,
                sites = victory_shader::emit::defrag_meet_sites(),
                lds_reads = victory_shader::emit::defrag_lds_sites().0,
                lds_writes = victory_shader::emit::defrag_lds_sites().1,
                "CS_DefragHeap_ComputeRelocations since start"
            );
        }
        #[cfg(feature = "diagnostics")]
        {
            let put = [0, 1, 2, 3].map(|i| crate::shadow::PUT[i].swap(0, Ordering::Relaxed) as f64 / frames);
            tracing::info!(
                "what shaders wrote put into title memory per frame (VICTORY_EXACT_BACK): {:.0} pieces in {:.0} writes, {:.1} MB; {:.0} pieces joined over gaps",
                put[0],
                put[1],
                put[2] / 1e6,
                put[3]
            );
            traffic::line(self.copy_stats_frames as f64);
            crate::copystat::log(std::mem::take(&mut self.copy_stats_frames) as f64);
            for (why, n) in drops.iter().take(40) {
                tracing::info!(
                    "dropped {:.1}/frame without a host pipeline: {why}",
                    *n as f64 / frames
                );
            }
        }
    }
    if self.caption.is_none() {
        // The window's own text, read without a message.
        let mut buffer = vec![0u16; 512];
        // SAFETY: a window handle and a buffer of that length.
        let n = unsafe { InternalGetWindowText(hwnd, &mut buffer) };
        buffer.truncate(n.max(0) as usize);
        self.caption = Some(buffer);
    }
    let Some(caption) = &self.caption else { return };
    // With frame generation showing more frames than are rendered, both rates.
    let text = match crate::streamline::shown_per_frame() {
        1 => format!(" | VIctory-NVIDIA {fps:.0} fps {ms:.1} ms/frame {draws:.0} draws/frame"),
        per => format!(" | VIctory-NVIDIA {fps:.0} fps (frame gen {:.0} fps) {ms:.1} ms/frame {draws:.0} draws/frame", fps * f64::from(per)),
    };
    let mut text: Vec<u16> = caption.iter().copied().chain(text.encode_utf16()).collect();
    text.push(0);
    // Setting the text waits for the window's thread (a title thread,
    // which may not pump for a while), so a thread of ours does it and
    // presenting never waits; it takes the newest text when free.
    static PENDING: Mutex<Option<(usize, Vec<u16>)>> = Mutex::new(None);
    static SETTER: std::sync::Once = std::sync::Once::new();
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((hwnd.0 as usize, text));
    SETTER.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("victory-caption".into())
            .spawn(|| {
                loop {
                    let next = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
                    match next {
                        // SAFETY: a window handle and a NUL-terminated text.
                        Some((hwnd, text)) => unsafe {
                            let _ = SetWindowTextW(HWND(hwnd as *mut _), PCWSTR(text.as_ptr()));
                        },
                        None => std::thread::sleep(std::time::Duration::from_millis(100)),
                    }
                }
            });
    });
}
}


#[cfg(feature = "diagnostics")]
impl FrameTimes {
/// The intervals between presents the meter measured (milliseconds), taken before it
/// sorts and clears them.
pub(super) fn add(&mut self, intervals: &[f32]) {
    self.since.get_or_insert_with(std::time::Instant::now);
    for ms in intervals {
        if self.each.len() < Self::MAX {
            // (rounded up to a tenth, as the line says)
            let tenths = (ms * 10.0).ceil().max(0.0);
            self.each.push(tenths as u32);
        } else {
            self.lost += 1;
        }
    }
}

/// The `frame times` line of the frames since the last one, and starts again. Read by
/// `scripts\bench.ps1`: `each (0.1 ms): <lengths in tenths of a millisecond>`.
pub(super) fn line(&mut self) {
    let each = std::mem::take(&mut self.each);
    let started = self.since.replace(std::time::Instant::now());
    let seconds = started.map_or(0.0, |s| s.elapsed().as_secs_f64());
    let lost = std::mem::take(&mut self.lost);
    if each.is_empty() {
        return;
    }
    let mut sorted = each.clone();
    sorted.sort_unstable();
    let tenth = |i: usize| f64::from(sorted[i]) / 10.0;
    let list: Vec<String> = each.iter().map(u32::to_string).collect();
    tracing::info!(
        target: "victory_gpu::framelog",
        "frame times: {} frames in {seconds:.1} s ({lost} not kept): shortest {:.1} ms, median {:.1}, longest {:.1}; each (0.1 ms): {}",
        each.len(),
        tenth(0),
        tenth(sorted.len() / 2),
        tenth(sorted.len() - 1),
        list.join(" ")
    );
}
}
