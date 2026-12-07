use super::super::*;

impl HostHeap {
/// The title slots that hold buffer views.
pub(crate) fn buffer_slots(&self) -> Vec<u32> {
    self.buffers.all(|_| true)
}

/// Of [`HostHeap::buffer_slots`], those of one of `parts` parts: every
/// slot is in the same part each time.
pub(crate) fn buffer_slots_of(&self, part: u32, parts: u32) -> Vec<u32> {
    if crate::asked_for!("VICTORY_RYZEN_PREP") {
        self.buffers.partition(part, parts)
    } else {
        self.buffers.all(|slot| slot % parts == part)
    }
}

/// [`HostHeap::mirror`] for a draw, asked by the heap's buffer-view
/// pass. With `VICTORY_HEAP_LOOK_QUIET=1` what it finds does not put the
/// slot back in the written set, which would have the next pass look at
/// it again for nothing (a title write leaves a buffer slot for later,
/// and the pass's own look makes it).
#[allow(dead_code)]
pub(crate) fn mirror_for_pass(&self, index: u32, handle: u64) -> Option<View> {
    if !crate::asked_for!("VICTORY_HEAP_LOOK_QUIET") {
        return self.mirror(index, handle, true);
    }
    FOR_PASS.set(true);
    let view = self.mirror(index, handle, true);
    FOR_PASS.set(false);
    view
}

/// The title slots whose buffer view was written, or went, since the
/// last call.
pub(crate) fn buffer_changes(&self) -> Vec<u32> {
    self.changed.take()
}

/// Records what title slot `index` now holds for shaders that pick
/// buffers from the heap: its element stride in the table, and whether
/// it is a buffer view at all.
/// `seen`: the slot was not written now, a draw or a pass made its
/// host slot from what it held.
/// Returns the title slots whose placed texture view the write made
/// stale ([`Spans`]), each with the record its host slot is made from:
/// out of the queue of textures already, their host slots are the
/// caller's to make null when it has let go of its own slot's lock
/// ([`HostHeap::unmake_stale`]).
pub(crate) fn note_buffer(&self, index: u32, view: Option<&View>, seen: bool) -> Vec<(u32, u64)> {
    self.note_buffer_inner(index, view, seen, None)
}

pub(crate) fn note_buffer_inner(
    &self,
    index: u32,
    view: Option<&View>,
    seen: bool,
    batch: Option<&mut QueueBatch>,
) -> Vec<(u32, u64)> {
    self.note_buffer_at(index, view, seen, crate::frame::current(), batch)
}

pub(crate) fn note_buffer_at(
    &self,
    index: u32,
    view: Option<&View>,
    seen: bool,
    frame: u64,
    mut batch: Option<&mut QueueBatch>,
) -> Vec<(u32, u64)> {
    if self.sampler {
        return Vec::new();
    }
    // Measured for the texture side of the same gap (textures a shader
    // picks by a computed index are neither made, if placed, nor
    // uploaded): slots written with a placed texture view, and with a
    // view of a texture object.
    let texture = match view {
        Some(View::Placed(false, resource, _)) if resource[0] != 1 => {
            PLACED_TEXTURE_SLOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            true
        }
        Some(View::Shader(r, _)) if crate::resource::buffer_bytes(*r as crate::object::This).is_none() => {
            OBJECT_TEXTURE_SLOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // A texture the host renders to or writes: nothing for the
            // pass to bring up to date ([`queue_host_textures`]).
            queue_host_textures() || crate::resource::title_fills(*r as crate::object::This) || {
                host_texture_left_out();
                false
            }
        }
        _ => false,
    };
    self.queue_texture_inner(index, texture, seen, frame, batch.as_deref_mut());
    // The memory a placed texture view describes. Not for a slot
    // tables read (thousands of writes a frame, each read by its
    // draw): no pass looks at it, and the same texture's view in a
    // slot shaders pick by index says what it says.
    let placed_view = match view {
        Some(View::Placed(false, resource, desc))
            if resource[0] != 1 && !self.tabled_lately(index, frame) =>
        {
            // (And the level the view starts at: word 4 of a texture
            // view's description, after format, dimension, mapping
            // and a pad.)
            let at = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let held = crate::resource::placed_bytes_from(resource, crate::resource::first_mip(desc));
            Some((resource, at, desc[4], held.map_or(u64::MAX, |held| at.saturating_add(held))))
        }
        _ => None,
    };
    // (Under the slot's lock, as every write of it: whether it is in
    // `spanned` changes only here.)
    let in_spans = |index: u32| {
        let bit = 1u64 << (index % 64);
        self.spanned.0.get(index as usize / 64).is_none_or(|w| w.load(std::sync::atomic::Ordering::Acquire) & bit != 0)
    };
    let stale = if placed_view.is_none() && !in_spans(index) && spans_quick() {
        SPANS_QUICK[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Vec::new()
    } else {
        use std::sync::atomic::Ordering::Relaxed;
        SPANS_QUICK[1].fetch_add(1, Relaxed);
        let mut placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        let span = placed_view.and_then(|(resource, start, first, held)| {
            Some((start, start.saturating_add(placed.bytes(resource)?), first, held))
        });
        match span {
            Some((start, end, first, held)) => {
                SPANNED[0].fetch_min(start, Relaxed);
                SPANNED[1].fetch_max(end, Relaxed);
                placed.rule = stale_rule();
                self.spanned.put(index);
                let stale = placed.note(index, start, end, !seen);
                placed.shows(index, first, held);
                // (Under the lock of `placed`: a later write of one of
                // them comes by here before it makes the slot.)
                stale.into_iter().map(|slot| (slot, self.made.get(slot).unwrap_or(0))).collect()
            }
            None => {
                placed.forget(index);
                self.spanned.remove(index);
                Vec::new()
            }
        }
    };
    if !stale.is_empty() {
        // Flush any buffered writes from this batch before checking marks
        // and removing stale slots, so an earlier write in the same batch
        // cannot resurrect a stale slot after this removal.
        if let Some(batch) = batch {
            batch.flush(self);
        }
        STALE[0].fetch_add(stale.len() as u64, std::sync::atomic::Ordering::Relaxed);
        for &(slot, _) in &stale {
            if self.slot_state_keeps(slot) {
                self.bump_slot_state(slot, false);
            }
        }
        // Only the ones the queue may hold.
        let queued: Vec<u32> = stale.iter().map(|&(slot, _)| slot).filter(|&slot| self.queued(slot) != Some(false)).collect();
        if queued.is_empty() {
            not_taken(super::super::super::queue_site::STALE);
        } else {
            let mut textures = self.queue(super::super::super::queue_site::STALE);
            for slot in queued {
                textures.remove(slot);
            }
        }
    }
    let (stride, kind) = view.map_or((None, 0), view_stride_and_kind);
    self.write_stride(index, stride.unwrap_or(0) | kind);
    let was = if stride.is_some() {
        self.buffers.put(index);
        true
    } else {
        self.buffers.remove(index)
    };
    if was && !FOR_PASS.get() {
        self.changed.put(index);
    }
    stale
}

/// Writes `word` (stride | format kind) for view-heap slot `index` into
/// the host's [`victory_shader::emit::SLOT_STRIDES`] table.
#[inline]
pub(crate) fn write_stride(&self, index: u32, word: u32) {
    if let Some((_, _, data)) = &self.strides
        && index < victory_shader::emit::SLOT_STRIDES_COUNT
    {
        // SAFETY: inside the mapping; shaders read it while we write (a
        // single aligned dword: either value is one the slot had, and
        // dynamic slots are exclusively owned until submission finishes).
        unsafe { (*data as *mut u32).add(index as usize).write_volatile(word) };
    }
}

/// Publishes the address from the guest record even when its D3D12 view
/// has no backing resource (an acceleration structure). Under the slot lock.
pub(crate) fn write_view_address(&self, index: u32, address: u64) {
    let Some((_, _, data)) = &self.strides else { return };
    if index >= self.count {
        return;
    }
    if address != 0 {
        self.addressed.put(index);
    } else if !self.addressed.remove(index) {
        return;
    }
    // SAFETY: mirror callers bound index to the title slots. The header
    // and entries are aligned u64s. The final null entry is never written.
    unsafe {
        if self.strides_wb {
            let table = (*data as *const u8).add(self.addresses_offset()).cast::<std::sync::atomic::AtomicU64>();
            (*table.add(index as usize + 1)).store(address, Ordering::Release);
        } else {
            let table = (*data as *mut u8).add(self.addresses_offset()).cast::<u64>();
            table.add(index as usize + 1).write_volatile(address);
        }
    }
}

/// A raw CPU copy can change the guest address before a draw needs the
/// physical descriptor. Re-read the current record under the slot lock.
#[cfg(test)]
pub(crate) fn copied_view_address(&self, index: u32, handle: u64) {
    let _held = self.made.lock(index);
    let mut record = [[0; 4]; 3];
    let (key, address) = if crate::host::read_into(handle as *const u8, record.as_flattened_mut())
        && let [VIEW_TAG, i, generation] = record.map(u32::from_le_bytes)
    {
        let address = if self.strides.is_some() && index < self.count {
            super::super::super::view_address_at(i, generation)
        } else {
            0
        };
        (u64::from(generation) << 32 | u64::from(i), address)
    } else {
        (0, 0)
    };
    if let Some(quick) = self.quick.get(index as usize) {
        let cur = quick.load(Ordering::Acquire);
        if cur != 0 && cur != key {
            quick.store(0, Ordering::Release);
        }
    }
    self.write_view_address(index, address);
}

pub(crate) fn copied_view_address_sync(&self, index: u32, handle: u64, seen: [u32; 3], in_place: bool) {
    let seen_key = u64::from(seen[2]) << 32 | u64::from(seen[1]);
    let _ = self.visible_mip_keeps.take(index, Some(seen_key));
    let has_table = self.strides.is_some() && index < self.count;
    let quick_stale = self.quick.get(index as usize).is_some_and(|q| {
        let cur = q.load(Ordering::Acquire);
        cur != 0 && cur != seen_key
    });
    let seen_addr = if has_table {
        super::super::super::view_address_at(seen[1], seen[2])
    } else {
        0
    };
    // Non-addressable views (e.g. placed textures) with no stale quick key
    // and no previously published address need no lock or re-read.
    // On write-back metadata memory, unchanged addresses also skip the lock.
    if !quick_stale {
        if seen_addr == 0 && !self.addressed.contains(index) {
            return;
        }
        if self.strides_wb
            && let Some((_, _, data)) = &self.strides
            && index < self.count
        {
            // SAFETY: aligned u64 slot inside write-back mapped strides table.
            let cur = unsafe {
                let table = (*data as *const u8).add(self.addresses_offset()).cast::<std::sync::atomic::AtomicU64>();
                (*table.add(index as usize + 1)).load(Ordering::Acquire)
            };
            if cur == seen_addr && (seen_addr == 0 || self.addressed.contains(index)) {
                return;
            }
        }
    }
    let _held = self.made.lock(index);
    let mut record = [[0u8; 4]; 3];
    let read_ok = if in_place && crate::safecopy::on() {
        // SAFETY: 12 writable stack bytes; `safecopy::copy` handles unmapped pages cleanly.
        unsafe { crate::safecopy::copy(record.as_mut_ptr().cast::<u8>(), handle as *const u8, 12) }
    } else {
        crate::host::read_into(handle as *const u8, record.as_flattened_mut())
    };
    let (key, address) = if read_ok && let [VIEW_TAG, i, generation] = record.map(u32::from_le_bytes) {
        let address = if !has_table {
            0
        } else if [VIEW_TAG, i, generation] == seen && (generation >> super::super::super::KIND_SHIFT) != 0 {
            seen_addr
        } else {
            super::super::super::view_address_at(i, generation)
        };
        (u64::from(generation) << 32 | u64::from(i), address)
    } else {
        (0, 0)
    };
    if let Some(quick) = self.quick.get(index as usize) {
        let cur = quick.load(Ordering::Acquire);
        if cur != 0 && cur != key {
            quick.store(0, Ordering::Release);
        }
    }
    self.write_view_address(index, address);
}

/// Keep a slot's existing descriptor through a late rewrite that
/// would otherwise put the neutral texture in it. The texture pass
/// still sees the new guest record and uploads it in the usual way.
pub(crate) fn keep_delayed_visible_mips(
    &self, index: u32, handle: u64, keys: [u64; 2], old: &View, new: &View, stage: MipKeepStage,
) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::core::Interface;

    if self.sampler || !keep_visible_mips() {
        return kept_meanwhile(old, new);
    }
    let [old_key, new_key] = keys;
    let present = crate::queue::presented();
    let now = crate::host::now_us();
    let saved = stage.prior_state().and_then(|state| {
        let saved = self.visible_mip_keeps.get(index)?;
        if !saved.applies(keys, handle, state, present, now) {
            return None;
        }
        // The slot still holds this live COM object. Its id cannot be
        // recycled while held, and a descriptor write drops its proof.
        let kept = self.kept.get(index as usize)?.try_lock().ok()?;
        kept.as_ref().is_some_and(|texture| texture.as_raw() as usize == saved.resource).then_some(saved)
    });
    let reused = saved.is_some();
    let mut evidence = if let Some(saved) = saved {
        saved
    } else {
        if kept_meanwhile(old, new) {
            return true;
        }
        let Some(mips) = MovedMips::new(old, new) else { return false };
        let Some(kept) = self.kept.get(index as usize).and_then(|slot| slot.try_lock().ok()?.clone()) else {
            return false;
        };
        let Some(held) = mips.matches_kept(&kept) else { return false };
        VisibleMipEvidence {
            keys, handle, state: 0, resource: kept.as_raw() as usize, present, checked_at: now, held,
            first_mip: mips.first_mip, prefix_bytes: mips.prefix_bytes, visible_bytes: mips.visible_bytes,
            old_address: mips.old_address, new_address: mips.new_address,
        }
    };
    let now = crate::host::now_us();
    let present = crate::queue::presented();
    if record_key(handle) != new_key {
        return false;
    }
    // The current handler may have advanced the queue stamp for this
    // same record. Keep the original time limit across all repeats.
    let state = self.visible_mip_state(index);
    if reused && (!evidence.live(present, now) || !self.visible_mip_keeps.advance(index, evidence, state)) {
        return kept_meanwhile(old, new);
    }
    evidence.state = state;
    let reason = stage.reason(reused);
    let total = VISIBLE_MIPS_KEPT.fetch_add(1, Relaxed) + 1;
    if total <= 32 || total.is_power_of_two() {
        tracing::info!(
            total, reason, heap_id = self.id, slot = index, handle, old_key, new_key,
            after = stage.after(),
            reused, proof_age_us = now.saturating_sub(evidence.checked_at), proof_present = evidence.present,
            slot_state = evidence.state, old_address = evidence.old_address, new_address = evidence.new_address,
            first_mip = evidence.first_mip, prefix_bytes = evidence.prefix_bytes, visible_bytes = evidence.visible_bytes,
            old_host_serial = evidence.held.serial, old_host_base = evidence.held.base,
            held_from = evidence.held.first, held_bytes = evidence.held.bytes,
            "kept the old slot with equal visible mips and a matching staging digest (VICTORY_KEEP_SHOWN=visible-mips)"
        );
    }
    if !reused {
        self.visible_mip_keeps.remember(index, evidence, present, now);
    }
    #[cfg(feature = "diagnostics")]
    self.after_slot_publish(index, self.before_slot_publish(index, old_key), [handle, new_key], reason, stage.after());
    true
}

pub(crate) fn visible_mip_state(&self, index: u32) -> u32 {
    self.slot_state[index as usize].load(Ordering::Acquire)
}

/// Notes (or forgets) a slot holding a ray-tracing structure's view, for
/// [`HostHeap::refresh_tlas`]. Only with hardware ray tracing.
pub(crate) fn note_tlas_slot(&self, index: u32, console_va: Option<u64>) {
    use std::sync::atomic::Ordering::{Acquire, Release};
    if let Some(va) = console_va.filter(|_| crate::hwrt::active()) {
        let mut slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.insert(index, va);
        self.has_tlas_slots.store(true, Release);
    } else if self.has_tlas_slots.load(Acquire) {
        let mut slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.remove(&index);
        if slots.is_empty() {
            self.has_tlas_slots.store(false, Release);
        }
    }
}

/// Makes every slot whose view names the console structure at
/// `console_va` a view of the host structure at `host_va` (just built,
/// or made again in a larger buffer).
#[allow(dead_code)] // called through refresh_tlas_views by the hardware ray tracing path
pub(crate) fn refresh_tlas(&self, console_va: u64, host_va: u64, kept: &ID3D12Resource) {
    if self.sampler || !self.has_tlas_slots.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let matching: Vec<u32> = {
        let slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.iter().filter_map(|(&idx, &va)| (va == console_va).then_some(idx)).collect()
    };
    if matching.is_empty() {
        return;
    }
    let Some(host) = host() else { return };
    let desc = tlas_srv(host_va);
    for index in matching {
        let _held = self.made.lock(index);
        let still = {
            let slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
            slots.get(&index) == Some(&console_va)
        };
        if !still {
            continue;
        }
        // SAFETY: a slot of this heap and a live host structure.
        unsafe { host.device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), self.at(index)) };
        self.put(index);
        self.keep(index, Some(kept.clone()));
    }
}

/// Whether slot `index` was made from no record: what [`HostHeap::mirror`]
/// would find before it did nothing for one that holds no view.
pub(crate) fn shows_none(&self, index: u32) -> bool {
    self.made.get(index).unwrap_or(0) == 0 && !self.addressed.contains(index)
}

/// Whether slot `index` is backed by a made host descriptor (tests).
#[cfg(test)]
pub(crate) fn made(&self, index: u32) -> bool {
    self.made.get(index).is_some_and(|key| key != 0)
}

/// Whether host slot `index` shows `buffer`; `None` if it shows no
/// resource (a buffer view's slot must show the host copy that is
/// brought up to date for it: with growing windows the pass over the
/// heap makes it again when it does not).
pub(crate) fn shows(&self, index: u32, buffer: &ID3D12Resource) -> Option<bool> {
    use windows::core::Interface;
    Some(self.raw_in(index)? == buffer.as_raw() as usize)
}

/// Whether host slot `index` shows a window of title memory that a longer
/// one took the place of (`crate::shadow::grow`).
pub(crate) fn shows_taken_over(&self, index: u32) -> bool {
    crate::shadow::grow()
        && crate::shadow::any_taken_over()
        && self.kept_in(index).is_some_and(|shown| crate::shadow::taken_over(&shown))
}

/// Host slot `index` is made again by the next [`HostHeap::mirror`] of
/// it, as if the title had written it: what it showed is retired when
/// the new view is kept.
pub(crate) fn make_again(&self, index: u32) {
    if index >= self.count {
        return;
    }
    let _held = self.made.lock(index);
    self.quick_is(index, 0);
    self.made.set(index, 0);
}

/// What the queue of textures picked by index knows of title slot
/// `index` at `frame`, in a few words (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn texture_slot_state(&self, index: u32, frame: u64) -> String {
    self.queue(super::super::super::queue_site::OTHER).slot_state(index, frame)
}

/// The view host slot `index` was made from, in a few words, with the
/// title and host addresses of a buffer view (diagnostics). "null" for
/// a slot never made or left null.
#[cfg(feature = "diagnostics")]
pub(crate) fn describe_slot(&self, index: u32) -> Option<String> {
    let key = self.made.get(index)?;
    if key == 0 {
        return Some("null".into());
    }
    let view = view_at(key as u32, (key >> 32) as u32)?;
    let mut text: String = format!("{view:?}").chars().take(120).collect();
    if let Some((address, len)) = buffer_range(&view) {
        let host = crate::shadow::find(address, len.max(1)).map(|s| s.gpu(address));
        text.push_str(&format!(" title {address:#x}+{len:#x} host {host:#x?}"));
    }
    Some(text)
}
}
