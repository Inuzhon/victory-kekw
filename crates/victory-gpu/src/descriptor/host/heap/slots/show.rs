use super::*;

impl HostHeap {
pub(crate) fn texture_views_remade(&self) -> usize {
    if self.sampler {
        return 0;
    }
    {
        let mut after = RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner());
        if !after.is_empty() {
            let finished = crate::host::submissions().1;
            let mut now = RESHOWN.lock().unwrap_or_else(|e| e.into_inner());
            after.retain(|&(at, start)| {
                if at <= finished {
                    now.push(start);
                }
                at > finished
            });
        }
    }
    let starts = std::mem::take(&mut *RESHOWN.lock().unwrap_or_else(|e| e.into_inner()));
    if starts.is_empty() {
        return 0;
    }
    let slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
    };
    let mut remade = 0;
    for slot in slots {
        let _made = self.made.lock(slot);
        let Some(key) = self.made.get(slot).filter(|&key| key != 0) else {
            continue;
        };
        let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
            continue;
        };
        #[cfg(feature = "diagnostics")]
        let before = self.before_slot_publish(slot, key);
        if let Some(kept) = make(&view, self.at(slot)) {
            self.put(slot);
            self.keep(slot, kept);
            #[cfg(feature = "diagnostics")]
            self.after_slot_publish(slot, before, [0, key], "reshow", 0);
            remade += 1;
        }
    }
    remade
}

/// The memory of the texture title slot `index` views is not mapped
/// (any more): a host slot made from it becomes null again, so that
/// the host copy can be let go (`crate::resource::let_go_idle`; a slot
/// keeps what it views). True if the slot was made.
///
/// Not at the first look: a title that moves a texture in its streaming
/// memory unmaps it before it maps it again, and what was shown went
/// black for the pictures in between (session play-1125-0127: faces,
/// books, posters and sleeves for 0.3 to 2 s). Only when it is still
/// away `AWAY_MS` after it was first found away
/// (`VICTORY_TEXTURE_AWAY_MS`; 0: at once, as before).
pub(crate) fn texture_slot_gone(&self, index: u32) -> bool {
    const AWAY_MS: u64 = 3000;
    static WAIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let wait = *WAIT.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_AWAY_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(AWAY_MS)
    });
    let _made = self.made.lock(index);
    let Some(key) = self.made.get(index).filter(|&key| key != 0) else {
        return false;
    };
    let now = crate::host::now_ms();
    {
        let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
        match away.get(&index) {
            Some(&(was, since)) if was == key && now.saturating_sub(since) < wait => return false,
            Some(&(was, _)) if was == key => {
                away.remove(&index);
            }
            _ if wait == 0 => {}
            _ => {
                away.insert(index, (key, now));
                return false;
            }
        }
    }
    if gone_neutral_on() {
        self.unmake_neutral(index);
        self.gone_slots.lock().unwrap_or_else(|e| e.into_inner()).insert(index);
        GONE_NEUTRAL[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    } else {
        self.unmake(index, "stream_gone");
    }
    STALE[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    true
}

/// Whether host slot `index` shows the placed texture the title's record
/// at `handle` views, by an earlier view of it.
pub(crate) fn texture_slot_shows_other(&self, index: u32, handle: u64) -> bool {
    let key = record_key(handle);
    let Some(shown) = self.made.get(index) else {
        return false;
    };
    if key == 0 || shown == 0 || shown == key {
        return false;
    }
    let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
    matches!((view(shown), view(key)), (Some(a), Some(b)) if same_placed_texture(&a, &b))
}

/// Slot `index` is made from the record `key` at `handle`
/// when `list`, which holds the upload of what that view shows, has run:
/// until then it shows what it showed. (Made at once, the frames on the
/// card read the new view before its levels were filled.)
pub(crate) fn texture_slot_flip(&self, list: &crate::host::HostList, index: u32, handle: u64, key: u64) {
    self.flip(list, index, handle, key, None);
}

/// The same of a slot that shows nothing of the texture the record at
/// `handle` views, or something else: until then it shows the neutral
/// texture ([`show_after`]).
pub(crate) fn texture_slot_show_after(&self, list: &crate::host::HostList, index: u32, handle: u64, key: u64) {
    if self.show_later(index, handle, key, "show_after_wait") {
        self.flip(list, index, handle, key, Some(crate::frame::current()));
    }
}

/// What slot `index` shows until the uploaded record `key` is shown.
/// A changed record leaves the slot and its pending work alone.
pub(crate) fn show_later(&self, index: u32, handle: u64, key: u64, reason: &'static str) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let view = view_at(key as u32, (key >> 32) as u32);
    let (true, Some(view)) = (key != 0, view) else {
        return false;
    };
    let stale = {
        let _made = self.made.lock(index);
        let Some(shown) = self.made.get(index) else {
            return false;
        };
        if shown == key || record_key(handle) != key {
            return false;
        }
        // Capture the write cycle before this stage marks the texture
        // seen. That bookkeeping can advance the state for the same key.
        let stage = if keep_visible_mips() && !self.sampler {
            let state = self.visible_mip_state(index);
            match reason {
                "show_ahead_wait" => Some(MipKeepStage::Ahead(state)),
                "show_after_wait" => Some(MipKeepStage::After(state)),
                _ => None,
            }
        } else {
            None
        };
        // (As `mirror`.)
        let stale = self.note_buffer(index, Some(&view), true);
        let old = view_at(shown as u32, (shown >> 32) as u32);
        let replaced_texture = streaming::active() && is_texture_view(&view)
            && old.as_ref().is_some_and(is_texture_view);
        let kept = old.is_some_and(|old| {
            if let Some(stage) = stage {
                self.keep_delayed_visible_mips(index, handle, [shown, key], &old, &view, stage)
            } else {
                kept_meanwhile(&old, &view)
            }
        });
        if replaced_texture {
            streaming::add(if kept { Count::TextureHeld } else { Count::TexturePlaceholder }, 1);
        }
        if shown == 0 || !kept {
            #[cfg(feature = "diagnostics")]
            let before = self.before_slot_publish(index, shown);
            #[cfg(feature = "diagnostics")]
            note_before(index, shown, "neutral");
            self.quick_is(index, 0);
            self.made.set(index, 0);
            let kept = neutral_for(&view, self.at(index));
            self.put(index);
            self.clear_twin(index);
            LATE[3].fetch_add(u64::from(kept.is_some()), Relaxed);
            self.keep(index, kept);
            #[cfg(feature = "diagnostics")]
            self.after_slot_publish(index, before, [handle, key], reason, 0);
        }
        stale
    };
    self.unmake_stale(index, stale);
    true
}

/// [`HostHeap::texture_slot_show_after`] of a texture whose upload `job`
/// makes: shown when that has run.
pub(crate) fn texture_slot_show_ahead(&self, job: &crate::texture::ahead::Job, index: u32, handle: u64, key: u64) {
    if !self.show_later(index, handle, key, "show_ahead_wait") {
        return;
    }
    let heap = std::ptr::from_ref(self) as usize;
    let late = Some(crate::frame::current());
    job.then(move || {
        let flip = Flip { after: 0, heap, index, handle, key, late };
        FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
    });
}

/// [`HostHeap::mirror`] of a slot whose table a draw read: a texture made
/// a moment ago is shown after the draw's list ([`show_after`]; the draw
/// reads the table's dynamic slots).
pub(crate) fn mirror_after(&self, list: &crate::host::HostList, index: u32, handle: u64) {
    if show_after()
        && !crate::texture::BAKING.get()
        && index < self.count
        && !self.texture_slot_made_from(index, handle)
        && let Some((view, key)) = self.prepare_texture_slot(index, handle)
        && let Some(View::Shader(resource, _)) = placed_texture(&view).or(Some(view))
        && crate::resource::buffer_bytes(resource as crate::object::This).is_none()
        && crate::resource::host_resource(resource as crate::object::This).is_some_and(crate::pool::fresh)
        && !crate::texture::ahead::there(resource as crate::object::This)
    {
        return self.texture_slot_show_after(list, index, handle, key);
    }
    self.mirror(index, handle, true);
}

pub(crate) fn flip(&self, list: &crate::host::HostList, index: u32, handle: u64, key: u64, late: Option<u64>) {
    use std::sync::atomic::Ordering::{Relaxed, Release};
    let heap = std::ptr::from_ref(self) as usize;
    let id = NEXT_PENDING_FLIP.fetch_add(1, Relaxed);
    let origin = (std::ptr::from_ref(list) as usize, list.epoch());
    {
        let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        pending.push(PendingListFlip {
            id,
            origin,
            flip: Flip { after: 0, heap, index, handle, key, late },
        });
        PENDING_LIST_COUNT.store(pending.len(), Release);
    }
    struct PendingGuard(u64);
    impl PendingGuard {
        fn id(&self) -> u64 {
            self.0
        }
    }
    impl Drop for PendingGuard {
        fn drop(&mut self) {
            remove_pending_list_flip(self.0);
        }
    }
    let guard = PendingGuard(id);
    list.defer_host(move || {
        // Call a `&self` method so Rust 2021+ moves the whole `guard`
        // into this closure rather than copying `guard.0` and dropping
        // `guard` immediately at the end of `flip()`.
        let Some(mut flip) = take_pending_list_flip(guard.id()) else {
            return;
        };
        flip.after = crate::host::submissions().0;
        FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
    });
}

/// Whether any deferred slot flip or view remake for this heap requires
/// settling in-flight GPU submissions before exposing real textures to a
/// one-shot decoration bake draw.
pub(crate) fn needs_gpu_settle_for_bake(&self) -> bool {
    let own = std::ptr::from_ref(self) as usize;
    let finished = crate::host::submissions().1;
    if PENDING_LIST_COUNT.load(std::sync::atomic::Ordering::Acquire) > 0 {
        let pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        if pending.iter().any(|p| p.flip.heap == own) {
            return true;
        }
    }
    {
        let flips = FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        if flips.iter().any(|f| f.heap == own && f.after > finished) {
            return true;
        }
    }
    let after = RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner());
    after.iter().any(|&(at, _)| at > finished)
}

/// Drains deferred flips still sitting in unsubmitted command lists for
/// this heap so a decoration bake can mirror them out of `neutral()`.
/// Entries that cannot be promoted yet (unmapped memory or deferred
/// staging) must be returned via [`HostHeap::restore_pending_list_flip`].
pub(crate) fn take_pending_list_flips(&self) -> Vec<PendingListFlip> {
    if PENDING_LIST_COUNT.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return Vec::new();
    }
    let own = std::ptr::from_ref(self) as usize;
    let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
    let (mine, rest): (Vec<PendingListFlip>, Vec<PendingListFlip>) =
        pending.drain(..).partition(|p| p.flip.heap == own);
    *pending = rest;
    PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    mine
}

/// Re-queues an unpromoted deferred flip drained by
/// [`HostHeap::take_pending_list_flips`] so its originating command list
/// still flips it out of `neutral()` once submitted.
pub(crate) fn restore_pending_list_flip(&self, item: PendingListFlip) {
    let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
    pending.push(item);
    PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
}

/// Whether title descriptor slot `handle` still holds record `key`.
pub(crate) fn slot_still_at(&self, handle: u64, key: u64) -> bool {
    key != 0 && record_key(handle) == key
}

/// Reads one record for both preparing an upload and publishing its view.
/// The key identifies that upload even if the title later rewrites `handle`.
pub(crate) fn prepare_texture_slot(&self, index: u32, handle: u64) -> Option<(View, u64)> {
    if index >= self.count {
        return None;
    }
    let key = record_key(handle);
    let view = (key != 0).then(|| view_at(key as u32, (key >> 32) as u32)).flatten()?;
    Some((view, key))
}

/// Exposes the real host descriptor for slot `index` after its synchronous
/// bake upload has completed on the GPU, updating `Spans`/stride tracking
/// without re-queuing the slot in `TextureQueue`.
pub(crate) fn publish_uploaded_slot(&self, index: u32, handle: u64, key: u64) -> bool {
    if index >= self.count || key == 0 {
        return false;
    }
    let (published, stale) = {
        let _made = self.made.lock(index);
        let shown = self.made.get(index);
        if shown == Some(key) {
            return false;
        }
        if record_key(handle) != key {
            return false;
        }
        let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
            return false;
        };
        let stale = self.note_buffer(index, Some(&view), true);
        #[cfg(feature = "diagnostics")]
        let before = self.before_slot_publish(index, shown.unwrap_or(0));
        if let Some(kept) = make(&view, self.at(index)) {
            self.put(index);
            self.quick_is(index, 0);
            self.clear_twin(index);
            self.made.set(index, key);
            self.keep(index, kept);
            #[cfg(feature = "diagnostics")]
            self.after_slot_publish(index, before, [handle, key], "upload_publish", 0);
            (true, stale)
        } else {
            (false, stale)
        }
    };
    self.unmake_stale(index, stale);
    published
}

/// Makes the slots whose new view's upload has run
/// ([`HostHeap::texture_slot_flip`]); returns how many.
pub(crate) fn texture_slots_flip(&self) -> usize {
    use std::sync::atomic::Ordering::Relaxed;
    let finished = crate::host::submissions().1;
    let ready: Vec<Flip> = {
        let mut flips = FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        if flips.is_empty() {
            return 0;
        }
        let own = std::ptr::from_ref(self) as usize;
        let (ready, wait): (Vec<Flip>, Vec<Flip>) =
            flips.drain(..).partition(|f| f.after <= finished && f.heap == own);
        *flips = wait;
        ready
    };
    #[cfg(feature = "tracy")]
    let _zone = (!ready.is_empty()).then(|| victory_trace::tracy_zone!("Textures publish delayed bindings"));
    // Held back by `show_new_later`: no longer once flipped.
    {
        let mut pending = NEW_PENDING.lock().unwrap_or_else(|e| e.into_inner());
        if !pending.is_empty() {
            for f in &ready {
                pending.remove(&(f.heap, f.index, f.key));
            }
        }
    }
    let mut flipped = 0;
    let mut late_flipped = 0;
    for f in ready {
        let _made = self.made.lock(f.index);
        let Some(shown) = self.made.get(f.index) else {
            continue;
        };
        if shown == f.key {
            continue;
        }
        // Written again since, or made null: that write is in the queue.
        // (A slot shown late is null until now.)
        let view = view_at(f.key as u32, (f.key >> 32) as u32);
        let there = shown != 0 || f.late.is_some();
        let (true, true, Some(view)) = (f.key != 0 && record_key(f.handle) == f.key, there, view) else {
            FLIPPED[1].fetch_add(1, Relaxed);
            LATE[4].fetch_add(u64::from(f.late.is_some()), Relaxed);
            continue;
        };
        // Its memory went meanwhile: the texture pass finds that.
        if f.late.is_some()
            && let View::Placed(_, resource, desc) = &view
        {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let len = crate::resource::placed_bytes(resource).unwrap_or(1);
            if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                LATE[4].fetch_add(1, Relaxed);
                continue;
            }
        }
        #[cfg(feature = "diagnostics")]
        let before = self.before_slot_publish(f.index, shown);
        if let Some(kept) = make(&view, self.at(f.index)) {
            #[cfg(feature = "diagnostics")]
            note_before(f.index, shown, if f.late.is_some() { "shown after its upload" } else { "flip" });
            self.put(f.index);
            #[cfg(feature = "diagnostics")]
            let was = shown;
            self.quick_is(f.index, 0);
            self.made.set(f.index, f.key);
            self.keep(f.index, kept);
            #[cfg(feature = "diagnostics")]
            self.after_slot_publish(f.index, before, [f.handle, f.key],
                if f.late.is_some() { "late_flip" } else { "flip" }, f.after);
            #[cfg(feature = "diagnostics")]
            if f.late.is_some() && was != 0 {
                same_bytes(was, f.key);
            }
            if let Some(since) = f.late {
                late_flipped += 1;
                let frames = crate::frame::current().saturating_sub(since);
                streaming::texture_published(f.index, frames);
                let n = LATE[0].fetch_add(1, Relaxed) + 1;
                let all = LATE[1].fetch_add(frames, Relaxed) + frames;
                let most = LATE[2].fetch_max(frames, Relaxed).max(frames);
                if n == 1 || n.is_multiple_of(5000) {
                    tracing::info!(
                        "slots shown after their texture's upload (VICTORY_SHOW_AFTER=1), since the start: {n}, {:.2} frames after they were asked for, the longest {most}; the neutral texture meanwhile in {}; {} not shown any more by then",
                        all as f64 / n as f64,
                        LATE[3].load(Relaxed),
                        LATE[4].load(Relaxed)
                    );
                }
            } else {
                flipped += 1;
            }
        }
    }
    FLIPPED[0].fetch_add(flipped as u64, Relaxed);
    flipped + late_flipped
}
}
