use super::*;

pub(crate) struct Prepared {
    pub(crate) due: Vec<(u32, u64)>,
    pub(crate) known: Vec<Option<Checked>>,
    pub(crate) kind: usize,
    pub(crate) sampled: UsedResource,
    pub(crate) span: std::time::Duration,
    pub(crate) bytes_at_most: u64,
    pub(crate) began: std::time::Instant,
    pub(crate) most: u64,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare(
    host: &crate::descriptor::host::HostHeap,
    heap: &crate::descriptor::Heap,
    frame: u64,
    room: bool,
    baking: bool,
    catchup: bool,
    pressured: bool,
    required: bool,
    asked: Option<u64>,
    per_frame: u64,
    vram_budget: Option<u64>,
    spent: u64,
    frame_pass: bool,
    entered: std::time::Instant,
) -> Prepared {
        before(0, || {
            // Room again: the slots held back while the card was full are
            // due now (`full_card_pass`).
            if room {
                host.texture_slots_room(frame);
                // And the textures made small for want of room get their
                // levels, a part each pass (their copies are made at the
                // next pass; the queue asks for room every 32 MiB).
                crate::resource::grow_small(GROW_PER_PASS);
            } else if let Some(free) = crate::pool::texture_room().checked_sub(GROW_KEEP_FREE).filter(|&f| f > 0) {
                // No room on the card, but blocks of the texture pool that
                // are already the card's stand partly free (run lt6: 1.5 GB
                // of 4.5 GB, for minutes): copies grown there take no more
                // of it, and the small ones they replace go back there.
                crate::resource::grow_small(free.min(GROW_PER_PASS));
            }
            // Slots whose texture's memory the runtime mapped, unmapped or
            // wrote since the last pass are due again.
            host.texture_slots_remapped(frame);
            if baking {
                host.texture_slots_bake_written(frame);
            }
            host.texture_slots_short(frame);
        });
        before(1, || {
            // The slots of textures whose first level with memory (levels
            // on demand), or whose host copy for one with more levels,
            // changed since the last pass are made again from it; those
            // whose new view's upload has run are made from that.
            host.texture_views_remade();
            host.texture_slots_flip();
        });
        // And with room, the textures whose upload left a held level
        // without the card's memory are uploaded again.
        if room {
            before(0, || host.texture_slots_waiting(frame));
        }
        // (And what the queue knew of each, `known`: see `Tells`.)
        let (mut due, mut known, census) =
            before(2, || host.texture_slots_due_known(frame, if baking { 1 << 16 } else { 4096 }));
        // (Those that are due later after all that are due.)
        let on_time = due.len();
        if baking {
            before(2, || {
                let taken: std::collections::HashSet<u32> = due.iter().map(|&(index, _)| index).collect();
                static AHEAD: AtomicU64 = AtomicU64::new(u64::MAX);
                let again = AHEAD.swap(frame, Ordering::Relaxed) == frame;
                let (ahead, ahead_known, _) = host.texture_slots_due_known(frame + BAKE_AHEAD[usize::from(again)], 1 << 16);
                for (slot, knew) in ahead.into_iter().zip(ahead_known) {
                    if !taken.contains(&slot.0) {
                        due.push(slot);
                        known.push(knew);
                    }
                }
            });
        }
        HEAP_TEXTURES_WAITING.store(census[0], Ordering::Relaxed);
        for (count, now) in HEAP_TEXTURES_QUEUE.iter().zip(census) {
            count.store(now, Ordering::Relaxed);
        }
        // Where the card's memory is, and what the due slots would need
        // (`VICTORY_CARD_ACCOUNTING=1`; a line when the card first has no
        // room, and every five seconds after it).
        State::card_accounting(heap, host, frame, room);
        // The frames in about four seconds, between 16 and 256: how long a
        // slot with nothing to upload waits at most for its next look. In
        // frames alone it was 120: four minutes at the opening cutscene's
        // half a frame per second, while the title streams by the clock.
        // (About a second before the runtime told of the memory it maps:
        // the looks are now only for what that does not tell.)
        static PASSED: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms();
        let took = now.saturating_sub(PASSED.swap(now, Ordering::Relaxed)).max(1);
        let most = (4000 / took).clamp(16, 256);
        // What a table entry of a texture a shader samples says.
        let sampled = UsedResource {
            kind: ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        };
        // Also within a time per pass: the pass runs on a thread that
        // records the frame, and making and staging 192 MB of textures took
        // 1.6-2.2 s of each of the world's first twenty frames (run 20).
        // The rest waits for the next frames, as it does past the bytes.
        static SPAN_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let span = std::time::Duration::from_millis(*SPAN_MS.get_or_init(|| {
            std::env::var("VICTORY_TEXTURE_STAGE_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(250)
        }));
        // A backlog (a scene's first minutes: 22,000 slots due, 2-3 minutes of black
        // surfaces at 192 MB a frame) gets three times the bytes and the time until it
        // drains; `VICTORY_TEXTURE_CATCHUP=0` keeps the plain budget.
        let catchup_active = catchup && on_time >= 1024 && room && !pressured;
        let (per_frame, span) = if catchup_active { (per_frame * 3, span * 3) } else { (per_frame, span) };
        // A run made early (`State::early_textures`) has a budget of its
        // own: its bytes on top of what the frame has spent so far.
        // (Not `most`: that is the longest wait between looks, used below.)
        let (span, bytes_at_most) = match PASS_BUDGET.get() {
            Some((ms, bytes, _)) => {
                (std::time::Duration::from_millis(ms), spent.saturating_add(bytes))
            }
            None => (span, per_frame),
        };
        // Apply the shared frame ceiling after early-pass and catch-up budgets.
        // A bake samples its inputs immediately and cannot retry that draw.
        let bytes_at_most = if required || asked.is_some() {
            bytes_at_most
        } else {
            crate::residency::prefetch_limit(
                bytes_at_most,
                pressured,
                crate::residency::critical_commit(),
                crate::residency::limited_host_ram(),
                crate::texture::live_staging_bytes(),
            )
        };

        // A frame's runs of the pass (its own and the early ones, not those
        // before a bake) within `VICTORY_TEXSPK_PASS_MS` together
        // ([`texspk_pass_ms`]).
        let span = match texspk_pass_ms() {
            Some(cap) if frame_pass => {
                if PASS_FRAME.swap(frame, Ordering::Relaxed) != frame {
                    PASS_FRAME_NANOS.store(0, Ordering::Relaxed);
                }
                let cap = texspk_cap_ms(cap, vram_budget, room, pressured, catchup_active);
                pass_span_left(span, cap, PASS_FRAME_NANOS.load(Ordering::Relaxed))
            }
            _ => span,
        };
        let began = std::time::Instant::now();
        HEAP_TEXTURE_REST[7].fetch_add(began.duration_since(entered).as_nanos() as u64, Ordering::Relaxed);
        // The frame's pass, the early one, or the one before a bake.
        let prepared_kind = match PASS_BUDGET.get() {
            None => 0,
            Some((_, _, false)) => 1,
            Some((_, _, true)) => 2,
        };
        HEAP_TEXTURE_PASSES[prepared_kind].fetch_add(1, Ordering::Relaxed);
    Prepared { due, known, kind: prepared_kind, sampled, span, bytes_at_most, began, most }
}
