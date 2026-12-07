use super::*;

impl HostHeap {
/// Makes host slot `index` from the record the title has at `handle`
/// if it changed since, and returns the view recorded there. Buffer
/// views are made only for draws (`for_draw`), which also copy their
/// data: a host copy of a buffer is made on first use.
pub(crate) fn mirror(&self, index: u32, handle: u64, for_draw: bool) -> Option<View> {
    self.mirror_inner(index, handle, for_draw, false, None).map(|(v, _)| v)
}

/// As [`HostHeap::mirror`], buffering [`TextureQueue`] `WRITE` updates into
/// `batch` to reduce lock contention across bulk descriptor loops.
pub(crate) fn mirror_batched(
    &self,
    index: u32,
    handle: u64,
    for_draw: bool,
    batch: &mut QueueBatch,
) -> Option<View> {
    self.mirror_inner(index, handle, for_draw, false, Some(batch)).map(|(v, _)| v)
}

/// As [`HostHeap::mirror_batched`] for a draw reading slot `index` through a
/// descriptor table: stamps `tabled` before queueing so a newly-mirrored
/// texture slot does not enter `TextureQueue` only to be removed lines later.
/// Returns `(view, already_tabled)`.
pub(crate) fn mirror_tabled_batched(
    &self,
    index: u32,
    handle: u64,
    batch: &mut QueueBatch,
) -> Option<(View, bool)> {
    self.mirror_inner(index, handle, true, true, Some(batch))
}

pub(crate) fn stamp_tabled_atomic(&self, index: u32, read: bool, frame: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(stamp) = self.tabled.get(index as usize) else {
        return;
    };
    let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
    if read {
        stamp.store(now | TABLED_READ, Relaxed);
    } else if stamp.load(Relaxed) & !TABLED_READ != now {
        stamp.store(now, Relaxed);
    }
}

pub(crate) fn mirror_inner(
    &self,
    index: u32,
    handle: u64,
    for_draw: bool,
    tabled_read: bool,
    batch: Option<&mut QueueBatch>,
) -> Option<(View, bool)> {
    if index >= self.count {
        // Diagnostic (NVIDIA heap cap): the highest title slot past the
        // host heap seen so far.
        static HIGHEST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if HIGHEST.fetch_max(index, std::sync::atomic::Ordering::Relaxed) < index {
            tracing::warn!(
                index,
                count = self.count,
                for_draw,
                "title slot past the host heap"
            );
        }
        return None;
    }
    // A non-draw mirror is a fresh guest write, even if it writes the
    // same descriptor record back and the quick path can serve it.
    if !for_draw {
        let _ = self.visible_mip_keeps.take(index, None);
    }
    // Made from this record, and nothing has changed it: most of the
    // asks, from five recording threads, behind one lock while another
    // held it to make a descriptor (15 % of a recording thread's time in
    // the opening, profile cpu-1).
    if quick_mirror()
        && let Some([_, i, generation]) = super::super::super::super::record_at(handle)
        && self.quick.get(index as usize).is_some_and(|k| {
            k.load(Ordering::Acquire) == (u64::from(generation) << 32 | u64::from(i))
        })
        && let Some(view) = view_at(i, generation)
    {
        return Some((view, false));
    }
    let held = self.made.lock(index);
    // A competing mirror may have published a newer record while we waited.
    // SAFETY: the handle is a descriptor slot in title memory.
    let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
    let key = u64::from(generation) << 32 | u64::from(i);
    let shown = self.made.get(index).unwrap_or(0);
    let record = (tag == VIEW_TAG).then(|| super::super::super::super::with_view_at(i, generation, |v| {
        (v.clone(), view_address(v).unwrap_or(0))
    })).flatten();
    self.write_view_address(index, record.as_ref().map_or(0, |r| r.1));
    let Some((view, _)) = record else {
        // Not a view of ours (never written, or of a resource the
        // title released): nothing to read.
        if shown != 0 {
            #[cfg(feature = "diagnostics")]
            let before = self.before_slot_publish(index, shown);
            self.quick_is(index, 0);
            self.made.set(index, 0);
            self.make_null(index);
            #[cfg(feature = "diagnostics")]
            self.after_slot_publish(index, before, [handle, 0], "mirror_empty_record", 0);
            self.note_tlas_slot(index, None);
            let _ = self.note_buffer_inner(index, None, false, batch);
        } else if for_draw {
            // Left for later and stale since: out of the sets and the stride table.
            let _ = self.note_buffer_inner(index, None, false, batch);
        }
        return None;
    };
    let mut already_tabled = false;
    if shown != key {
        // A placed descriptor waits for a draw, so it only reaches
        // the older-submissions branch once for_draw is true.
        let prior_mip_state = (for_draw && !self.sampler
            && matches!(&view, View::Placed(..)) && is_texture_view(&view) && keep_visible_mips())
            .then(|| self.visible_mip_state(index));
        let frame = crate::frame::current();
        if tabled_read {
            self.stamp_tabled_atomic(index, is_texture_view(&view), frame);
            already_tabled = true;
        }
        // Views of other textures in the memory this one describes
        // are stale: their host slots read nothing from here on, and
        // let go of the host copies they held.
        // (When this slot's lock is let go: a lock at a time.)
        let stale = self.note_buffer_at(index, Some(&view), for_draw, frame, batch);
        // A view of a texture object that has no host copy yet waits
        // for it, as buffer views wait for a draw: the slot is made
        // when the texture is first used (`super::super::make_waiting`), or
        // here when a draw reads the slot through a table.
        let waiting = if for_draw { None } else { view.waiting_texture() };
        if let Some(texture) = waiting {
            super::super::super::super::wait_for(texture, handle);
        }
        let later = !for_draw && (view.is_buffer() || waiting.is_some());
        // Another view of the placed texture the slot shows already (a
        // title that streams a texture in writes its view again with
        // more mips each time some arrive): the slot goes on showing
        // the old view until a draw or the texture pass makes the new
        // one and uploads what it shows. Made null here, the texture
        // read as nothing for as long as it waited in the queue, every
        // time it got sharper.
        if later
            && keep_views()
            && let Some(old) = view_at(shown as u32, (shown >> 32) as u32)
        {
            let kin = kin(&old, &view);
            if kin == Kin::Same {
                KEPT_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                streaming::add(Count::TextureHeld, 1);
                drop(held);
                self.unmake_stale(index, stale);
                return Some((view, already_tabled));
            }
            // And of another texture that can stand for it
            // ([`keep_shown`]): black, then grey for a frame or two is
            // what popped.
            if is_texture_view(&old) {
                let kept = if waiting.is_none() {
                    self.keep_delayed_visible_mips(index, handle, [shown, key], &old, &view, MipKeepStage::Mirror)
                } else {
                    kept_meanwhile(&old, &view)
                };
                rewritten(kin, kept);
                if kept {
                    streaming::add(Count::TextureHeld, 1);
                    drop(held);
                    self.unmake_stale(index, stale);
                    return Some((view, already_tabled));
                }
            }
        }
        // A texture made while lists sent before it may still run: those
        // read this slot by index, and must not find it ([`show_new_later`]).
        // The slot shows what it showed (or the neutral texture), and the
        // new view when they have all run.
        if !later
            && !self.sampler
            && show_new_later()
            && is_texture_view(&view)
            && let Some(after) = begun_before(&view)
        {
            // Asked again (each draw that reads the slot, each pass)
            // while it waits: nothing more to do.
            let own = (std::ptr::from_ref(self) as usize, index, key);
            if !NEW_PENDING.lock().unwrap_or_else(|e| e.into_inner()).insert(own) {
                drop(held);
                self.unmake_stale(index, stale);
                return Some((view, already_tabled));
            }
            let old = view_at(shown as u32, (shown >> 32) as u32);
            let replaced_texture = streaming::active() && old.as_ref().is_some_and(is_texture_view);
            let kept = old.is_some_and(|old| {
                if let Some(state) = prior_mip_state {
                    self.keep_delayed_visible_mips(index, handle, [shown, key], &old, &view,
                        MipKeepStage::OlderSubmissions { state, after })
                } else {
                    kept_meanwhile(&old, &view)
                }
            });
            // The mip check can span a guest descriptor rewrite. As in
            // show_later, leave publication of the replacement to its own record.
            if prior_mip_state.is_some() && record_key(handle) != key {
                NEW_PENDING.lock().unwrap_or_else(|e| e.into_inner()).remove(&own);
                let _ = self.visible_mip_keeps.take(index, None);
                drop(held);
                self.unmake_stale(index, stale);
                return Some((view, already_tabled));
            }
            if replaced_texture {
                streaming::add(if kept { Count::TextureHeld } else { Count::TexturePlaceholder }, 1);
            }
            if shown == 0 || !kept {
                #[cfg(feature = "diagnostics")]
                let before = self.before_slot_publish(index, shown);
                #[cfg(feature = "diagnostics")]
                note_before(index, shown, "neutral, new texture");
                self.quick_is(index, 0);
                self.made.set(index, 0);
                let kept = neutral_for(&view, self.at(index));
                self.put(index);
                self.clear_twin(index);
                self.keep(index, kept);
                #[cfg(feature = "diagnostics")]
                self.after_slot_publish(index, before, [handle, key], "new_after_older_submits", after);
            }
            let late = Some(crate::frame::current());
            let flip = Flip { after, heap: std::ptr::from_ref(self) as usize, index, handle, key, late };
            FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
            NEW_LATER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            drop(held);
            self.unmake_stale(index, stale);
            return Some((view, already_tabled));
        }
        #[cfg(feature = "diagnostics")]
        if !self.sampler && is_texture_view(&view) {
            note_before(index, shown, if later { "null, waits" } else { "at once" });
        }
        #[cfg(feature = "diagnostics")]
        let before = self.before_slot_publish(index, shown);
        #[cfg(feature = "diagnostics")]
        let old_mip_resource = if later && waiting.is_none()
            && before.is_some_and(|old| old.kind == "real" && old.matches()
                && old.guest.format == DXGI_FORMAT_BC7_UNORM_SRGB.0 && old.guest.address != 0)
            && !slot_history::only()
        {
            self.kept_in(index)
        } else {
            None
        };
        self.quick_is(index, 0);
        self.made.set(index, if later { 0 } else { key });
        let kept = if later {
            None
        } else {
            make_twinned(&view, self.at(index), self.twin(index))
        };
        let stand_in = if kept.is_none() && !self.sampler {
            if streaming::active() && shown != 0 && is_texture_view(&view)
                && view_at(shown as u32, (shown >> 32) as u32).as_ref().is_some_and(is_texture_view)
            {
                streaming::add(Count::TexturePlaceholder, 1);
            }
            neutral_for(&view, self.at(index))
        } else {
            None
        };
        if kept.is_some() || !self.sampler {
            self.put(index);
        }
        if kept.is_none() && stand_in.is_none() {
            self.release_view_place(index);
        }
        // A full placement pool means a null read for this write, not
        // a permanently mirrored descriptor. Try again on the next use.
        let pending_place = (kept.is_some() || stand_in.is_some()) && !self.has_view_place(index);
        if pending_place {
            self.made.set(index, 0);
        }
        #[cfg(feature = "diagnostics")]
        let reason = if waiting.is_some() {
            "mirror_wait_texture"
        } else if later {
            "mirror_wait_table"
        } else if kept.is_none() {
            "mirror_make_fallback"
        } else if for_draw {
            "mirror_draw"
        } else {
            "mirror_now"
        };
        self.twin_made(index, kept.is_some() && twinned(&view));
        self.keep(index, kept.flatten().or(stand_in));
        #[cfg(feature = "diagnostics")]
        self.record_slot_publish(index, before, [handle, key], reason, 0, old_mip_resource.as_ref());
        self.note_tlas_slot(index, if later { None } else { tlas_view_va(&view) });
        self.quick_is(index, if later || pending_place { 0 } else { key });
        drop(held);
        self.unmake_stale(index, stale);
    }
    Some((view, already_tabled))
}
}
