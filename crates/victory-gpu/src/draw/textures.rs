use super::*;

impl State {
/// The queue's side of the card accounting line
/// (`crate::resource::card_accounting`, which says what the line
/// holds): the slots that are due, by what their texture has on the
/// card. Off unless `VICTORY_CARD_ACCOUNTING=1`; then at the first pass
/// that finds the card without room, and every five seconds after it.
/// Nothing is made, uploaded or counted as used here. For 18,000 due
/// slots: 18,000 looks at a title slot and at the texture it views, a
/// lock each, some milliseconds of the thread that records the frame.
pub(super) fn card_accounting(
    heap: &crate::descriptor::Heap,
    host: &crate::descriptor::host::HostHeap,
    frame: u64,
    room: bool,
) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ACCOUNTING").is_some_and(|v| v == "1")) {
        return;
    }
    // When the next line is due (0: none yet, the card has had room).
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms().max(1);
    let next = NEXT.load(Ordering::Relaxed);
    // (With levels on demand the card may never be without room: the
    // lines then start with the first texture made that way.)
    let by_level = crate::tiles::STATS[4].load(Ordering::Relaxed) > 0;
    let due_now = if next == 0 { !room || by_level } else { now >= next };
    if !due_now || NEXT.compare_exchange(next, now + 5000, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    // Due slots; of them uploaded before; of them viewing nothing the
    // title fills; and the textures (each once) whose host copy is
    // alive, with their bytes on the card.
    let mut due = [0u64; 5];
    // Textures (each once) that never had a host copy, and ones whose
    // host copy was let go: where their memory is, and its bytes.
    let (mut never, mut gone) = (Vec::new(), Vec::new());
    let mut seen = std::collections::BTreeSet::new();
    for (index, uploaded) in host.texture_slots_all_due(frame) {
        due[0] += 1;
        due[1] += u64::from(uploaded);
        let state = match heap.handle(index).and_then(crate::descriptor::view) {
            Some(View::Placed(false, resource, desc)) if resource[0] != 1 => {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                match crate::resource::placed_known(address, &resource) {
                    Some(texture) => crate::resource::copy_state(texture),
                    // No title texture was made for it: the pass never
                    // got as far as making one.
                    None => Some((0, crate::resource::placed_bytes(&resource).unwrap_or(0), address)),
                }
            }
            Some(View::Shader(object, _)) if crate::resource::title_fills(object as This) => {
                crate::resource::copy_state(object as This)
            }
            _ => None,
        };
        let Some((state, bytes, memory)) = state else {
            due[2] += 1;
            continue;
        };
        if !seen.insert(memory) {
            continue;
        }
        match state {
            2 => {
                due[3] += 1;
                due[4] += bytes;
            }
            1 => gone.push((memory, bytes)),
            _ => never.push((memory, bytes)),
        }
    }
    crate::resource::card_accounting(room, due, never, gone);
}

/// The texture side of [`State::heap_buffers`]: textures the title fills
/// itself (streamed pages, layout-library copies) whose views sit in the
/// view heap are created (placed textures have no host texture until
/// something reads them) and uploaded, as a table read would do, for
/// shaders that pick them by a computed index. Within a budget of bytes
/// per frame and in all; the rest waits for later lists and frames.
/// The most recently written slots first (`TextureQueue::due`); slots
/// draws read through tables are not in the queue.
/// shortcut: uploaded once, and again only when the title rewrites the
/// slot. A placed texture not all mapped yet is uploaded with what is
/// there and looked at again (1, 2, 4, ... frames later, at most about
/// a second): uploaded again when more of it is mapped. Pages mapped
/// in place of others, and contents changed with no descriptor write,
/// are missed (hook the page-mapping events for those).
/// `VICTORY_HEAP_TEXTURES=0` turns it off.
pub(super) fn heap_textures(
    &self,
    list: &HostList,
    heap: &crate::descriptor::Heap,
    host: &crate::descriptor::host::HostHeap,
    mut sync: Option<&mut BakeSync>,
) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_TEXTURES").is_none_or(|v| v != "0")) {
        return true;
    }
    /// Marks this thread as the pass's while it runs
    /// (`crate::descriptor::IN_TEXTURE_PASS`).
    struct InPass(bool);
    impl Drop for InPass {
        fn drop(&mut self) {
            crate::descriptor::IN_TEXTURE_PASS.set(self.0);
        }
    }
    let _in_pass = InPass(crate::descriptor::IN_TEXTURE_PASS.replace(true));
    let entered = std::time::Instant::now();
    let mut memory = crate::host::host().and_then(|h| h.video_memory());
    // `VICTORY_TEXTURE_STAGE_MB` sets it: a backlog of tens of thousands of
    // textures (a scene's first minutes) then drains in fewer frames.
    static PER_FRAME_MB: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let asked = *PER_FRAME_MB.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_STAGE_MB").ok().and_then(|v| v.trim().parse::<u64>().ok())
    });
    let per_frame = match asked {
        Some(mb) => mb << 20,
        None => {
            let base = staging_budget_per_frame(memory.map(|[budget, ..]| budget));
            if crate::residency::limited_host_ram() {
                base.min(128 << 20)
            } else {
                base
            }
        }
    };
    static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
    static SPENT: AtomicU64 = AtomicU64::new(0);
    let frame = crate::frame::current();
    if FRAME.swap(frame, Ordering::Relaxed) != frame {
        SPENT.store(0, Ordering::Relaxed);
    }
    // No more of them are made while the card has no room
    // (`resource::room`): by what is alive now, not by what was ever
    // staged (4 GB in all, after which later textures stayed empty for
    // the run). The ones nothing names any more are let go, which
    // makes room again: so the slots are still looked at (the pass
    // returned here, and a slot whose texture had been streamed out
    // kept its host copy for as long as the card was full).
    let mut room = crate::resource::room(memory);
    if !room {
        request_idle_reclaim();
    }
    // Bytes uploaded by this pass since the card was last asked
    // whether it has room: asked again every 32 MiB (a pass may upload
    // 192 MB and more, and one asking a pass let the queue run some
    // 400 MB past its line while the world loaded: run 193).
    let mut since_asked = 0u64;
    if !room {
        HEAP_TEXTURES_FULL.fetch_add(1, Ordering::Relaxed);
        once!("textures picked by index: the card has no room for more; they wait");
    }
    let mut refused = 0;
    // Textures made from their small levels this pass for want of room
    // (`resource::make_small`), at most `SMALL_PER_PASS`.
    let mut small_made = 0u32;
    let baking = crate::texture::BAKING.get();
    let required = PASS_BUDGET.get().is_some_and(|(_, _, bake)| bake);
    let frame_pass = !required && !baking && sync.is_none();
    static CATCHUP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let catchup = *CATCHUP.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_CATCHUP").is_none_or(|v| v != "0"));
    let pressured = crate::residency::pressured();
    let vram_budget = memory.map(|[budget, ..]| budget);
    // With `VICTORY_DUE_INDEX=1` and `VICTORY_TEXSPK_PASS_MS` set, skip the
    // queue prep and due snapshot when this frame's pass time ceiling is
    // already spent (even under catch-up scaling), while still flipping
    // views whose uploads finished.
    if crate::descriptor::host::due_index()
        && frame_pass
        && let Some(cap) = texspk_pass_ms()
        && PASS_FRAME.load(Ordering::Relaxed) == frame
    {
        let max_cap = texspk_cap_ms(cap, vram_budget, room, pressured, catchup && room && !pressured);
        if PASS_FRAME_NANOS.load(Ordering::Relaxed) >= max_cap.saturating_mul(1_000_000) {
            before(1, || {
                host.texture_views_remade();
                host.texture_slots_flip();
            });
            return false;
        }
    }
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
    Self::card_accounting(heap, host, frame, room);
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
            (std::time::Duration::from_millis(ms), SPENT.load(Ordering::Relaxed).saturating_add(bytes))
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
    let kind = match PASS_BUDGET.get() {
        None => 0,
        Some((_, _, false)) => 1,
        Some((_, _, true)) => 2,
    };
    HEAP_TEXTURE_PASSES[kind].fetch_add(1, Ordering::Relaxed);
    if sync.is_none() {
        BAKE_SERVED.store(0, Ordering::Relaxed);
    }
    let mut served = true;
    let mut tells = Tells { host, told: Vec::with_capacity(Tells::BATCH), rechecks: Vec::new() };
    let mut claim_cache: std::collections::VecDeque<(usize, Option<crate::descriptor::host::TextureRecheck<'_>>)> =
        std::collections::VecDeque::new();
    use crate::descriptor::host::Told;
    for pos in 0..due.len() {
        let cached_claim = if claim_cache.front().is_some_and(|&(p, _)| p == pos) {
            claim_cache.pop_front().map(|(_, c)| c)
        } else {
            None
        };
        let (index, write) = due[pos];
        let knew = known[pos];
        let at_time = began.elapsed() > span;
        if at_time || SPENT.load(Ordering::Relaxed) >= bytes_at_most {
            HEAP_TEXTURE_PASSES[if at_time { 6 } else { 7 }].fetch_add(1, Ordering::Relaxed);
            served = false;
            break;
        }
        let mark = if queue_batch() { host.texture_slot_write(index) } else { None };
        if !baking && sync.is_none() && mark == Some(0) {
            // Already left the queue (finished by a concurrent pass, read
            // through a table, made stale, or overwritten with a non-texture):
            // nothing to tell back (`TextureQueue::same` would drop it).
            continue;
        }
        outcome(slot_outcome::TAKEN);
        // A placed texture whose memory is not mapped (not streamed in
        // yet, or streamed out again: the heap keeps tens of thousands
        // of such views) gets no host texture; looked at again soon (a
        // title writes a texture's view before its pages are mapped,
        // and the pass runs early in a frame). One of which some is
        // mapped (a texture streaming in: its smaller mips lie at the
        // start of its memory and arrive first) is uploaded with what
        // is there, and again when more is. (It was uploaded again
        // every 120 frames, changed or not; and asked by its first
        // page alone, one whose first page is the one missing counted
        // as not there.)
        // A slot uploaded whole is looked at again a few times
        // (`RECHECK_FRAMES`): the title writes a texture's view, and
        // may fill the texture's memory itself only afterwards, with
        // no descriptor write and nothing from the runtime to tell of
        // it. The host copy then kept what the memory held at the
        // first look for the rest of the run. The look reads 48 KiB
        // (all of the texture with `VICTORY_FULL_FINGERPRINT=1`); only
        // a changed texture is uploaded again.
        // `VICTORY_HEAP_RECHECK=0`: uploaded once, as before.
        // One found changed by such a look is looked at in the next frame
        // again: the textures left that change unnoticed are ones the
        // title paints all the time through another view of their pages
        // (all their blocks are shown at other addresses too), and each
        // was shown four frames late, over and over.
        let mut again_in = RECHECK_FRAMES[0];
        // The look count the upload's next look starts from ([`PAINTED`]).
        let mut looks_next = 0;
        // What the queue knew of it when the slots due were taken, while
        // its marks say it holds the write handed out still; else (or with
        // `VICTORY_QUEUE_BATCH=0`) asked now.
        let checked = match mark {
            Some(cur) if cur == write => knew,
            Some(0) => None,
            _ => rest(0, || host.texture_slot_checked(index)),
        };
        if let Some(expected @ (at, len, print, looks, uploaded)) = checked {
            // An ordinary pass can leave a recheck to another pass.
            // Bakes must record their own inputs before sampling them.
            if frame_pass && queue_batch() {
                let claim = match cached_claim {
                    Some(claim) if mark == Some(write) && knew == Some(expected) => claim,
                    other => {
                        drop(other);
                        if claim_cache.is_empty() && mark == Some(write) && knew == Some(expected) {
                            let mut cands = Vec::with_capacity(Tells::BATCH);
                            let mut cand_pos = Vec::with_capacity(Tells::BATCH);
                            cands.push((index, write, expected));
                            cand_pos.push(pos);
                            let look_end = (pos + 1 + Tells::BATCH * 2).min(due.len());
                            for j in (pos + 1)..look_end {
                                if cands.len() >= Tells::BATCH {
                                    break;
                                }
                                if let Some(exp) = known[j] {
                                    let (idx, w) = due[j];
                                    if host.texture_slot_write(idx) == Some(w) {
                                        cands.push((idx, w, exp));
                                        cand_pos.push(j);
                                    }
                                }
                            }
                            let mut claims = host.claim_texture_rechecks(&cands, frame).into_iter();
                            let first = claims.next().flatten();
                            for (j, claim) in cand_pos.into_iter().skip(1).zip(claims) {
                                claim_cache.push_back((j, claim));
                            }
                            first
                        } else {
                            host.claim_texture_recheck(index, write, frame, expected)
                        }
                    }
                };
                let Some(claim) = claim else {
                    continue;
                };
                tells.rechecks.push(claim);
            }
            let looked = timed(0, || crate::texture::fingerprint(at, len));
            if looked == print {
                HEAP_TEXTURES_RECHECKED[0].fetch_add(1, Ordering::Relaxed);
                outcome(slot_outcome::UNCHANGED);
                let next = if looks == PAINTED && painted_every() > 0 {
                    Some((painted_every(), PAINTED))
                } else {
                    RECHECK_FRAMES.get(usize::from(looks) + 1).map(|&wait| (wait, looks + 1))
                };
                tells.tell(index, write, match next {
                    Some((wait, looks)) => Told::Recheck(frame + wait, (at, len), print, looks, uploaded),
                    None => Told::Done(None),
                });
                continue;
            }
            if recheck_soon() {
                again_in = 1;
            }
            if painted_every() > 0 {
                (again_in, looks_next) = (painted_every(), PAINTED);
                painted_at(at);
            }
            let n = HEAP_TEXTURES_RECHECKED[1].fetch_add(1, Ordering::Relaxed);
            if n < 200 || n.is_multiple_of(1000) {
                // Whether its pages are the title's at other addresses
                // too: what is written there is told of there alone.
                let elsewhere = crate::inplace::shown_elsewhere(at as usize & !0xffff, (at + len) as usize);
                let first = heap.handle(index).and_then(crate::descriptor::view).map_or(0, |view| match view {
                    View::Placed(false, _, desc) => crate::resource::first_mip(&desc),
                    _ => 0,
                });
                tracing::warn!(
                    first_level = first,
                    blocks_shown_elsewhere = elsewhere.len(),
                    slot = index,
                    address = format_args!("{at:#x}"),
                    bytes = len,
                    frames_after_upload = frame.saturating_sub(uploaded),
                    looks,
                    changed = n + 1,
                    "a texture picked by index changed after its upload with nothing to tell of it: uploaded again"
                );
            }
        }
        let mut partly = None;
        let mut there = None;
        let mut placed_len = 1u64;
        let mut is_texture = false;
        let mut first_upload = false;
        // The view the slot holds now, read once for the looks below.
        let (held, held_key) = rest(1, || {
            heap.handle(index).and_then(|handle| host.prepare_texture_slot(index, handle))
                .map_or((None, None), |(view, key)| (Some(view), Some(key)))
        });
        if let Some(View::Placed(false, resource, desc)) = &held && resource[0] != 1 {
            is_texture = true;
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let first = crate::resource::first_mip(desc);
            let len = crate::resource::placed_bytes_from(resource, first).unwrap_or(1);
            placed_len = len;
            let mapped = timed(1, || crate::texture::mapped_bytes(address as *const u8, len as usize));
            if mapped == 0 {
                HEAP_TEXTURES_AWAY.fetch_add(1, Ordering::Relaxed);
                outcome(slot_outcome::AWAY);
                // Streamed out: what the slot showed is let go.
                rest(0, || host.texture_slot_gone(index));
                tells.tell(index, write, Told::Later(frame, most));
                continue;
            }
            rest(0, || host.texture_slot_here(index));
            there = Some(mapped);
            if mapped < len {
                if mapped <= rest(0, || host.texture_slot_mapped(index)) {
                    HEAP_TEXTURES_PARTLY[0].fetch_add(1, Ordering::Relaxed);
                    outcome(slot_outcome::NO_MORE);
                    tells.tell(index, write, Told::Later(frame, most));
                    continue;
                }
                if !crate::texture::committed(address as *const u8, 1) {
                    HEAP_TEXTURES_PARTLY[2].fetch_add(1, Ordering::Relaxed);
                }
                partly = Some(mapped);
            }
        } else if let Some(View::Shader(object, _)) = &held
            && let Some(len) = crate::resource::object_texture_bytes(*object as This)
        {
            placed_len = len.max(1);
        }
        // A texture object the host renders to or writes holds the
        // host's own contents: nothing to bring up to date, and this
        // pass is no use of it (its host copy is made when something
        // uses it, and its slots then: `descriptor::make_waiting`).
        if let Some(View::Shader(object, _)) = held
            && crate::resource::buffer_bytes(object as This).is_none()
        {
            if !crate::resource::title_fills(object as This) {
                outcome(slot_outcome::NOTHING);
                HEAP_TEXTURE_NOTHING[0].fetch_add(1, Ordering::Relaxed);
                tells.tell(index, write, Told::Done(None));
                continue;
            }
            is_texture = true;
            placed_len = crate::resource::texture_bytes(object as This).unwrap_or(1);
        }
        // From here on a host texture is made: not without room. The
        // slot stays due.
        // Not so a slot already made from this very view: its host
        // texture exists, and uploading it again takes none of the
        // card's memory. It was refused all the same, so a texture the
        // title filled after its first upload kept its empty host copy
        // from the moment the card reached the line, which is the first
        // world frame in eight launches of nine: the same slots were
        // found changed again at every pass and never uploaded (run
        // 179: 33,000 such findings), and the main character's face
        // had its colour only in the launches that entered the world
        // under the line. `VICTORY_REUPLOAD_WHEN_FULL=0`: refused, as
        // before.
        if !room && is_texture {
            let made = rest(1, || heap.handle(index).is_some_and(|handle| host.texture_slot_made_from(index, handle)));
            let has_its_texture = reupload_when_full() && made;
            if !has_its_texture {
                // A slot with no host texture at all is the black face:
                // `reupload_when_full` cannot help it. Admit a bounded
                // number of first uploads just over the line, up to the
                // hard 80% ceiling that keeps the target/buffer reserves.
                let reserve = placed_len;
                let visible = crate::sampled::sampled_lately(index, 120).unwrap_or(true);
                if visible && rest(6, || crate::resource::room_for_first_upload(memory, reserve)) {
                    let has_commit = rest(6, || crate::residency::admit_texture_pass(required));
                    match first_upload_reserve(reserve, memory, has_commit) {
                        WindowAdmission::Admitted => first_upload = true,
                        WindowAdmission::Full => {}
                        WindowAdmission::CommitDeferred => {
                            served = false;
                            break;
                        }
                    }
                }
                // Not admitted whole: the texture is made from its small
                // levels instead of waiting (`resource::make_small`), so
                // its slot shows it, blurred, not the neutral texture or
                // the texture it showed before; it grows when there is
                // room (`resource::grow_small`).
                let small = !first_upload
                    && if small_made >= SMALL_PER_PASS {
                        crate::resource::SMALL_WHY[7].fetch_add(1, Ordering::Relaxed);
                        false
                    } else if !crate::resource::small_room(memory) {
                        crate::resource::SMALL_WHY[8].fetch_add(1, Ordering::Relaxed);
                        false
                    } else {
                        match held {
                            Some(View::Shader(object, _)) => rest(1, || crate::resource::make_small(object as This)),
                            // A texture placed in the title's heap (what
                            // the title streams in, a face's skin among
                            // them): its resource, as `placed_texture`
                            // finds it.
                            Some(View::Placed(false, resource, desc)) if resource[0] != 1 => rest(1, || {
                                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                                crate::resource::texture_at(address, &resource).is_some_and(crate::resource::make_small)
                            }),
                            ref other => {
                                crate::resource::SMALL_WHY[9].fetch_add(1, Ordering::Relaxed);
                                let kind = match other {
                                    None => 0,
                                    Some(View::Placed(false, ..)) => 1,
                                    Some(View::Unordered(..) | View::Placed(true, ..)) => 2,
                                    Some(_) => 3,
                                };
                                crate::resource::SMALL_NO_VIEW[kind].fetch_add(1, Ordering::Relaxed);
                                false
                            }
                        }
                    };
                if small {
                    small_made += 1;
                } else if !first_upload {
                    refused += 1;
                    outcome(slot_outcome::HELD);
                    if full_card_pass() {
                        // Held back for the frames of about four seconds
                        // (`most`), or until the card has room; the pass
                        // goes on, within a count that bounds one pass.
                        tells.tell(index, write, Told::Held(frame + most));
                        if refused > 1024 {
                            break;
                        }
                    } else if refused > 256 {
                        break;
                    }
                    continue;
                }
                let n = if first_upload { HEAP_TEXTURES_FIRST_FULL.fetch_add(1, Ordering::Relaxed) + 1 } else { 0 };
                if n == 1 || n > 0 && n.is_multiple_of(250) {
                    tracing::info!(
                        so_far = n,
                        slot = index,
                        bytes = reserve,
                        "a first host texture was admitted just over the room line (black face fix)"
                    );
                }
            } else {
                let n = HEAP_TEXTURES_REUPLOADED_FULL.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n.is_multiple_of(500) {
                    tracing::info!(
                        so_far = n,
                        slot = index,
                        "a texture already on the card is brought up to date although the card has no room for new ones"
                    );
                }
            }
        }
        // Gate new host texture creation / staging on commit reserve after
        // `mapped == 0` reclamation (`texture_slot_gone`) has run, and
        // before mirroring a slot to an unuploaded texture.
        if !first_upload && !rest(6, || crate::residency::admit_texture_pass(required)) {
            served = false;
            break;
        }
        // A slot that shows the texture by an earlier view of it (one
        // from another level) goes on doing so until the upload of what
        // the new one shows has run.
        let sync_bake = sync.is_some();
        let shows_other = !baking
            && !sync_bake
            && crate::resource::held_only()
            && rest(1, || heap.handle(index).is_some_and(|handle| host.texture_slot_shows_other(index, handle)));
        // A slot that shows nothing of it yet, or something else, shows it
        // when the upload has run too.
        let late = !shows_other
            && !baking
            && !sync_bake
            && crate::descriptor::host::show_after()
            && rest(1, || heap.handle(index).is_some_and(|handle| !host.texture_slot_made_from(index, handle)));
        let (view, upload_key) = timed(6, || {
            if sync_bake {
                match heap.handle(index).and_then(|handle| host.prepare_texture_slot(index, handle)) {
                    Some((view, key)) => (Some(view), Some(key)),
                    None => (None, None),
                }
            } else if shows_other || late {
                // The view read at the start of this slot's turn (read
                // again, the views' table was asked twice a slot).
                (held, held_key)
            } else {
                (heap.handle(index).and_then(|handle| host.mirror(index, handle, true)), None)
            }
        });
        let bake_key = if sync_bake { upload_key } else { None };
        // (`nothing`: the slot has nothing to bring up to date.)
        let at_once = |nothing: bool| {
            if (late || bake_key.is_some()) && let Some(handle) = heap.handle(index) {
                HEAP_TEXTURE_NOTHING[3].fetch_add(u64::from(nothing), Ordering::Relaxed);
                shown(0, || {
                    let _ = host.mirror(index, handle, true);
                });
            }
        };
        let placed = timed(6, || view.as_ref().and_then(crate::descriptor::host::placed_texture));
        if crate::residency::upload_refused() {
            served = false;
            break;
        }
        let resource = match placed.as_ref().or(view.as_ref()) {
            Some(&View::Shader(resource, _)) => resource as This,
            _ => {
                at_once(true);
                outcome(slot_outcome::NOTHING);
                HEAP_TEXTURE_NOTHING[1].fetch_add(1, Ordering::Relaxed);
                tells.tell(index, write, Told::Done(None));
                continue;
            }
        };
        // A view over a texture the host copied into takes its levels
        // from it first (`crate::texture::seed_later`).
        crate::texture::seed_pending(list, resource);
        let Ok(texture) = timed(5, || crate::resource::host_resource_for_upload(resource)) else {
            served = false;
            break;
        };
        if crate::residency::upload_refused() {
            served = false;
            break;
        }
        let title_fills = rest(6, || texture.is_some_and(crate::texture::title_written));
        if !title_fills {
            at_once(true);
            // a render target, a depth or unordered access texture: the host's own
            outcome(slot_outcome::NOTHING);
            HEAP_TEXTURE_NOTHING[2].fetch_add(1, Ordering::Relaxed);
            tells.tell(index, write, Told::Done(None));
            continue;
        }
        // A texture that has a staging buffer now is one draws read
        // through a table: they upload it, and check it at every
        // submission that samples it.
        let tabled = rest(6, || crate::texture::is_staged(resource));
        // The host copy holds these very bytes: nothing to upload.
        let first = match (&placed, &view) {
            (Some(_), Some(View::Placed(_, _, desc))) => crate::resource::first_mip(desc),
            _ => 0,
        };
        let same = !tabled && timed(2, || crate::texture::unchanged(resource, first));
        if same {
            HEAP_TEXTURES_SAME.fetch_add(1, Ordering::Relaxed);
            outcome(slot_outcome::SAME);
            if let (Some(sync), Some(key), Some(handle)) = (sync.as_deref_mut(), bake_key, heap.handle(index)) {
                if let Some(copy) = crate::resource::host_copy(resource) {
                    sync.keep.push(copy);
                }
                sync.publish.push((index, handle, key));
            } else {
                if shows_other && let Some(handle) = heap.handle(index) {
                    shown(2, || {
                        let _ = host.mirror(index, handle, true);
                    });
                }
                // Its bytes are in, or on the way there in a list before.
                if late && texture.is_some_and(crate::pool::fresh) && !crate::texture::ahead::there(resource) {
                    if let (Some(handle), Some(key)) = (heap.handle(index), upload_key) {
                        shown(1, || host.texture_slot_show_after(list, index, handle, key));
                    }
                } else {
                    at_once(false);
                }
            }
            let again = partly.map(|mapped| (frame + 1, mapped));
            let memory = rest(2, || {
                let memory = if again.is_none() && heap_recheck() { crate::texture::title_span(resource, first) } else { None };
                memory.map(|(at, len)| (at, len, crate::texture::fingerprint(at, len)))
            });
            tells.tell(index, write, match memory {
                Some((at, len, print)) => {
                    let (wait, looks) = first_look(at, again_in, looks_next);
                    Told::Recheck(frame + wait, (at, len), print, looks, frame)
                }
                None => Told::Done(again),
            });
            continue;
        }
        // The first upload of a texture no list has used: on a queue of
        // its own, and the slot shows it as soon as that has run.
        let ahead = if late && !tabled && texture.is_some_and(crate::pool::fresh) {
            rest(3, || {
                crate::texture::ahead::take(resource, first, there.filter(|_| partly.is_none()).unwrap_or(u64::MAX))
            })
        } else {
            None
        };
        if let Some(ahead) = &ahead {
            use crate::texture::ahead::Taken;
            let (Taken::New(job) | Taken::Known(job)) = ahead;
            rest(3, || {
                if let (Some(handle), Some(key)) = (heap.handle(index), upload_key) {
                    host.texture_slot_show_ahead(job, index, handle, key);
                }
                if let Taken::New(job) = ahead {
                    crate::texture::ahead::send(job);
                }
            });
        }
        if ahead.is_none() && crate::residency::upload_refused() {
            served = false;
            break;
        }
        let late = late && ahead.is_none();
        let _ = crate::residency::take_staging_deferred();
        if let Some(view) = &view
            && ahead.is_none()
        {
            // (What was found mapped of it a moment ago is not asked
            // again, unless the host copy may need more.)
            crate::texture::PICKING.set(Some(there.filter(|_| partly.is_none()).unwrap_or(u64::MAX)));
            timed(3, || readable(list, sampled.kind, view));
            crate::texture::PICKING.set(None);
        }
        // A failed or deferred staging allocation leaves this slot due.
        // Publishing it or marking it served would lose the only retry for
        // some materials.
        if ahead.is_none()
            && (crate::residency::take_staging_deferred() || crate::residency::upload_refused())
        {
            served = false;
            break;
        }
        if let (Some(sync), Some(key), Some(handle)) = (sync.as_deref_mut(), bake_key, heap.handle(index)) {
            if let Some(copy) = crate::resource::host_copy(resource) {
                sync.keep.push(copy);
            }
            sync.publish.push((index, handle, key));
        }
        if shows_other && let (Some(handle), Some(key)) = (heap.handle(index), upload_key) {
            shown(2, || host.texture_slot_flip(list, index, handle, key));
        }
        if late && let (Some(handle), Some(key)) = (heap.handle(index), upload_key) {
            shown(1, || host.texture_slot_show_after(list, index, handle, key));
        }
        #[cfg(feature = "diagnostics")]
        if crate::book::on()
            && let Some(texture) = texture.filter(|t| crate::pool::fresh(t))
        {
            use windows::core::Interface;
            let raw = texture.as_raw() as usize;
            let asked = crate::host::submissions();
            list.defer_host(move || {
                let (started, finished) = crate::host::submissions();
                crate::book::note(raw, || {
                    format!(
                        "; upload for slot {index} recorded at submissions {asked:?}, sent as submission {started} (finished {finished}) at {:.3} s",
                        crate::host::now_ms() as f64 / 1e3
                    )
                });
            });
        }
        // A texture view the host refuses removes the device: name it.
        static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !GONE.load(Ordering::Relaxed)
            && let Some(why) = rest(6, crate::descriptor::host::device_removed)
        {
            GONE.store(true, Ordering::Relaxed);
            let text: String = format!("{view:?}").chars().take(300).collect();
            tracing::error!(why, slot = index, "the host device went while textures picked by index were made ready; last: {text}");
            crate::host::log_removal_context();
            return false;
        }
        let (bytes, whole) = rest(5, || crate::texture::staged(resource, there.is_none())).unwrap_or((0, true));
        // Not all of it there: looked at again next frame, and from
        // then on as a slot with nothing new (a placed texture: until
        // more of it is mapped; a texture object at an address the
        // title mapped: again in 120 frames, as before).
        let again = match partly {
            Some(mapped) => Some((frame + 1, mapped)),
            None => (!whole).then_some((frame + 120, 0)),
        };
        if again.is_some() {
            HEAP_TEXTURES_PARTLY[1].fetch_add(1, Ordering::Relaxed);
        }
        if tabled {
            // Nothing was staged here, so nothing is counted or spent,
            // and the staging buffer stays: taking it away made the
            // next draw that reads the texture through a table stage,
            // detile and upload all of it once more.
            HEAP_TEXTURES_TABLED.fetch_add(1, Ordering::Relaxed);
            outcome(slot_outcome::TABLED);
            tells.tell(index, write, Told::Done(again));
            continue;
        }
        // Uploaded: the list holds the staging buffer until it has run;
        // a table read, or the next look at a texture not all mapped
        // yet, makes it anew. (Kept for those until now: every partly
        // streamed texture of the heap held a staging buffer of its full
        // size for good.)
        outcome(if ahead.is_some() { slot_outcome::AHEAD } else { slot_outcome::LISTED });
        let staged_fingerprint = rest(2, || {
            let memory = if again.is_none() && heap_recheck() { crate::texture::staged_memory(resource) } else { None };
            memory.map(|(at, len)| (at, len, crate::texture::fingerprint(at, len)))
        });
        rest(6, || crate::texture::unstage(resource));
        SPENT.fetch_add(bytes, Ordering::Relaxed);
        since_asked += bytes;
        if first_upload || (room && since_asked >= 32 << 20) {
            since_asked = 0;
            // The next first-upload check and its window use this same budget sample.
            (memory, room) = rest(6, || {
                let current = crate::host::host().and_then(|h| h.video_memory());
                (current, crate::resource::room(current))
            });
        }
        HEAP_TEXTURE_BYTES.fetch_add(bytes, Ordering::Relaxed);
        HEAP_TEXTURES.fetch_add(1, Ordering::Relaxed);
        tells.tell(index, write, match staged_fingerprint {
            // Whole and uploaded: looked at again (see above).
            Some((at, len, print)) => {
                let (wait, looks) = first_look(at, again_in, looks_next);
                Told::Recheck(frame + wait, (at, len), print, looks, frame)
            }
            None => Told::Done(again),
        });
    }
    // Told before anything after the loop looks at the queue.
    tells.flush();
    if sync.is_none() && baking && served {
        BAKE_SERVED.store(host.texture_news().0 + 1, Ordering::Relaxed);
    }
    let took = began.elapsed().as_nanos() as u64;
    HEAP_TEXTURE_NANOS[4].fetch_add(took, Ordering::Relaxed);
    HEAP_TEXTURE_PASSES[3 + kind].fetch_add(took, Ordering::Relaxed);
    if frame_pass && texspk_pass_ms().is_some() {
        PASS_FRAME_NANOS.fetch_add(took, Ordering::Relaxed);
    }
    served
}

/// For the frame listing, after a dropped dispatch's line: its group
/// counts and the compute root arguments it was recorded with (root
/// constants as hex dwords, root views with the title buffer they
/// point into). A program that does not translate has no bindings to
/// list; these say which memory it would have read and written (the
/// ray-tracing structure builder passes its buffers this way).
#[cfg(feature = "diagnostics")]
pub(super) fn list_dropped_roots(&self, groups: [u32; 3]) {
    crate::capture::op(0, || {
        use std::fmt::Write;
        let [x, y, z] = groups;
        let mut text = format!("  its roots ({x}x{y}x{z}):");
        for (slot, root) in self.compute.iter().enumerate() {
            match root {
                Root::None => {}
                Root::Table(a) => {
                    let _ = write!(text, " {slot}=table {a:#x}");
                }
                Root::Constants(v) => {
                    let _ = write!(text, " {slot}=constants {:x?}", &v[..v.len().min(48)]);
                }
                Root::View(a) => {
                    let _ = write!(text, " {slot}=view {a:#x}");
                    match crate::shadow::extent(*a) {
                        Some((start, len)) => {
                            let _ = write!(text, " in buffer {start:#x}+{len:#x}");
                        }
                        None => text.push_str(" in no buffer"),
                    }
                }
            }
        }
        text
    });
}

/// Runs a dispatch on the host.
pub(crate) fn dispatch(&mut self, list: &HostList, x: u32, y: u32, z: u32, flags: u32) {
    // It may write the arguments a window holds clamped.
    self.window = None;
    #[cfg(feature = "diagnostics")]
    if crate::pipeline::is_skipped(self.pipeline as This) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        crate::pipeline::note_drop(self.pipeline as This);
        return;
    }
    // The ray-tracing structure builder's stages run all or none.
    if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            crate::pipeline::note_why("a stage of the ray-tracing structure builder, which is off".to_owned());
            self.list_dropped_roots([x, y, z]);
        }
        return;
    }
    let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
        once!(
            pipeline = format_args!("{:#x}", self.pipeline),
            "a dispatch without a host pipeline dropped"
        );
        DROPPED.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            crate::pipeline::note_drop(self.pipeline as This);
            self.list_dropped_roots([x, y, z]);
        }
        return;
    };
    if !p.compute {
        once!("a dispatch with a graphics pipeline");
        return;
    }
    if self.sky_miss_left_out(p) {
        return;
    }
    if !self.bind(list, p, true) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        // A stage of the structure builder that cannot be bound is a
        // dropped stage: the others stop too.
        if crate::pipeline::is_builder(self.pipeline as This) {
            crate::pipeline::builder_rests("one of its dispatches could not be bound");
        }
        return;
    }
    #[cfg(feature = "diagnostics")]
    list.note_op(|| self.op_text(format!("dispatch {x}x{y}x{z}"), true));
    #[cfg(feature = "diagnostics")]
    if crate::pipeline::is_builder(self.pipeline as This) {
        crate::capture::op(list as *const _ as usize, || format!("builder {}", p.name));
        self.list_dropped_roots([x, y, z]);
    }
    // Counted in threads: whole groups of them, and the program is told
    // how many of the last one run, where it asks (its `bind` set that to
    // all of them).
    let size = (flags & THREAD_DIMENSIONS != 0 && thread_dimensions())
        .then(|| p.stages.first().and_then(|s| s.translated().threads))
        .flatten();
    let threads = [x, y, z];
    let [x, y, z] = size.map_or(threads, |size| dispatch_groups(threads, size));
    if size.is_some() {
        if !crate::pipeline::is_builder(self.pipeline as This) {
            once!(pipeline = p.name, "a dispatch counted in threads that is not the structure builder's");
        }
        if let Some((param, word)) = compute_word(p, victory_shader::emit::USER_DISPATCH_THREADS_X) {
            // SAFETY: an open list; the root signature has the word.
            unsafe { list.list.SetComputeRoot32BitConstant(param, threads[0], word) };
        }
    }
    note_defrag(p, Some(u64::from(x) * u64::from(y) * u64::from(z)));
    #[cfg(windows)]
    if crate::hwrt::requested()
        && let Some(s) = p.stages.first()
    {
        crate::hwrt::note_dispatch(&s.translated().host.ray_queries);
    }
    // SAFETY: an open list with everything set.
    unsafe { list.list.Dispatch(x, y, z) };
    p.trace_recorded();
    if crate::barstat::on() {
        let access = self.barstat_access(p, true);
        self.bar.dispatch(access, false);
    }
    self.buffers_written();
    DISPATCHED.fetch_add(1, Ordering::Relaxed);
    if let Some(role) = p.stages.first().and_then(|s| s.shader.ambient)
        && crate::ambient::on(role)
        && ![x, y, z].contains(&0)
        && self.ambient(list, p, role)
    {
        self.host_pipeline = 0;
        self.host_roots[1] = 0;
    }
    self.finish_depth_writes(list);
}

/// Which surfaces a dispatch of the reflections' miss program (`CS_RayMiss`) is of: its first
/// root constant (`crate::ambient::MISS_OPAQUE`, `MISS_ALPHA`, then water's); `u32::MAX` if unknown.
pub(super) fn miss_layer(&self, p: &HostPipeline) -> u32 {
    p.stages
        .first()
        .map(|s| s.translated())
        .and_then(|t| t.used.iter().find(|u| u.root == RootType::Constants))
        .and_then(|u| match self.roots_ref(true).get(usize::from(u.slot)) {
            Some(Root::Constants(c)) => c.first().copied(),
            _ => None,
        })
        .unwrap_or(u32::MAX)
}

/// Whether this dispatch of `p` is the reflections' miss program for opaque or transparent
/// surfaces, which is left out (`VICTORY_RAYMISS_KEEP=1`: run, as before). Without the
/// ray-tracing structures nearly every ray the screen-space march does not resolve reaches it,
/// and it gives each the sky's light: on floors seen at a grazing angle, a white grain the
/// title's denoiser cannot smooth (play session 2026-11-27, the house's parquet). Left out,
/// those rays keep what the screen-space passes found. Water's are kept: without them its
/// reflections hold earlier frames' bytes.
pub(super) fn sky_miss_left_out(&self, p: &HostPipeline) -> bool {
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let Some(stage) = p.stages.first().filter(|s| s.shader.ambient == Some(crate::ambient::Role::Miss)) else {
        return false;
    };
    if *KEEP.get_or_init(|| crate::switch::on("VICTORY_RAYMISS_KEEP")) {
        return false;
    }
    let layer = self.miss_layer(p);
    if layer == crate::ambient::MISS_ALPHA && stage.shader.hash == "06bb6e728c7c99bf"
        && victory_shader::emit::clear_glass_reflection_misses()
    {
        once!("initialising unresolved glass reflection samples to zero (VICTORY_GLASS_MISS_CLEAR=1)");
        return false;
    }
    matches!(layer, crate::ambient::MISS_OPAQUE | crate::ambient::MISS_ALPHA)
}

/// The stand-in for the indirect light after a dispatch of `p`
/// (`crate::ambient`). Whether it recorded anything.
pub(super) fn ambient(&self, list: &HostList, p: &HostPipeline, role: crate::ambient::Role) -> bool {
    use crate::ambient::{AIR, DEPTH, LIGHT, MISS_DEPTH, MISS_LIGHT, MissNote, RADIANCE, Role, Views};
    let Some(t) = p.stages.first().map(|s| s.translated()) else {
        return false;
    };
    // Which surfaces the miss program's rays are of (its first root
    // constant): water's reflections are left as they are (the depth
    // here is of what lies under it).
    let layer = match role {
        Role::Miss => self.miss_layer(p),
        _ => 0,
    };
    // The alpha layer only with VICTORY_AMBIENT_SPECULAR_ALPHA=1: its pixels
    // are of transparent surfaces (glass, foam, wakes on water) and the
    // depth read is the opaque one behind them; outdoors on water that is
    // the bottom, the reflected direction is wrong and the estimate dark
    // (play session 2026-11-27: dark patches on the water around a boat).
    // On again by default (2026-11-27): those dark patches were water tiles the tile
    // list had dropped (`VICTORY_LOOPS_WAVE`), not this; without it glass in a dark room
    // mirrors the bright sky (run fix2, spectacles 75 s into the opening). `=0`: off.
    let alpha_too = !std::env::var("VICTORY_AMBIENT_SPECULAR_ALPHA").is_ok_and(|v| v.trim() == "0");
    if role == Role::Miss
        && !(layer == crate::ambient::MISS_OPAQUE || (alpha_too && layer == crate::ambient::MISS_ALPHA))
    {
        crate::ambient::note_miss(MissNote::Water);
        return false;
    }
    let Some(heap) = (self.heaps[0] != 0).then(|| crate::descriptor::heap(self.heaps[0] as This).host()).flatten()
    else {
        return false;
    };
    // The title resources of the shader views found, by their handle: the
    // depth the pass reads is made readable before it runs (it may still
    // be in the depth-read state the title's draws left it in).
    let found_views: std::cell::RefCell<Vec<(u64, usize)>> = std::cell::RefCell::default();
    let entry = |kind: ResourceType, (slot, offset): (u8, u32)| {
        t.used.iter().find(|u| {
            u.kind == kind && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
        })?;
        let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
            return None;
        };
        // A view of a texture the title placed in its memory is a placed
        // record; its host texture is the one placed_texture names (run
        // final-3: the miss program's depth and most of its textures).
        let view = crate::descriptor::view(table + u64::from(offset) * 4)?;
        let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
        let resource = match view {
            View::Shader(r, _) | View::Unordered(r, ..) => r,
            _ => return None,
        };
        let start = match self.ambient_tables.iter().find(|m| m.0 == slot) {
            Some(m) => m.1,
            None => self.user_value(true, slot, RootType::Table, 0),
        };
        let host = crate::resource::host_resource(resource as This)?;
        // SAFETY: a live resource.
        let desc = unsafe { host.GetDesc() };
        let handle = heap.gpu_handle((start + offset * 4) / 32);
        if kind == ResourceType::Srv {
            found_views.borrow_mut().push((handle.ptr, resource));
        }
        Some((desc, handle))
    };
    let at = match role {
        Role::Resolve => LIGHT,
        Role::Radiance => RADIANCE,
        Role::Air => AIR,
        Role::Miss => MISS_LIGHT,
    };
    // Variants of the miss program bind the rays' image and the depth at
    // other places of their tables than the one found first (run
    // final-1: 416 of 472 dispatches had "other tables"): where the
    // usual place has none, the first table entry of that kind that
    // fits (a 2D R11G11B10 image; a 2D 32-bit depth at least its size).
    // A depth-stencil texture's view of its stencil plane (formats
    // X32_TYPELESS_G8X24_UINT, X24_TYPELESS_G8_UINT, or a 2D view of plane
    // 1) is no depth: the estimate made of it puts every point far away
    // with its normal to the camera (flat floors). Seen in the capture
    // haze2: after the _ReflectiveCaustics variant 34fb51b8a0312e82 the
    // place (0,464) named #6481's stencil plane.
    // (The description's words are D3D12_SHADER_RESOURCE_VIEW_DESC's: its
    // union starts at word 4, so a 2D view's plane is word 6; word 5 is
    // its levels, which run final-3 mistook for the plane.)
    fn stencil_view(view: Option<View>) -> bool {
        let view = view.map(|v| crate::descriptor::host::placed_texture(&v).unwrap_or(v));
        match view {
            Some(View::Shader(_, Some(d))) => {
                matches!(crate::resource::pc_format(d[0]), 22 | 47) || (d[1] == 4 && d[6] == 1)
            }
            _ => false,
        }
    }
    let stencil_at = |(slot, offset): (u8, u32)| {
        let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
            return false;
        };
        stencil_view(crate::descriptor::view(table + u64::from(offset) * 4))
    };
    let depth_like = |d: &D3D12_RESOURCE_DESC| {
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
            DXGI_FORMAT_R24G8_TYPELESS, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
        };
        d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
            && matches!(
                d.Format,
                DXGI_FORMAT_R32_TYPELESS
                    | DXGI_FORMAT_D32_FLOAT
                    | DXGI_FORMAT_R32G8X24_TYPELESS
                    | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                    | DXGI_FORMAT_R24G8_TYPELESS
                    | DXGI_FORMAT_D24_UNORM_S8_UINT
            )
    };
    let scan = |kind: ResourceType, fits: &dyn Fn(&D3D12_RESOURCE_DESC) -> bool| {
        t.used
            .iter()
            .filter(|u| u.kind == kind && u.root == RootType::Table)
            .filter(|u| kind != ResourceType::Srv || !stencil_at((u.slot, u.table_offset_dwords)))
            .filter_map(|u| entry(kind, (u.slot, u.table_offset_dwords)))
            .find(|(desc, _)| fits(desc))
    };
    let image = match role {
        Role::Miss => entry(ResourceType::Uav, at).or_else(|| {
            scan(ResourceType::Uav, &|d| {
                d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && d.Format.0 == 26
            })
        }),
        _ => entry(ResourceType::Uav, at),
    };
    // The optional neutral probe pass has no depth dependency. It has
    // its own root signature and must also work when real depth exists.
    let neutral_view = || {
        let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(at.0)) else { return false };
        let Some(view) = crate::descriptor::view(table + u64::from(at.1) * 4) else { return false };
        match crate::descriptor::host::placed_texture(&view).unwrap_or(view) {
            View::Unordered(_, _, words) => crate::ambient::neutral_uav(words.as_ref()),
            _ => false,
        }
    };
    if role == Role::Resolve && crate::ambient::neutral_level().is_some() && neutral_view()
        && let Some((desc, handle)) = image.as_ref()
        && crate::ambient::neutral_after(list, role, desc, *handle)
    {
        return true;
    }
    let usual_depth = |at: (u8, u32)| {
        if stencil_at(at) {
            static STENCIL: AtomicU64 = AtomicU64::new(0);
            if STENCIL.fetch_add(1, Ordering::Relaxed) == 0 {
                tracing::info!(?role, ?at, "stand-in: the depth place names a stencil plane; another depth view of the tables is taken (counted once)");
            }
            None
        } else {
            entry(ResourceType::Srv, at)
        }
    };
    let depth = match role {
        Role::Resolve => usual_depth(DEPTH).or_else(|| {
            let size = image.as_ref().map(|(d, _)| (d.Width, d.Height));
            scan(ResourceType::Srv, &|d| depth_like(d) && size == Some((d.Width, d.Height)))
        }),
        Role::Miss => usual_depth(MISS_DEPTH)
            .filter(|(d, _)| {
                image.as_ref().is_some_and(|(i, _)| {
                    d.Width.abs_diff(i.Width * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(i.Height) * 2) <= 1
                })
            })
            .or_else(|| {
            let half = image.as_ref().map(|(d, _)| (d.Width, d.Height));
            // The picture's depth: twice the rays' image each way (run
            // final-4: a looser match took another depth texture, which the
            // size check then refused, "another image").
            scan(ResourceType::Srv, &|d| {
                use windows::Win32::Graphics::Dxgi::Common::{
                    DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                    DXGI_FORMAT_R32G8X24_TYPELESS,
                };
                depth_like(d)
                    && matches!(
                        d.Format,
                        DXGI_FORMAT_R32_TYPELESS
                            | DXGI_FORMAT_D32_FLOAT
                            | DXGI_FORMAT_R32G8X24_TYPELESS
                            | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                    )
                    && half.is_some_and(|(w, h)| {
                        d.Width.abs_diff(w * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1
                    })
            })
        })
        .or_else(|| {
            // In the opening's cutscenes the miss program's own places hold no depth of
            // the picture (its usual place a 1x1 texture; run loops1: no stand-in for 80 s,
            // reflections of the bright sky in dark rooms and on eyes). The picture's
            // depth is still in the frame's table, at a place this program does not read
            // (capture haze2: place 752 of table 0, the depth plane of the depth-stencil
            // target; place 448 its stencil plane). So: every place of that table, the
            // depth-stencil target's depth plane first, then any 32-bit depth of that size.
            use windows::Win32::Graphics::Dxgi::Common::{
                DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                DXGI_FORMAT_R32G8X24_TYPELESS,
            };
            let (w, h) = image.as_ref().map(|(d, _)| (d.Width, d.Height))?;
            let Some(Root::Table(table)) = self.roots_ref(true).first() else { return None };
            let start = match self.ambient_tables.iter().find(|m| m.0 == 0) {
                Some(m) => m.1,
                None => self.user_value(true, 0, RootType::Table, 0),
            };
            let mut plain = None;
            for offset in (0..1600u32).step_by(8) {
                let Some(view) = crate::descriptor::view(table + u64::from(offset) * 4) else { continue };
                if stencil_view(Some(view.clone())) {
                    continue;
                }
                let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
                let View::Shader(resource, _) = view else { continue };
                let Some(host) = crate::resource::host_resource(resource as This) else { continue };
                // SAFETY: a live resource.
                let d = unsafe { host.GetDesc() };
                let fits = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                    && d.Width.abs_diff(w * 2) <= 1
                    && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1;
                if !fits {
                    continue;
                }
                let found = (d, heap.gpu_handle((start + offset * 4) / 32));
                found_views.borrow_mut().push((found.1.ptr, resource));
                match d.Format {
                    DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => {
                        static WIDE: AtomicU64 = AtomicU64::new(0);
                        if WIDE.fetch_add(1, Ordering::Relaxed) == 0 {
                            tracing::info!(offset, "reflections stand-in: the picture's depth taken from the frame's table, a place the miss program does not read (counted once)");
                        }
                        return Some(found);
                    }
                    DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT if plain.is_none() => plain = Some(found),
                    _ => {}
                }
            }
            plain
        }),
        Role::Radiance | Role::Air => image,
    };
    // The rays' image alone, for a miss program whose tables hold no depth
    // of the picture (`crate::ambient::without_depth`).
    let without_depth = |of: &D3D12_RESOURCE_DESC, image: D3D12_GPU_DESCRIPTOR_HANDLE| {
        role == Role::Miss
            && of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
            && of.Format.0 == 26
            && crate::ambient::without_depth(list, &Views {
                image,
                depth: image,
                size: [of.Width as u32, of.Height],
                slices: 1,
                depth_size: [of.Width as u32, of.Height],
            })
    };
    let (Some((of, image)), Some((seen, depth))) = (image, depth) else {
        once!(?role, "no stand-in for the indirect light: other tables");
        // With the image and no depth: the light around, without a
        // direction, if that is asked for.
        let bound = image.is_some_and(|(of, image)| without_depth(&of, image));
        if role == Role::Miss {
            crate::ambient::note_miss(if bound { MissNote::Bound } else { MissNote::NotReady });
            // Once per program: what its tables hold, so one run names
            // the place of the rays' image and of the depth.
            static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            if seen.len() < 16 && !seen.contains(&p.name) {
                seen.push(p.name.clone());
                let held: Vec<String> = t
                    .used
                    .iter()
                    .filter(|u| u.root == RootType::Table && matches!(u.kind, ResourceType::Uav | ResourceType::Srv))
                    .map(|u| {
                        let at = (u.slot, u.table_offset_dwords);
                        match entry(u.kind, at) {
                            Some((d, _)) => format!(
                                "{:?}{:?} {}x{} f{} dim{}{}",
                                u.kind,
                                at,
                                d.Width,
                                d.Height,
                                d.Format.0,
                                d.Dimension.0,
                                if stencil_at(at) { " stencil" } else { "" }
                            ),
                            None => format!("{:?}{:?} -", u.kind, at),
                        }
                    })
                    .collect();
                tracing::info!(program = %p.name, tables = %held.join("; "), "reflections stand-in: a miss program whose rays' image or depth was not found");
            }
        }
        return bound;
    };
    // (R32_UINT holding R9G9B9E5; R11G11B10_FLOAT.)
    let format = if role == Role::Resolve { 42 } else { 26 };
    let volume = of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    // The miss program's image is of half the picture's size, its depth
    // (32-bit) of the whole.
    let sizes = match role {
        Role::Miss => {
            use windows::Win32::Graphics::Dxgi::Common::{
                DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_FLOAT,
                DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
            };
            matches!(
                seen.Format,
                DXGI_FORMAT_R32_TYPELESS
                    | DXGI_FORMAT_R32_FLOAT
                    | DXGI_FORMAT_D32_FLOAT
                    | DXGI_FORMAT_R32G8X24_TYPELESS
                    | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
            ) && seen.Width >= of.Width
                && seen.Height >= of.Height
                && seen.Width <= of.Width * 4
        }
        _ => (seen.Width, seen.Height) == (of.Width, of.Height),
    };
    if of.Format.0 != format || !sizes || volume != (role == Role::Air) {
        once!(?role, format = of.Format.0, "no stand-in for the indirect light: another image");
        // The image is the rays', the depth found is not the picture's.
        if without_depth(&of, image) {
            crate::ambient::note_miss(MissNote::Bound);
            return true;
        }
        if role == Role::Miss {
            crate::ambient::note_miss(MissNote::NotReady);
        }
        return false;
    }
    // The depth the pass reads (Resolve and Miss; Radiance and Air read
    // none): a shader resource, and still depth-read for the title's
    // draws that test it (D3D12 debug layer message 538 otherwise). A
    // texture that is no depth target takes the shader states only.
    let depth_title = found_views.borrow().iter().find(|(h, _)| *h == depth.ptr).map(|&(_, r)| r);
    if let Some(resource) = depth_title {
        let state = if seen.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL) {
            DEPTH_READ | SHADER_RESOURCE
        } else {
            SHADER_RESOURCE
        };
        crate::list::ensure_state(list, resource as This, state);
    }
    let ran = crate::ambient::after(list, role, &Views {
        image,
        depth,
        size: [of.Width as u32, of.Height],
        slices: u32::from(of.DepthOrArraySize),
        depth_size: [seen.Width as u32, seen.Height],
    });
    if ran && role == Role::Miss {
        crate::ambient::note_miss(MissNote::Ran(layer));
    }
    ran
}

/// What a draw or dispatch runs, for the device-removed report
/// (diagnostics): the pipeline, then per stage the user data it gets
/// (with the view at that heap index, if one is), the host addresses
/// of its root views and the views its tables name.
#[cfg(feature = "diagnostics")]
pub(super) fn op_text(&self, kind: String, compute: bool) -> String {
    use std::fmt::Write;
    let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
        return kind;
    };
    let mut text = format!("{kind} {}", p.name);
    // What it draws into (a dispatch writes through its views below).
    if !compute {
        let described = |t: usize| {
            crate::resource::host_made(t as This).map(|r| {
                // SAFETY: a live resource.
                let d = unsafe { r.GetDesc() };
                format!("{t:#x} {}x{} f{}", d.Width, d.Height, d.Format.0)
            })
        };
        let targets: Vec<String> = self.targets.iter().filter_map(|&t| described(t)).collect();
        let _ = write!(text, " targets {targets:?} depth {:?} state [{}]", described(self.depth), p.state);
        // The title's scissor and viewport at this draw (the first of
        // each): the title draws what it sees through a
        // portal (a window, from inside a room) under the portal's
        // rectangle, and the listing did not say which draws those are.
        if let Some(r) = self.scissors.first() {
            let _ = write!(text, " scissor [{} {} {} {}]", r.left, r.top, r.right, r.bottom);
        }
        if let Some(v) = self.viewports.first() {
            let _ = write!(
                text,
                " viewport [{} {} {} {} depth {}..{}]",
                v.TopLeftX, v.TopLeftY, v.Width, v.Height, v.MinDepth, v.MaxDepth
            );
        }
    }
    let views = (self.heaps[0] != 0)
        .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
        .flatten();
    for stage in &p.stages {
        let t = stage.translated();
        let _ = write!(text, " | {}:", stage.shader.hash);
        for u in &t.host.user_data {
            let v = match u.root {
                RootType::Other(kind) => self.host_word(compute, kind, u.slot, u.dword, None),
                _ => self.user_value(compute, u.slot, u.root, u.dword),
            };
            let _ = write!(text, " u{}={v:#x}", u.index);
            let index = if u.root == RootType::Table { v / 32 } else { v };
            if let Some(slot) = views.and_then(|h| h.describe_slot(index)) {
                let _ = write!(text, " [heap {index}: {slot}]");
            }
        }
        for (&RootViewBinding { slot, .. }, is_cbv) in stage
            .root_cbvs
            .iter()
            .map(|b| (b, true))
            .chain(stage.root_srvs.iter().chain(&stage.root_uavs).map(|b| (b, false)))
        {
            if let Some(Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) {
                let host = if is_cbv {
                    match crate::shadow::find_root_cbv(*address) {
                        Some(crate::shadow::RootCbv::Shadow(s)) => Some((s.gpu(*address), s.root_left(*address))),
                        _ => None,
                    }
                } else {
                    crate::shadow::find(*address, 1).map(|s| (s.gpu(*address), s.root_left(*address)))
                };
                let _ = write!(text, " root{slot}={address:#x} host {host:#x?}");
            }
        }
    }
    let _ = write!(text, " tables {:?}", self.reads(compute));
    if !compute && !list_slots().is_empty() {
        text.push_str(&self.slots_text());
    }
    text
}
}
