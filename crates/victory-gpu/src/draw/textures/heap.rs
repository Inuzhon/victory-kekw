use super::*;
use crate::descriptor::host::Checked;

mod prepare;

use prepare::*;


impl State {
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
pub(crate) fn heap_textures(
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
    let Prepared { due, known, kind, sampled, span, bytes_at_most, began, most } = prepare(
        host, heap, frame, room, baking, catchup, pressured, required, asked, per_frame, vram_budget, SPENT.load(Ordering::Relaxed), frame_pass,
        entered,
    );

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
}
