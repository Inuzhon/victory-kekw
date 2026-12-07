use super::*;
#[cfg(feature = "diagnostics")]
use crate::capture::dlss::slots as slot_history;

impl HostHeap {
#[cfg(feature = "diagnostics")]
pub(super) fn slot_binding(&self, index: u32, key: u64) -> slot_history::Binding {
    use windows::core::Interface;

    let guest = slot_guest_view(key);
    let Some(resource) = self.kept_in(index) else {
        return slot_history::Binding { key, kind: "null", guest, host: slot_history::HostView::default() };
    };
    // SAFETY: this live resource is the one the slot held before or after
    // publication, retained while its descriptor is read.
    let desc = unsafe { resource.GetDesc() };
    let is_neutral = NEUTRAL_TEXTURES.iter().filter_map(|cell| cell.get()?.as_ref())
        .any(|candidate| candidate.as_raw() == resource.as_raw());
    let kind = if is_neutral {
        "neutral"
    } else if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        "other"
    } else {
        "real"
    };
    let host = slot_history::HostView {
        resource: resource.as_raw() as u64,
        dimension: desc.Dimension.0,
        width: desc.Width,
        height: desc.Height,
        format: desc.Format.0,
        layers: desc.DepthOrArraySize,
        levels: desc.MipLevels,
    };
    slot_history::Binding { key, kind, guest, host }
}

#[cfg(feature = "diagnostics")]
pub(super) fn before_slot_publish(&self, index: u32, shown: u64) -> Option<slot_history::Binding> {
    if self.sampler || index >= self.count || slot_history::active().is_none() {
        return None;
    }
    Some(self.slot_binding(index, shown))
}

#[cfg(feature = "diagnostics")]
pub(super) fn after_slot_publish(
    &self, index: u32, old: Option<slot_history::Binding>, [handle, guest_key]: [u64; 2], reason: &'static str, after: u64,
) {
    self.record_slot_publish(index, old, [handle, guest_key], reason, after, None);
}

#[cfg(feature = "diagnostics")]
pub(super) fn record_slot_publish(
    &self, index: u32, old: Option<slot_history::Binding>, [handle, guest_key]: [u64; 2], reason: &'static str, after: u64,
    old_mip_resource: Option<&ID3D12Resource>,
) {
    let (Some(old), Some(near_present)) = (old, slot_history::active()) else { return };
    let new = self.slot_binding(index, self.made.get(index).unwrap_or(0));
    // These decisions keep the old binding, so record them even though
    // there was no shader-visible descriptor write.
    let kept_visible = matches!(reason, "mirror_keep_visible_mips"
        | "show_ahead_keep_visible_mips" | "show_after_keep_visible_mips"
        | "show_ahead_reuse_visible_mips" | "show_after_reuse_visible_mips"
        | "older_submits_keep_visible_mips" | "older_submits_reuse_visible_mips");
    if !(old.matches_journal() || new.matches_journal())
        || (!kept_visible && old.key == new.key && old.host.resource == new.host.resource && old.kind == new.kind)
    {
        return;
    }
    let guest = if guest_key == new.key { new.guest } else { slot_guest_view(guest_key) };
    let (started, finished) = crate::host::submissions();
    let ms = crate::host::now_ms();
    let new_upload = new_upload_facts(new.key, &new.guest, after, finished);
    let mip_compare = if reason == "mirror_wait_table" && new.kind == "neutral" {
        old_mip_resource.and_then(|held| compare_moved_mips(old.key, guest_key, held, near_present))
    } else {
        None
    };
    slot_history::record(slot_history::Event {
        heap_id: self.id, slot: index, handle, near_present, ms,
        started, finished, after, reason, guest_key, guest, old, new, mip_compare, new_upload,
    });
}

pub(crate) fn new(sampler: bool, count: u32) -> Option<Self> {
    Self::new_with(sampler, count, None, dynamic_slots_override())
}

pub(super) fn new_with(
    sampler: bool,
    count: u32,
    null_override: Option<u32>,
    requested_dynamic: Option<u32>,
) -> Option<Self> {
    let host = host()?;
    let kind = if sampler {
        D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
    } else {
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
    };
    let make = |count: u32| -> windows::core::Result<ID3D12DescriptorHeap> {
        // SAFETY: plain heap creation.
        unsafe {
            host.device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: count,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
        }
    };
    // A view heap ends at the null slot shaders clamp view indices to
    // (`probe_view_limit`), whatever the title's own count: the title's
    // slots, then the dynamic ones, then null up to and with that slot.
    if !sampler && null_override.is_none() {
        probe_view_limit();
    }
    let remap = !sampler && null_override.is_none() && victory_shader::emit::view_remap();
    let null = if sampler {
        0
    } else if remap {
        PORTABLE_VIEWS - 1
    } else {
        null_override.unwrap_or_else(victory_shader::emit::view_heap_limit)
    };
    let raw = if sampler || null_override.is_some() {
        0
    } else {
        victory_shader::emit::raw_views()
    };
    let extra = if sampler {
        0
    } else {
        dynamic_slots(count, null, requested_dynamic)
    };
    let places = if remap {
        let limit = victory_shader::emit::SLOT_STRIDES_COUNT - 1;
        if count.checked_add(extra).is_none_or(|end| end > limit) {
            tracing::warn!(count, dynamic = extra, limit, "logical view heap exceeds the placement table");
            return None;
        }
        Some(Places::new(count, extra, null)?)
    } else {
        None
    };
    let (heap, count, size) = if remap {
        let size = null + 1;
        match make(size) {
            Ok(heap) => (heap, count, size),
            Err(e) => {
                tracing::warn!(error = %e, count, "no remapped host descriptor heap");
                return None;
            }
        }
    } else if null == 0 {
        match make(count + extra) {
            Ok(heap) => (heap, count, count + extra),
            Err(e) => {
                tracing::warn!(error = %e, count, sampler, "no host descriptor heap");
                return None;
            }
        }
    } else {
        let size = if raw == 0 { null + 1 } else { 2 * raw };
        let fitted = if count + extra <= null {
            count
        } else {
            // shortcut: descriptors past the host's limit are left out; a title that reaches
            // them needs remapping. They read the null slot instead.
            let fitted = null - extra;
            tracing::warn!(
                count,
                fitted,
                dynamic = extra,
                "host view heap capped at {size} ({fitted} title + {extra} dynamic slots); views past {fitted} read a null slot"
            );
            fitted
        };
        match make(size) {
            Ok(heap) => (heap, fitted, size),
            Err(e) => {
                tracing::warn!(error = %e, count, size, "no host view heap");
                return None;
            }
        }
    };
    // SAFETY: a live heap.
    let (cpu, step) = unsafe {
        (
            heap.GetCPUDescriptorHandleForHeapStart().ptr,
            host.device.GetDescriptorHandleIncrementSize(kind),
        )
    };
    tracing::debug!(count, sampler, "host descriptor heap");
    // SAFETY: a live shader-visible heap.
    let gpu = unsafe { heap.GetGPUDescriptorHandleForHeapStart().ptr };
    let (strides, strides_wb) = (!sampler)
        .then(|| {
            // Header, one address per logical title slot, and a null sentinel.
            let addresses = view_addresses_offset(remap);
            let bytes = addresses + (u64::from(count) + 2) * 8;
            let (buffer, data, wb) = host.upload_buffer_maybe_wb(bytes, crate::host::scratch_wb(host))?;
            // SAFETY: the buffer's whole mapping; a live buffer.
            let gpu = unsafe {
                std::ptr::write_bytes(data, 0, bytes as usize);
                data.add(addresses as usize).cast::<u64>().write(u64::from(count));
                buffer.GetGPUVirtualAddress()
            };
            crate::host::name(&buffer, || "view strides and guest addresses by heap slot".to_owned());
            Some(((buffer, gpu, data as usize), wb))
        })
        .flatten()
        .map_or((None, false), |(s, wb)| (Some(s), wb));
    if remap && strides.is_none() {
        tracing::warn!(count, "no upload buffer for remapped descriptor indices");
        return None;
    }
    let marks = std::sync::Arc::new(QueueMarks::new(if sampler { 0 } else { count as usize }));
    let kept_id_count = if !sampler && crate::asked_for!("VICTORY_QUICK_KEEP") {
        static NOTICE: std::sync::Once = std::sync::Once::new();
        NOTICE.call_once(|| tracing::info!("repeated descriptor owners skip taking the slot lock (VICTORY_QUICK_KEEP=1)"));
        count + extra
    } else {
        0
    };
    let h = HostHeap {
        id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        buffer_sweep: Mutex::default(),
        buffer_frame: std::sync::atomic::AtomicU64::new(u64::MAX),
        heap,
        cpu,
        gpu,
        step,
        count,
        dynamic: extra,
        sampler,
        raw,
        twins: (0..if raw == 0 { 0 } else { count + extra }).map(|_| std::sync::atomic::AtomicBool::new(false)).collect(),
        places,
        #[cfg(feature = "diagnostics")]
        written: (0..if sampler || !crate::book::on() { 0 } else { size.max(count + extra) })
            .map(|_| std::sync::atomic::AtomicU32::new(0))
            .collect(),
        made: Made::new(count as usize),
        visible_mip_keeps: VisibleMipKeeps::default(),
        quick: (0..count).map(|_| std::sync::atomic::AtomicU64::new(0)).collect(),
        copied: Mutex::new(Vec::new()),
        waiting: Mutex::default(),
        away: Mutex::default(),
        gone_slots: Mutex::default(),
        kept: (0..count + extra).map(|_| Mutex::new(None)).collect(),
        kept_ids: (0..kept_id_count).map(|_| std::sync::atomic::AtomicUsize::new(0)).collect(),
        next: Mutex::new(DynamicSlots::new(extra)),
        free: std::sync::atomic::AtomicU32::new(extra),
        strides,
        strides_wb,
        addressed: Slots::new(if sampler { 0 } else { count as usize }),
        buffers: Slots::new(count as usize),
        changed: Slots::new(count as usize),
        textures: Mutex::new(TextureQueue::with_marks_and_index(marks.clone(), due_index())),
        checking: Mutex::new(std::collections::HashSet::new()),
        marks,
        slot_state: (0..if sampler { 0 } else { count as usize })
            .map(|_| std::sync::atomic::AtomicU32::new(0))
            .collect(),
        due_hints: [const { std::sync::atomic::AtomicUsize::new(0) }; 3],
        tabled: (0..if sampler { 0 } else { count })
            .map(|_| std::sync::atomic::AtomicU32::new(0))
            .collect(),
        placed: {
            let spans = std::sync::Arc::<Mutex<Spans>>::default();
            if !sampler {
                PLACED_SPANS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(std::sync::Arc::downgrade(&spans));
            }
            spans
        },
        spanned: Slots::new((count + extra) as usize),
        remap_cursor: Mutex::new(REMAPPED.lock().unwrap_or_else(|e| e.into_inner()).latest),
        has_tlas_slots: std::sync::atomic::AtomicBool::new(false),
        tlas_slots: Mutex::default(),
    };
    // A slot never written is undefined: shaders reading one (a slot
    // the title wrote in a way we do not know, or a table entry no
    // used-resource entry names) read a wild address. Every slot starts
    // null instead.
    let started = std::time::Instant::now();
    if let Err(e) = h.fill_null(kind, size) {
        tracing::warn!(error = %e, "host descriptor heap not made null");
        if remap {
            return None;
        }
    }
    if remap {
        for index in 0..victory_shader::emit::SLOT_STRIDES_COUNT {
            h.publish_view_place(index);
        }
    }
    GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner()).push((
        gpu,
        u64::from(size) * u64::from(step),
        u64::from(step),
        sampler,
    ));
    tracing::debug!(ms = started.elapsed().as_millis(), "host descriptor heap made null");
    Some(h)
}

/// Makes the first `total` slots null: one null slot in a CPU-side heap,
/// doubled by copies to a block, the block copied over the heap.
pub(super) fn fill_null(&self, kind: D3D12_DESCRIPTOR_HEAP_TYPE, total: u32) -> windows::core::Result<()> {
    const BLOCK: u32 = 1 << 16;
    let Some(host) = host() else { return Ok(()) };
    // SAFETY: plain heap creation and copies inside live heaps.
    unsafe {
        let block: ID3D12DescriptorHeap =
            host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: BLOCK,
                ..Default::default()
            })?;
        let start = block.GetCPUDescriptorHandleForHeapStart();
        let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: start.ptr + (i * self.step) as usize,
        };
        // (The twins are null buffer views.)
        let ends = if self.raw == 0 { [total, total] } else { [self.raw.min(total), total] };
        let mut done = 0;
        for (twin, end) in ends.into_iter().enumerate() {
            if done == end {
                continue;
            }
            if self.sampler {
                null_sampler(start);
            } else if twin == 1 {
                null_buffer_view(start);
            } else {
                null_view(start);
            }
            let mut filled = 1;
            while filled < BLOCK {
                let n = filled.min(BLOCK - filled);
                host.device.CopyDescriptorsSimple(n, at(filled), start, kind);
                filled += n;
            }
            while done < end {
                let n = BLOCK.min(end - done);
                host.device.CopyDescriptorsSimple(n, self.cpu_at(done), start, kind);
                done += n;
            }
        }
    }
    Ok(())
}

/// A plain point sampler at slot `index`, for sampler slots without a
/// view.
pub(super) fn null_sampler(&self, index: u32) {
    null_sampler(self.at(index));
    self.put(index);
}

/// The queue of textures picked by index, locked by place `site`
/// (`super::super::queue_site`); the lock taken, a wait for it, and how long
/// the places that hold it for many slots held it are counted
/// (`super::super::LOCK_WAITS`, `super::super::QUEUE_LOCK`).
pub(super) fn queue(&self, site: usize) -> QueueGuard<'_> {
    use super::super::queue_site::{DUE, MADE_DUE, STALE};
    use std::sync::atomic::Ordering::Relaxed;
    let queue = match self.textures.try_lock() {
        Ok(queue) => queue,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let started = std::time::Instant::now();
            let queue = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            super::super::QUEUE_LOCK[1][site].fetch_add(super::super::waited(0, started), Relaxed);
            queue
        }
    };
    super::super::QUEUE_LOCK[0][site].fetch_add(1, Relaxed);
    let held = matches!(site, DUE | MADE_DUE | STALE).then(|| (site, std::time::Instant::now()));
    QueueGuard { queue, held }
}

/// Whether the queue holds title slot `index`, by its marks
/// ([`QueueMarks`]), without its lock; `None`: ask the queue (the marks
/// are not used, or do not reach the slot).
pub(super) fn queued(&self, index: u32) -> Option<bool> {
    if !queue_marks() {
        return None;
    }
    self.marks.get(index).map(|write| write != 0)
}

/// `n` consecutive free dynamic slots (view heaps only), taken until
/// [`HostHeap::release`]: the first's index.
pub(crate) fn dynamic(&self, n: u32) -> Option<u32> {
    if self.sampler || n == 0 || n > self.dynamic {
        return None;
    }
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::DynamicAsked, 1);
    let mut slots = self.next.lock().unwrap_or_else(|e| e.into_inner());
    let Some(first) = slots.alloc(n) else {
        drop(slots);
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(n, "no free dynamic descriptor slots: a table is not made"));
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            add(C::DynamicRefused, 1);
            add(C::DynamicNs, started.elapsed().as_nanos() as u64);
        }
        return None;
    };
    self.free.store(slots.free(), std::sync::atomic::Ordering::Relaxed);
    drop(slots);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::DynamicNs, started.elapsed().as_nanos() as u64);
    Some(self.count + first)
}

/// The title slots this heap has host slots for; fewer than the title's
/// when the host caps its size.
pub(crate) fn count(&self) -> u32 {
    self.count
}

/// The GPU address of the table of element strides by title slot (view
/// heaps).
pub(crate) fn strides_gpu(&self) -> Option<u64> {
    self.strides.as_ref().map(|s| s.1)
}

pub(super) fn addresses_offset(&self) -> usize {
    view_addresses_offset(self.places.is_some()) as usize
}

pub(crate) fn view_addresses_gpu(&self) -> Option<u64> {
    self.strides_gpu().map(|gpu| gpu + self.addresses_offset() as u64)
}

/// The table's buffer, for a list to hold.
pub(crate) fn strides_buffer(&self) -> Option<&ID3D12Resource> {
    self.strides.as_ref().map(|s| &s.0)
}

/// Up to `max` title slots whose texture view is due at `frame`, each
/// with its write number, in the order to serve them
/// ([`TextureQueue::due`]), and the queue's counts
/// ([`TextureQueue::census`]).
#[cfg(test)]
pub(crate) fn texture_slots_due(&self, frame: u64, max: usize) -> (Vec<(u32, u64)>, [u64; 6]) {
    let (order, _, census) = self.texture_slots_due_known(frame, max);
    (order, census)
}

/// Up to `max` title slots whose texture view is due at `frame`, each
/// with its write number, in the order to serve them
/// ([`TextureQueue::due`]); beside each slot what
/// [`TextureQueue::checked`] said of it then, read in the same take of
/// the lock (the pass asked it slot by slot, under the lock each time);
/// and the queue's counts ([`TextureQueue::census`]).
pub(crate) fn texture_slots_due_known(&self, frame: u64, max: usize) -> (Vec<(u32, u64)>, Vec<Option<Checked>>, [u64; 6]) {
    if max == 0 {
        let census = self.queue(super::super::queue_site::DUE).census(frame);
        return (Vec::new(), Vec::new(), census);
    }
    let hints = self.due_hints.each_ref().map(|h| h.load(Ordering::Relaxed));
    let mut due = Due::with_capacity(hints[0], hints[1], hints[2]);
    let census = {
        let textures = self.queue(super::super::queue_site::DUE);
        textures.collect_due_and_census(frame, &mut due)
    };
    let next_hint = |n: usize| if n == 0 { 0 } else { n.saturating_add((n >> 3).max(16)) };
    self.due_hints[0].store(next_hint(due.again.len()), Ordering::Relaxed);
    self.due_hints[1].store(next_hint(due.fresh.len()), Ordering::Relaxed);
    self.due_hints[2].store(next_hint(due.checked.len()), Ordering::Relaxed);
    let (order, known) = due.ordered(max);
    (order, known, census)
}

/// The write of the entry the queue holds for title slot `index`, by its
/// marks (0: none; [`QueueMarks`]); `None`: not known so (ask the queue).
pub(crate) fn texture_slot_write(&self, index: u32) -> Option<u64> {
    if !queue_marks() {
        return None;
    }
    self.marks.get(index)
}

/// A due snapshot may outlive both another pass and a mapping change.
/// Check the current write, fingerprint and due time after claiming it.
pub(crate) fn claim_texture_recheck(
    &self,
    index: u32,
    write: u64,
    frame: u64,
    expected: Checked,
) -> Option<TextureRecheck<'_>> {
    if !self.checking.lock().unwrap_or_else(|e| e.into_inner()).insert(index) {
        return None;
    }
    let claim = TextureRecheck { checking: &self.checking, index };
    let textures = self.queue(super::super::queue_site::DUE);
    // (Through `entry`, which also finds it with `VICTORY_DUE_INDEX=1`.)
    let entry = textures.entry(index).filter(|e| e.write == write)?;
    let current = entry.due <= frame && textures.checked(index) == Some(expected);
    drop(textures);
    current.then_some(claim)
}

/// Batched form of [`HostHeap::claim_texture_recheck`]: claims up to
/// `candidates.len()` recheck slots under a single `checking` lock and a
/// single [`TextureQueue`] (`DUE`) lock acquisition.
pub(crate) fn claim_texture_rechecks(
    &self,
    candidates: &[(u32, u64, Checked)],
    frame: u64,
) -> Vec<Option<TextureRecheck<'_>>> {
    struct ReleaseRejected<'a> {
        checking: &'a Mutex<std::collections::HashSet<u32>>,
        slots: Vec<u32>,
    }
    impl Drop for ReleaseRejected<'_> {
        fn drop(&mut self) {
            if !self.slots.is_empty() {
                let mut checking = self.checking.lock().unwrap_or_else(|e| e.into_inner());
                for index in self.slots.drain(..) {
                    checking.remove(&index);
                }
            }
        }
    }

    let mut out: Vec<Option<TextureRecheck<'_>>> = (0..candidates.len()).map(|_| None).collect();
    if candidates.is_empty() {
        return out;
    }
    let mut inserted: Vec<(usize, u32, u64, Checked)> = Vec::with_capacity(candidates.len());
    {
        let mut checking = self.checking.lock().unwrap_or_else(|e| e.into_inner());
        for (pos, &(index, write, expected)) in candidates.iter().enumerate() {
            if checking.insert(index) {
                inserted.push((pos, index, write, expected));
            }
        }
    }
    if inserted.is_empty() {
        return out;
    }
    // Declared before `textures` so rejected indices release only after
    // the `TextureQueue` mutex is dropped (preserving lock order).
    let mut rejected = ReleaseRejected { checking: &self.checking, slots: Vec::new() };
    let mut pending: Vec<(usize, TextureRecheck<'_>, u64, Checked)> = inserted
        .into_iter()
        .map(|(pos, index, write, expected)| (pos, TextureRecheck { checking: &self.checking, index }, write, expected))
        .collect();
    {
        let textures = self.queue(super::super::queue_site::DUE);
        for (pos, claim, write, expected) in pending.drain(..) {
            let current = textures
                .entry(claim.index)
                .filter(|e| e.write == write)
                .is_some_and(|e| e.due <= frame && textures.checked(claim.index) == Some(expected));
            if current {
                out[pos] = Some(claim);
            } else {
                rejected.slots.push(claim.index);
                std::mem::forget(claim);
            }
        }
    }
    drop(rejected);
    out
}

/// What the pass found of slots it took, each with the write it was
/// handed and the frame it was found in, told under one take of the
/// lock, as [`HostHeap::texture_slot_done`], `_recheck`, `_later` and
/// `_held` tell it one at a time. Leaves `told` empty.
pub(crate) fn texture_slots_told(&self, told: &mut Vec<(u32, u64, u64, Told)>) {
    if told.is_empty() {
        return;
    }
    let mut textures = self.queue(super::super::queue_site::TELL);
    for (index, write, frame, what) in told.drain(..) {
        match what {
            Told::Done(again) => {
                textures.note_served(index, write, frame);
                match again {
                    Some((due, mapped)) => textures.partly(index, write, due, mapped),
                    None => textures.done(index, write),
                }
            }
            Told::Recheck(due, at, print, looks, uploaded) => {
                textures.note_served(index, write, frame);
                textures.recheck(index, write, due, at, print, looks, uploaded);
            }
            Told::Later(at, most) => textures.later(index, write, at, most),
            Told::Held(due) => textures.hold(index, write, due),
        }
    }
}

/// A number that changes when a slot is written or made due anew, and
/// whether memory was noted since this heap's pass last took the notes.
pub(crate) fn texture_news(&self) -> (u64, bool) {
    let writes = if queue_marks() {
        self.marks.writes()
    } else {
        self.queue(super::super::queue_site::OTHER).writes
    };
    let noted = |ranges: &Mutex<Vec<(u64, u64)>>| !ranges.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
    // This heap's cursor, then the history under one lock in that order
    // (`refresh_remapped` does the same): a range another heap took is
    // still news here.
    let cursor = *self.remap_cursor.lock().unwrap_or_else(|e| e.into_inner());
    let remapped = {
        let history = REMAPPED.lock().unwrap_or_else(|e| e.into_inner());
        history.latest != cursor
    };
    (writes, remapped || noted(&PAGE_WRITTEN) || noted(&BAKE_PAGE_WRITTEN))
}

/// Every title slot of the queue that is due at `frame`, and whether
/// it was uploaded before (in part, or whole and waiting for another
/// look): for the card accounting line
/// (`crate::resource::card_accounting`).
pub(crate) fn texture_slots_all_due(&self, frame: u64) -> Vec<(u32, bool)> {
    let mut out = self.queue(super::super::queue_site::OTHER).all_due(frame);
    out.sort_unstable_by_key(|&(index, _)| index);
    out
}

/// The texture view of title slot `index` (as handed out with `write`)
/// was brought up to date: due again from frame `again` (uploaded with
/// that many bytes of its memory there, not all), or not until the
/// slot is written again.
pub(crate) fn texture_slot_done(&self, index: u32, write: u64, again: Option<(u64, u64)>) {
    let mut textures = self.queue(super::super::queue_site::TELL);
    textures.note_served(index, write, crate::frame::current());
    match again {
        Some((frame, mapped)) => textures.partly(index, write, frame, mapped),
        None => textures.done(index, write),
    }
}

/// Title slot `index` was uploaded whole: see [`TextureQueue::recheck`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn texture_slot_recheck(
    &self,
    index: u32,
    write: u64,
    due: u64,
    at: (u64, u64),
    print: u64,
    looks: u8,
    uploaded: u64,
) {
    let mut textures = self.queue(super::super::queue_site::TELL);
    textures.note_served(index, write, crate::frame::current());
    textures.recheck(index, write, due, at, print, looks, uploaded);
}

/// See [`TextureQueue::checked`].
pub(crate) fn texture_slot_checked(&self, index: u32) -> Option<(u64, u64, u64, u8, u64)> {
    self.queue(super::super::queue_site::TELL).checked(index)
}

/// Nothing to upload at title slot `index` now (its memory is not
/// mapped, or no more of it than before): looked at again after 1, 2,
/// 4, ... frames, at most `most`.
pub(crate) fn texture_slot_later(&self, index: u32, write: u64, frame: u64, most: u64) {
    let mut textures = self.queue(super::super::queue_site::TELL);
    textures.later(index, write, frame, most);
}

/// See [`TextureQueue::hold`].
pub(crate) fn texture_slot_held(&self, index: u32, write: u64, due: u64) {
    self.queue(super::super::queue_site::TELL).hold(index, write, due);
}

/// See [`TextureQueue::room`].
pub(crate) fn texture_slots_room(&self, frame: u64) -> usize {
    if queue_marks() && !self.marks.has_held() {
        return 0;
    }
    self.queue(super::super::queue_site::MADE_DUE).room(frame)
}

/// Bytes of title slot `index`'s memory that were mapped when it was
/// last uploaded in part (0: not uploaded, or whole).
pub(crate) fn texture_slot_mapped(&self, index: u32) -> u64 {
    self.queue(super::super::queue_site::TELL).mapped(index)
}

/// Takes the ranges of title memory the runtime mapped, unmapped or
/// wrote since the last call ([`remapped`]) and makes the slots whose
/// placed texture lies there due from the next frame (by when a write
/// under way has landed): memory that arrived is uploaded, memory that
/// went makes the slot null ([`HostHeap::texture_slot_gone`]), and a
/// texture streamed into the place of another of the same description
/// is uploaded although no descriptor says so. Slots tables read are
/// left to their draws. A heap that lags behind the retained ranges
/// rescans its placed slots once. Returns how many slots it made due.
pub(crate) fn texture_slots_remapped(&self, frame: u64) -> usize {
    self.texture_slots_page_written(frame);
    self.refresh_remapped(&REMAPPED, frame)
}

pub(super) fn refresh_remapped(&self, history: &Mutex<RemapQueue>, frame: u64) -> usize {
    use std::sync::atomic::Ordering::Relaxed;
    let mut cursor = self.remap_cursor.lock().unwrap_or_else(|e| e.into_inner());
    let (latest, mut ranges) = {
        let mut remapped = history.lock().unwrap_or_else(|e| e.into_inner());
        if remapped.latest == *cursor {
            return 0;
        }
        (remapped.latest, remapped.snapshot(*cursor))
    };
    // The history coalesces pages mapped one after the other, but what a
    // heap takes can still touch or overlap: one lookup each.
    if let Some(ranges) = ranges.as_mut() {
        join(ranges);
    }
    let mut slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ranges) = ranges {
            ranges.into_iter().flat_map(|(start, end)| placed.slots_in(start, end)).collect()
        } else {
            placed.by_slot.keys().copied().collect()
        }
    };
    slots.sort_unstable();
    slots.dedup();
    slots.retain(|&slot| !self.tabled_lately(slot, frame));
    *cursor = latest;
    if slots.is_empty() {
        return 0;
    }
    let mut gone = self.gone_slots.lock().unwrap_or_else(|e| e.into_inner());
    let mut textures = self.queue(super::super::queue_site::MADE_DUE);
    for &slot in &slots {
        if !gone.is_empty() && gone.remove(&slot) {
            textures.changed_soon(slot, frame, frame + 1);
            GONE_NEUTRAL[1].fetch_add(1, Relaxed);
        } else {
            textures.changed(slot, frame, frame + 1);
        }
    }
    drop(gone);
    STALE[3].fetch_add(slots.len() as u64, Relaxed);
    slots.len()
}

/// Makes the slots of the textures filled with less than was mapped
/// ([`read_short`]) due from the next frame on. Returns how many.
pub(crate) fn texture_slots_short(&self, frame: u64) -> usize {
    if self.sampler {
        return 0;
    }
    let starts = std::mem::take(&mut SHORT.lock().unwrap_or_else(|e| e.into_inner()).0);
    if starts.is_empty() {
        return 0;
    }
    let mut slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
    };
    slots.sort_unstable();
    slots.dedup();
    slots.retain(|&slot| !self.tabled_lately(slot, frame));
    if slots.is_empty() {
        return 0;
    }
    let mut textures = self.queue(super::super::queue_site::MADE_DUE);
    for &slot in &slots {
        textures.changed(slot, frame, frame + 1);
    }
    slots.len()
}

/// Takes the ranges of title memory written behind the guards' back
/// since the last call ([`page_written`]) and finds the slots whose
/// placed texture holds bytes of them ([`Spans::slots_holding`]). A
/// slot whose texture was uploaded before the write shows the bytes
/// from before: with `VICTORY_PAGE_WRITES` (`crate::watch::page_writes`,
/// bit 2) it is due again [`PAGE_WRITE_AFTER`] frames on, as memory
/// mapped under it would make it ([`HostHeap::texture_slots_remapped`]);
/// its host copy exists, so the upload needs no room on the card. A
/// slot still waiting for its first upload is left as it is: that
/// upload takes the bytes that are there by then. Slots tables read
/// are left to their draws. Counted either way; returns how many slots
/// it made due.
pub(super) fn texture_slots_page_written(&self, frame: u64) -> usize {
    let ranges = std::mem::take(&mut *PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()));
    if ranges.is_empty() {
        return 0;
    }
    let due = crate::watch::page_writes() & 2 != 0;
    let made_due = self.slots_written_under(&ranges, frame, due)[2];
    if !due {
        let mut kept = BAKE_PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
        kept.extend(ranges);
        if kept.len() > 256 {
            join(&mut kept);
            const MOST: usize = 1 << 14;
            if kept.len() > MOST {
                let drop_n = kept.len() - MOST;
                kept.drain(..drop_n);
            }
        }
    }
    made_due
}

/// Wakes uploaded placed-texture slots touched by recent physical-page
/// writes (DirectStorage completions) immediately (`due = frame`) right
/// before a one-shot ped/decoration bake draw.
pub(crate) fn texture_slots_bake_written(&self, frame: u64) -> usize {
    let mut ranges = std::mem::take(&mut *BAKE_PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()));
    if ranges.is_empty() {
        return 0;
    }
    join(&mut ranges);
    let mut slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        ranges.iter().flat_map(|&(start, end)| placed.slots_holding(start, end)).collect()
    };
    if slots.is_empty() {
        return 0;
    }
    slots.sort_unstable();
    slots.dedup();
    slots.retain(|&slot| !self.tabled_lately(slot, frame));
    if slots.is_empty() {
        return 0;
    }
    let mut textures = self.queue(super::super::queue_site::MADE_DUE);
    slots.retain(|&slot| textures.was_uploaded(slot));
    for &slot in &slots {
        textures.changed(slot, frame, frame);
    }
    slots.len()
}

/// [`HostHeap::texture_slots_page_written`] for `ranges` (start, end):
/// the slots that held bytes of them, those of them uploaded before,
/// and those made due (the latter, if `due`).
pub(super) fn slots_written_under(&self, ranges: &[(u64, u64)], frame: u64, due: bool) -> [usize; 3] {
    use std::sync::atomic::Ordering::Relaxed;
    let mut slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        ranges.iter().flat_map(|&(start, end)| placed.slots_holding(start, end)).collect()
    };
    slots.sort_unstable();
    slots.dedup();
    slots.retain(|&slot| !self.tabled_lately(slot, frame));
    let held = slots.len();
    if held == 0 {
        return [0, 0, 0];
    }
    let mut textures = self.queue(super::super::queue_site::MADE_DUE);
    // Uploaded before: out of the queue, or in it after an upload (in
    // part, or whole and being looked at again).
    slots.retain(|&slot| textures.was_uploaded(slot));
    PAGE_WRITES[2].fetch_add(held as u64, Relaxed);
    PAGE_WRITES[3].fetch_add(slots.len() as u64, Relaxed);
    if !due {
        return [held, slots.len(), 0];
    }
    for &slot in &slots {
        textures.changed(slot, frame, frame + PAGE_WRITE_AFTER);
    }
    [held, slots.len(), slots.len()]
}

/// Whether host slot `index` is made from the very record the title
/// has at `handle` now. Its host texture then exists (a slot keeps what
/// it views), so bringing that texture up to date takes no memory of
/// the card.
pub(crate) fn texture_slot_made_from(&self, index: u32, handle: u64) -> bool {
    if index >= self.count {
        return false;
    }
    // SAFETY: the handle is a descriptor slot in title memory.
    let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
    let key = u64::from(generation) << 32 | u64::from(i);
    if tag != VIEW_TAG {
        return false;
    }
    // And the slot holds a host resource: a slot is also noted as made
    // from a view the host could not make (`make` gave nothing, the
    // slot is null and keeps nothing). The host copy of such a
    // texture is held by no slot, may have been let go, and would be
    // made anew here, with the card full.
    if key == 0 || self.made.get(index) != Some(key) {
        return false;
    }
    let _made = self.made.lock(index);
    self.made.get(index) == Some(key) && self.kept_in(index).is_some()
}

/// Levels on demand (`crate::tiles`): makes again the host slots of the
/// placed textures whose first level with memory changed since the
/// last call ([`levels_changed`]), each from the view it was made
/// from, so that it shows the texture from that level ([`make`]). Only
/// slots that are made; a slot draws read through a table is made by
/// its draw. Returns how many it made.
/// shortcut: the starts are kept in one place for all heaps; the heap
/// whose pass runs first takes them (a title has one view heap).
/// Levels on demand (`crate::tiles`): the card has room, so the slots
/// of up to [`Self::WAITING_A_PASS`] placed textures whose upload left
/// a held level without tiles at least a second ago
/// ([`levels_waiting`]) are due again from the next frame, as memory
/// mapped under them would make them
/// ([`HostHeap::texture_slots_remapped`]): the upload then gives the
/// level its tiles. To be called only while the card has room: without
/// it the upload would give nothing again. Slots tables read are left
/// to their draws (`texture.rs` `upload` asks again for those). Returns
/// how many slots it made due.
/// shortcut: kept in one place for all heaps, as the starts below.
pub(crate) fn texture_slots_waiting(&self, frame: u64) -> usize {
    if self.sampler {
        return 0;
    }
    let starts: Vec<u64> = {
        let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
        if waiting.is_empty() {
            return 0;
        }
        let starts: Vec<u64> = waiting
            .iter()
            .filter(|&(_, &since)| crate::host::long_ago(since, 1000, 2))
            .map(|(&start, _)| start)
            .take(Self::WAITING_A_PASS)
            .collect();
        for start in &starts {
            waiting.remove(start);
        }
        starts
    };
    if starts.is_empty() {
        return 0;
    }
    let mut slots: Vec<u32> = {
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
    };
    slots.sort_unstable();
    slots.dedup();
    slots.retain(|&slot| !self.tabled_lately(slot, frame));
    if slots.is_empty() {
        return 0;
    }
    let mut textures = self.queue(super::super::queue_site::MADE_DUE);
    for &slot in &slots {
        textures.changed(slot, frame, frame + 1);
    }
    crate::tiles::STATS[10].fetch_add(slots.len() as u64, std::sync::atomic::Ordering::Relaxed);
    slots.len()
}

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
pub(super) fn show_later(&self, index: u32, handle: u64, key: u64, reason: &'static str) -> bool {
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

pub(super) fn flip(&self, list: &crate::host::HostList, index: u32, handle: u64, key: u64, late: Option<u64>) {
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

/// For `crate::resource::slot_evict` (`VICTORY_SLOT_EVICT=1`; memory
/// stack by skornuta, skornuta/victory-memory-stack 57fb136, GPL-3.0):
/// every slot (title or dynamic) showing one of the host textures `raws`
/// (raw pointers), as (index, raw, whether letting it go is safe, whether
/// a draw's table showed it after frame `cutoff`). Safe: a title slot a
/// draw read through a table lately, which that draw makes again by
/// itself (`HostHeap::mirror_after`). Slots only shaders pick by index
/// (nothing would make them again) and dynamic ones (a list not yet
/// reset) are not. The second answer is the slot's table stamp
/// ([`seen_since`]): a texture a draw reads through a table every frame
/// never asks for its host copy again, so its last use says nothing of
/// that.
pub(crate) fn slots_showing(
    &self,
    raws: &std::collections::HashSet<usize>,
    frame: u64,
    cutoff: u64,
) -> Vec<(u32, usize, u64, bool, bool, bool)> {
    self.kept
        .iter()
        .enumerate()
        .filter_map(|(i, slot)| {
            let i = i as u32;
            let (raw, key) = {
                let r = slot.lock().unwrap_or_else(|e| e.into_inner());
                let raw = windows::core::Interface::as_raw(r.as_ref()?) as usize;
                if !raws.contains(&raw) {
                    return None;
                }
                // A concurrent write may still be in progress. The
                // commit checks both fields under the Made lock. A
                // dynamic slot (past `count`) has no `Made` key: it is
                // still reported (with key 0), so that the texture it
                // shows stays blocked as before.
                (raw, self.made.get(i).unwrap_or(0))
            };
            let title = i < self.count && !self.sampler;
            let ok = title && tabled_out() && self.tabled_stamp(i) != 0;
            Some((i, raw, key, ok, seen_since(self.tabled_stamp(i), cutoff, frame), title && !ok))
        })
        .collect()
}

/// [`HostHeap::slots_showing`] again for one slot found there, when the
/// look ran a while ago (`crate::resource` slot eviction aside,
/// `VICTORY_SLOT_EVICT_ASIDE`; memory stack by skornuta,
/// skornuta/victory-memory-stack 57fb136, GPL-3.0): it still keeps the
/// host texture `raw`, no draw's table showed it after frame `cutoff`,
/// and it is still of the kind it was found to be: a title slot a draw
/// makes again by itself, or (`indexed`) one shaders pick by index.
pub(crate) fn slot_still_evictable(&self, slot: &super::super::EvictionSlot, raw: usize, frame: u64, cutoff: u64) -> bool {
    let index = slot.index;
    let title = index < self.count && !self.sampler;
    let stamp = self.tabled_stamp(index);
    let ok = title && tabled_out() && stamp != 0;
    self.id == slot.heap_id && self.made.get(index) == Some(slot.key) && self.raw_in(index) == Some(raw)
        && !seen_since(stamp, cutoff, frame) && if slot.indexed { title && !ok } else { ok }
}

/// Title slot `index`, picked by index, was put back to null by slot
/// eviction and a shader has read it since (`crate::sampled`): it is
/// queued as a title write now is, so that the pass over textures
/// picked by index makes its texture and the slot again.
pub(crate) fn texture_slot_sampled_again(&self, index: u32) {
    let frame = crate::frame::current();
    self.bump_slot_state(index, true);
    self.queue(super::super::queue_site::WRITE).written(index, frame, 0, false);
}

#[cfg(test)]
pub(crate) fn lock_made_for_test(&self, index: u32) -> std::sync::MutexGuard<'_, ()> {
    self.made.lock(index)
}

/// Title slot `index` goes back to null at once, its host copy about to
/// be let go by `crate::resource::slot_evict` (memory stack by skornuta,
/// skornuta/victory-memory-stack 57fb136, GPL-3.0): as
/// [`HostHeap::texture_slot_gone`] without its wait, for the copy is
/// there and goes now. True if the slot was reset. `None` if another
/// thread holds the slot's lock or the slot no longer matches the plan.
///
/// Not waited for: the caller holds the table of textures
/// (`crate::resource::textures`), and a thread making a slot takes that
/// table under the slot's lock (`mirror_inner` -> `begun_before` ->
/// `texture_at` -> `hand_out_resource`). Waiting here, the two waited for
/// each other for ever: an RTX 5070 Ti froze in a drive three minutes in,
/// twice (2026-11-28, `VICTORY_SAMPLED_EVICT=1`; the stacks of the second
/// had `victory-submit` here and `victory-views-1` in `hand_out_resource`).
/// A slot being made is in use, so it is not one to let go.
pub(crate) fn texture_slot_evicted(&self, slot: &super::super::EvictionSlot, raw: usize) -> Option<bool> {
    if self.id != slot.heap_id {
        return None;
    }
    let index = slot.index;
    let _made = self.made.try_lock(index)?;
    let key = self.made.get(index).unwrap_or(0);
    if key == 0 {
        // make_again can invalidate the key while retaining the old view.
        return (self.raw_in(index) != Some(raw)).then_some(false);
    }
    if key != slot.key || self.raw_in(index) != Some(raw) {
        return None;
    }
    // (A wait of `texture_slot_gone` begun for this slot is over.)
    self.texture_slot_here(index);
    self.unmake(index, "slot_evict");
    streaming::add(Count::TextureEvicted, 1);
    Some(true)
}

/// [`HostHeap::texture_slot_evicted`] by index alone, for dead render
/// targets' slots (`evict_dead_rt_slots`).
/// When `expected_raw` is `Some(raw)`, the slot is only unmade if it still
/// holds that exact `ID3D12Resource` pointer, preventing eviction of a new
/// texture that concurrently reused the descriptor slot.
pub(crate) fn texture_slot_evicted_raw(&self, index: u32, expected_raw: Option<usize>) -> Option<bool> {
    let _made = self.made.try_lock(index)?;
    if self.made.get(index).is_none_or(|key| key == 0) {
        return Some(false);
    }
    if let Some(expected) = expected_raw {
        let matches = self.kept.get(index as usize).is_some_and(|slot| {
            let r = slot.lock().unwrap_or_else(|e| e.into_inner());
            r.as_ref().map(|res| windows::core::Interface::as_raw(res) as usize) == Some(expected)
        });
        if !matches {
            return Some(false);
        }
    }
    // (A wait of `texture_slot_gone` begun for this slot is over.)
    self.texture_slot_here(index);
    self.unmake(index, "slot_evict");
    streaming::add(Count::TextureEvicted, 1);
    Some(true)
}

/// The memory of the texture title slot `index` views is there (again):
/// see [`HostHeap::texture_slot_gone`].
pub(crate) fn texture_slot_here(&self, index: u32) {
    let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
    if !away.is_empty() {
        away.remove(&index);
    }
}

/// Makes host slot `index` null again, as it is before its view is
/// made: a null view of the kind it held. Under its lock ([`Made`]).
pub(super) fn unmake(&self, index: u32, _reason: &'static str) {
    self.quick_is(index, 0);
    let Some(key) = self.made.get(index) else {
        return;
    };
    #[cfg(feature = "diagnostics")]
    let before = self.before_slot_publish(index, key);
    self.made.set(index, 0);
    if key == 0 {
        return;
    }
    let kept = match view_at(key as u32, (key >> 32) as u32) {
        Some(view) => neutral_for(&view, self.at(index)),
        None => {
            null_view(self.at(index));
            None
        }
    };
    self.put(index);
    self.clear_twin(index);
    self.write_stride(index, 0);
    if kept.is_none() {
        self.release_view_place(index);
    }
    self.keep(index, kept);
    #[cfg(feature = "diagnostics")]
    self.after_slot_publish(index, before, [0, 0], _reason, 0);
}

/// [`HostHeap::unmake`], but the slot shows the neutral texture (a 2D
/// texture's or an array's; else a null view of its kind): what the pass
/// shows while a texture's first upload runs, not black. Under its lock.
pub(super) fn unmake_neutral(&self, index: u32) {
    self.quick_is(index, 0);
    let Some(key) = self.made.get(index) else {
        return;
    };
    #[cfg(feature = "diagnostics")]
    let before = self.before_slot_publish(index, key);
    self.made.set(index, 0);
    if key == 0 {
        return;
    }
    let kept = match view_at(key as u32, (key >> 32) as u32) {
        Some(view) => neutral_for(&view, self.at(index)),
        None => {
            null_view(self.at(index));
            None
        }
    };
    self.put(index);
    self.clear_twin(index);
    self.write_stride(index, 0);
    self.keep(index, kept);
    #[cfg(feature = "diagnostics")]
    self.after_slot_publish(index, before, [0, 0], "stream_gone_neutral", 0);
}

/// The slots [`HostHeap::note_buffer`] found stale for slot `index`, with
/// what they were made from then, become null. None of their locks is
/// held here; one made from another record meanwhile is left as it is.
pub(super) fn unmake_stale(&self, index: u32, stale: Vec<(u32, u64)>) {
    for (slot, key) in stale {
        if slot == index || key == 0 {
            continue;
        }
        let _made = self.made.lock(slot);
        if self.made.get(slot) == Some(key) {
            self.unmake(slot, "overlap_stale");
        }
    }
}

/// Title slot `index` is a table's ([`HostHeap::tabled`]). `read`: a
/// draw read it through the table and brought what it views up to
/// date, so the slot leaves the queue of textures picked by index; the
/// caller makes the host slot in place ([`HostHeap::mirror`]), as the
/// pass would have, for a shader that picks it by index all the same.
pub(crate) fn texture_slot_tabled(&self, index: u32, read: bool) {
    self.tabled_in(index, read, crate::frame::current());
}

/// [`HostHeap::texture_slot_tabled`] in frame `frame`.
pub(super) fn tabled_in(&self, index: u32, read: bool, frame: u64) {
    self.tabled_in_as(index, read, frame, tabled_reread());
}

/// [`HostHeap::tabled_in`], with [`tabled_reread`] as `reread` says.
pub(super) fn tabled_in_as(&self, index: u32, read: bool, frame: u64, reread: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(stamp) = self.tabled.get(index as usize) else {
        return;
    };
    let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
    let old = stamp.load(Relaxed);
    if !read {
        if old & !TABLED_READ != now {
            stamp.store(now, Relaxed);
        }
        return;
    }
    // Once per slot and frame: tables are read by every draw.
    if old != now | TABLED_READ {
        stamp.store(now | TABLED_READ, Relaxed);
        if tabled_out() {
            if self.slot_state_keeps(index) {
                self.bump_slot_state(index, false);
            }
            // Not in the queue: nothing to take out.
            if self.queued(index) == Some(false) {
                not_taken(super::super::queue_site::TABLE);
                return;
            }
            let mut textures = self.queue(super::super::queue_site::TABLE);
            if textures.take_out(index) {
                TABLED_WRITES[1].fetch_add(1, Relaxed);
            }
        }
    } else if tabled_out() && reread {
        if self.slot_state_keeps(index) {
            self.bump_slot_state(index, false);
        }
        if self.queued(index) == Some(true) {
            // Read again in the frame of its first read, and queued since
            // that read (the title wrote it again, due `TABLED_GRACE` frames
            // on): this draw brought it up to date too. Asked by the marks
            // alone (without them, every read would take the lock).
            let mut textures = self.queue(super::super::queue_site::TABLE);
            if textures.take_out(index) {
                TABLED_WRITES[1].fetch_add(1, Relaxed);
                TABLED_WRITES[2].fetch_add(1, Relaxed);
            }
        }
    }
}

/// Whether title slot `index` is in the queue of textures picked by
/// index, by its marks ([`QueueMarks`]; false if they are not used).
pub(crate) fn texture_slot_queued(&self, index: u32) -> bool {
    self.queued(index) == Some(true)
}

/// Whether title slot `index` was a table's within the last
/// [`TABLED_FRAMES`] frames before `frame` (never, if such slots are
/// to be queued as any other).
pub(super) fn tabled_lately(&self, index: u32, frame: u64) -> bool {
    let stamp = self.tabled_stamp(index) & !TABLED_READ;
    let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
    tabled_out() && stamp != 0 && u64::from(now.wrapping_sub(stamp)) <= TABLED_FRAMES
}

/// What `tabled` holds for title slot `index`; 0: never a table's.
pub(super) fn tabled_stamp(&self, index: u32) -> u32 {
    self.tabled
        .get(index as usize)
        .map_or(0, |s| s.load(std::sync::atomic::Ordering::Relaxed))
}

/// The queue's part of a write of title slot `index` in `frame`:
/// `texture`, whether it now holds a view of a texture the title may
/// fill; `seen` as for [`HostHeap::note_buffer`].
#[cfg(test)]
pub(super) fn queue_texture(&self, index: u32, texture: bool, seen: bool, frame: u64) {
    self.queue_texture_inner(index, texture, seen, frame, None);
}

pub(super) fn slot_state_keeps(&self, index: u32) -> bool {
    self.slot_state
        .get(index as usize)
        .is_some_and(|a| a.load(std::sync::atomic::Ordering::Acquire) & 1 != 0)
}

pub(super) fn bump_slot_state(&self, index: u32, keeps: bool) -> u32 {
    let Some(atom) = self.slot_state.get(index as usize) else {
        return u32::from(keeps);
    };
    let mut prev = atom.load(std::sync::atomic::Ordering::Relaxed);
    loop {
        let next = (prev.wrapping_add(2) & !1) | u32::from(keeps);
        match atom.compare_exchange_weak(
            prev,
            next,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::Relaxed,
        ) {
            Ok(_) => {
                // Pairs with `QueueBatch::apply`'s `SeqCst` fence so Dekker ordering holds
                // against `QueueMarks` `Release`/`Acquire` accesses under the mutex.
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                return next;
            }
            Err(cur) => prev = cur,
        }
    }
}

pub(super) fn queue_texture_inner(
    &self,
    index: u32,
    texture: bool,
    seen: bool,
    frame: u64,
    mut batch: Option<&mut QueueBatch>,
) {
    // If `batch` already buffers an earlier op for `index`, flush first so
    // `self.marks` and `self.queued` reflect that prior op before we decide.
    if let Some(batch) = batch.as_deref_mut()
        && batch.has_slot(index)
    {
        batch.flush(self);
    }
    let stamp = if tabled_out() { self.tabled_stamp(index) } else { 0 };
    let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
    // A table's slot lately: the draw that reads it uploads its
    // texture, so its write waits for that draw.
    let lately = stamp != 0 && u64::from(now.wrapping_sub(stamp & !TABLED_READ)) <= TABLED_FRAMES;
    // Made now by a draw of this frame that read it through a table:
    // up to date.
    let read_now = seen && stamp == now | TABLED_READ;
    let keeps = texture && !read_now;
    // Nothing changes when a slot made (not written) is one the queue
    // holds: it stays as it is (`TextureQueue::written`); or when the
    // slot is to leave a queue that does not hold it. (A write always
    // changes the queue.)
    let unchanged_if_queued = match (keeps, seen) {
        (true, true) => Some(true),
        (true, false) => None,
        (false, _) => Some(false),
    };
    let slot_keeps_matches = self
        .slot_state
        .get(index as usize)
        .is_none_or(|a| (a.load(std::sync::atomic::Ordering::Acquire) & 1 != 0) == keeps);
    if slot_keeps_matches && unchanged_if_queued.is_some() && self.queued(index) == unchanged_if_queued {
        not_taken(super::super::queue_site::WRITE);
        return;
    }
    let state = self.bump_slot_state(index, keeps);
    if unchanged_if_queued.is_some() && self.queued(index) == unchanged_if_queued {
        not_taken(super::super::queue_site::WRITE);
        return;
    }
    if let Some(batch) = batch {
        if keeps {
            let due = if lately && !seen {
                TABLED_WRITES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                frame + TABLED_GRACE
            } else {
                0
            };
            batch.push(self, QueueOp::Write { index, state, frame, due, seen });
            return;
        }
        // Capture the write number under the slot's `Made` lock so a
        // deferred removal can never clobber a newer concurrent write.
        match self.texture_slot_write(index) {
            Some(0) => {
                not_taken(super::super::queue_site::WRITE);
                return;
            }
            Some(write) => {
                batch.push(self, QueueOp::RemoveIf { index, state, write, frame });
                return;
            }
            None => {}
        }
    }
    let mut textures = self.queue(super::super::queue_site::WRITE);
    if keeps {
        let due = if lately && !seen {
            TABLED_WRITES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            frame + TABLED_GRACE
        } else {
            0
        };
        textures.written(index, frame, due, seen);
    } else {
        textures.remove(index);
    }
}

/// Title slot `index` lies in a table a draw reads or had made afresh:
/// what it holds is the draw's to make ([`HostHeap::copied_tabled`]).
pub(crate) fn slot_tabled(&self, index: u32) {
    self.tabled_in(index, false, crate::frame::current());
}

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
pub(super) fn note_buffer(&self, index: u32, view: Option<&View>, seen: bool) -> Vec<(u32, u64)> {
    self.note_buffer_inner(index, view, seen, None)
}

pub(super) fn note_buffer_inner(
    &self,
    index: u32,
    view: Option<&View>,
    seen: bool,
    batch: Option<&mut QueueBatch>,
) -> Vec<(u32, u64)> {
    self.note_buffer_at(index, view, seen, crate::frame::current(), batch)
}

pub(super) fn note_buffer_at(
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
            not_taken(super::super::queue_site::STALE);
        } else {
            let mut textures = self.queue(super::super::queue_site::STALE);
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
pub(super) fn write_stride(&self, index: u32, word: u32) {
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
pub(super) fn write_view_address(&self, index: u32, address: u64) {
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
pub(super) fn copied_view_address(&self, index: u32, handle: u64) {
    let _held = self.made.lock(index);
    let mut record = [[0; 4]; 3];
    let (key, address) = if crate::host::read_into(handle as *const u8, record.as_flattened_mut())
        && let [VIEW_TAG, i, generation] = record.map(u32::from_le_bytes)
    {
        let address = if self.strides.is_some() && index < self.count {
            super::super::view_address_at(i, generation)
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
        super::super::view_address_at(seen[1], seen[2])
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
        } else if [VIEW_TAG, i, generation] == seen && (generation >> super::super::KIND_SHIFT) != 0 {
            seen_addr
        } else {
            super::super::view_address_at(i, generation)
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

/// Identity of this host heap instance (see [`release`]).
pub(crate) fn id(&self) -> u64 {
    self.id
}

/// Gives back `n` dynamic slots from `first` (an index [`dynamic`]
/// returned), only if `id` matches this host heap. Retires the resources
/// the slots were keeping when their recorded commands cannot run again.
///
/// [`dynamic`]: HostHeap::dynamic
pub(crate) fn release(&self, id: u64, first: u32, n: u32, retire_resources: bool) {
    if id != self.id {
        return;
    }
    let Some(at) = first.checked_sub(self.count) else {
        return;
    };
    let mut retired = Vec::new();
    {
        let mut slots = self.next.lock().unwrap_or_else(|e| e.into_inner());
        if retire_resources {
            self.take_kept(&slots, at, n, &mut retired);
        }
        slots.release(at, n);
        self.free.store(slots.free(), std::sync::atomic::Ordering::Relaxed);
    }
    // Use the normal submission retirement path with the slot locks
    // and allocator lock released.
    for resource in retired {
        crate::host::retire_resource(resource);
    }
}

/// Takes the resources the taken dynamic slots `at..at + n` keep into
/// `retired`, before another allocation can publish a new one in them.
pub(super) fn take_kept(&self, slots: &DynamicSlots, at: u32, n: u32, retired: &mut Vec<ID3D12Resource>) {
    for slot in at..at.saturating_add(n).min(self.dynamic) {
        if slots.is_taken(slot) == Some(true)
            && let Some(resource) = self.replace_kept(self.count + slot, 0, || None)
        {
            retired.push(resource);
        }
    }
}

/// Gives back a batch of `(first, n)` dynamic slot ranges belonging to
/// `id` under a single lock acquisition, retiring what they keep as
/// [`HostHeap::release`] does.
pub(crate) fn release_batch(&self, id: u64, ranges: impl IntoIterator<Item = (u32, u32)>, retire_resources: bool) {
    if id != self.id {
        return;
    }
    let base = self.count;
    let ranges = ranges.into_iter().filter_map(|(first, n)| Some((first.checked_sub(base)?, n)));
    let mut retired = Vec::new();
    {
        let mut slots = self.next.lock().unwrap_or_else(|e| e.into_inner());
        if retire_resources {
            let ranges: Vec<(u32, u32)> = ranges.collect();
            for &(at, n) in &ranges {
                self.take_kept(&slots, at, n, &mut retired);
            }
            slots.release_batch(ranges);
        } else {
            slots.release_batch(ranges);
        }
        self.free.store(slots.free(), std::sync::atomic::Ordering::Relaxed);
    }
    for resource in retired {
        crate::host::retire_resource(resource);
    }
}

/// Number of currently free dynamic slots (for tests).
#[cfg(test)]
pub(crate) fn free_dynamic(&self) -> u32 {
    self.free.load(std::sync::atomic::Ordering::Relaxed)
}

/// Makes slot `index` (a dynamic one) from `view`; a null view if the
/// host cannot.
pub(crate) fn make_at(&self, index: u32, view: &View) {
    let kept = make_twinned(view, self.at(index), self.twin(index));
    let stand_in = if kept.is_none() {
        neutral_for(view, self.at(index))
    } else {
        None
    };
    self.put(index);
    self.twin_made(index, kept.is_some() && twinned(view));
    self.write_stride(index, if kept.is_some() { view_stride_word(view) } else { 0 });
    self.keep(index, kept.flatten().or(stand_in));
}

/// Makes slot `index` (a dynamic one) the view the record `words` names,
/// from this thread's descriptor of it if the recording `recording` has
/// made one, else as [`HostHeap::make_at`] does, and keeps that
/// ([`ListViews`]). What is known of the record in this recording;
/// `None` (the slot is not made): not a view kept so.
pub(crate) fn make_listed(&self, recording: u64, words: [u32; 3], index: u32) -> Option<Listed> {
    if self.sampler {
        return None;
    }
    LIST_VIEWS.with(|views| {
        let mut views = views.borrow_mut();
        if views.is_none() {
            *views = Some(ListViews::new()?);
        }
        let views = views.as_mut()?;
        if views.recording != recording {
            views.recording = recording;
            views.made.clear();
        }
        let twins = self.twins.get(index as usize).is_some();
        let emit = |made: &ListView, views: &ListViews| -> Listed {
            self.copy_from(index, views.slot(made.at));
            if made.twin && twins {
                self.copy_from(self.raw + index, views.slot(made.at + 1));
                self.twins[index as usize].store(true, std::sync::atomic::Ordering::Relaxed);
            } else {
                self.clear_twin(index);
            }
            self.write_stride(index, made.stride_word);
            self.keep_ref(index, made.kept.as_ref());
            made.listed
        };
        if let Some(made) = views.made.get(&words) {
            return Some(emit(made, views));
        }
        let view = super::super::view_at(words[1], words[2])?;
        let at = 2 * views.made.len() as u32;
        // (A constant buffer's bytes are copied for each draw; the host
        // structure of a ray-tracing structure's view may change with a
        // build in the same list.)
        if at >= ListViews::SLOTS
            || matches!(view, View::Constant(..))
            || tlas_view_va(&view).is_some()
        {
            return None;
        }
        let twin = twinned(&view);
        let kept = make_twinned(&view, views.slot(at), Some(views.slot(at + 1)))?;
        let stride_word = view_stride_word(&view);
        let listed = Listed {
            kind: crate::draw::view_kind(&view),
            texture: is_texture_view(&view),
            ready: (0, 0, false),
            tabled: None,
        };
        let entry = ListView { view, at, twin, stride_word, kept, listed };
        let result = emit(&entry, views);
        views.made.insert(words, entry);
        Some(result)
    })
}

/// As [`HostHeap::copy_to`], from the slot `from`, which the card does not
/// see.
pub(super) fn copy_from(&self, to: u32, from: D3D12_CPU_DESCRIPTOR_HANDLE) {
    #[cfg(feature = "diagnostics")]
    if let Some(written) = self.written.get(to as usize) {
        written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
    }
    let Some(host) = host() else { return };
    let Some(at) = self.cpu_for_write(to) else { return };
    // SAFETY: a slot of our heap, and one of this thread's heap.
    unsafe { host.device.CopyDescriptorsSimple(1, at, from, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) };
    self.publish_view_place(to);
}

/// Makes slot `index` read nothing: a null view, or a plain sampler.
pub(crate) fn make_null(&self, index: u32) {
    if self.sampler {
        self.null_sampler(index);
    } else {
        if self.has_view_place(index) {
            null_view(self.at(index));
            self.put(index);
            self.release_view_place(index);
        }
        self.write_stride(index, 0);
    }
    self.clear_twin(index);
    self.keep(index, None);
}

/// Where the raw twin of slot `index` is made.
pub(super) fn twin(&self, index: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    (index < self.twins.len() as u32).then(|| staged(self.sampler, 1).unwrap_or_else(|| self.cpu(self.raw + index)))
}

/// The raw twin of slot `index` was made by this thread ([`make_twinned`]),
/// or is a null view if it was not.
pub(super) fn twin_made(&self, index: u32, made: bool) {
    if !made {
        return self.clear_twin(index);
    }
    if let Some(shown) = self.twins.get(index as usize) {
        self.put_twin(index);
        shown.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The raw twin of slot `index` is a null view again.
pub(super) fn clear_twin(&self, index: u32) {
    if let Some(made) = self.twins.get(index as usize)
        && made.swap(false, std::sync::atomic::Ordering::Relaxed)
    {
        null_buffer_view(self.at(self.raw + index));
        self.put(self.raw + index);
    }
}

/// Slot `index` now views `resource` (or nothing of the host's).
pub(super) fn keep(&self, index: u32, resource: Option<ID3D12Resource>) {
    if let Some(old) = self.replace_kept(index, Self::kept_id(resource.as_ref()), || resource) {
        crate::host::retire_resource(old);
    }
}

/// As [`HostHeap::keep`], borrowing `resource` so a repeat neither clones
/// its `AddRef` nor takes the slot's lock with `VICTORY_QUICK_KEEP=1`.
pub(super) fn keep_ref(&self, index: u32, resource: Option<&ID3D12Resource>) {
    let id = Self::kept_id(resource);
    if id != 0 && self.kept_ids.get(index as usize).is_some_and(|kept| kept.load(Ordering::Acquire) == id) {
        return;
    }
    if let Some(old) = self.replace_kept(index, id, || resource.cloned()) {
        crate::host::retire_resource(old);
    }
}

pub(super) fn kept_id(resource: Option<&ID3D12Resource>) -> usize {
    use windows::core::Interface;
    resource.map_or(0, |resource| resource.as_raw() as usize)
}

/// Publish any change to the actual owner and its identity under the same
/// slot lock, including detaching dynamic slots before they are recycled.
/// The caller retires the old owner after the relevant locks are released.
pub(super) fn replace_kept(
    &self, index: u32, id: usize, resource: impl FnOnce() -> Option<ID3D12Resource>,
) -> Option<ID3D12Resource> {
    let mut slot = self.kept.get(index as usize)?.lock().unwrap_or_else(|e| e.into_inner());
    if Self::kept_id(slot.as_ref()) == id {
        return None;
    }
    let old = std::mem::replace(&mut *slot, resource());
    if let Some(kept) = self.kept_ids.get(index as usize) {
        kept.store(id, Ordering::Release);
    }
    old
}

/// What slot `index` views.
pub(super) fn kept_in(&self, index: u32) -> Option<ID3D12Resource> {
    self.kept.get(index as usize)?.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Makes slot `index` (a dynamic one) a raw buffer view of `len` bytes
/// of `buffer` from byte `offset` (a multiple of 16): a root SRV with a
/// size, whose reads past it return zeros instead of reaching whatever
/// the host placed after the buffer.
pub(crate) fn raw_at(&self, index: u32, buffer: &ID3D12Resource, offset: u64, len: u64) {
    let Some(host) = host() else { return };
    let Some(range) = raw_view_range(buffer, offset, len, &RAW_SRV_CUTS) else {
        self.null_raw_at(index);
        return;
    };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: range.first,
                NumElements: range.elements,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    };
    // SAFETY: a slot of our heap and a live buffer covering the range.
    unsafe {
        host.device
            .CreateShaderResourceView(buffer, Some(&desc), self.at(index))
    };
    self.put(index);
    // (Bound by its handle, not read by index.)
    self.clear_twin(index);
    self.write_stride(index, 1);
    self.keep_ref(index, Some(buffer));
}

/// Makes slot `index` (a dynamic one) a raw buffer view that reads
/// zeros.
pub(crate) fn null_raw_at(&self, index: u32) {
    null_buffer_view(self.at(index));
    self.put(index);
    self.clear_twin(index);
    self.write_stride(index, 0);
    self.keep(index, None);
}

/// Makes slot `index` (a dynamic one) a raw unordered access view of
/// `len` bytes of `buffer` from byte `offset` (a multiple of 16): a
/// root UAV with a size, whose accesses past it do nothing instead of
/// reaching whatever the host placed after the buffer.
pub(crate) fn raw_uav_at(&self, index: u32, buffer: &ID3D12Resource, offset: u64, len: u64) {
    let Some(host) = host() else { return };
    let Some(range) = raw_view_range(buffer, offset, len, &RAW_UAV_CUTS) else {
        self.null_raw_uav_at(index);
        return;
    };
    let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV {
                FirstElement: range.first,
                NumElements: range.elements,
                StructureByteStride: 0,
                CounterOffsetInBytes: 0,
                Flags: D3D12_BUFFER_UAV_FLAG_RAW,
            },
        },
    };
    // SAFETY: a slot of our heap and a live buffer covering the range.
    unsafe {
        host.device.CreateUnorderedAccessView(
            buffer,
            None::<&ID3D12Resource>,
            Some(&desc),
            self.at(index),
        )
    };
    self.put(index);
    self.clear_twin(index);
    self.write_stride(index, 1);
    self.keep_ref(index, Some(buffer));
}

/// Makes slot `index` (a dynamic one) a raw unordered access view of
/// nothing: reads give zeros, writes are dropped.
pub(crate) fn null_raw_uav_at(&self, index: u32) {
    let Some(host) = host() else { return };
    let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV {
                NumElements: 1,
                Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device.CreateUnorderedAccessView(
            None::<&ID3D12Resource>,
            None::<&ID3D12Resource>,
            Some(&desc),
            self.at(index),
        )
    };
    self.put(index);
    self.clear_twin(index);
    self.write_stride(index, 0);
    self.keep(index, None);
}

/// The shader-visible handle of slot `index`.
pub(crate) fn gpu_handle(&self, index: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
    D3D12_GPU_DESCRIPTOR_HANDLE {
        ptr: self.gpu + u64::from(self.view_place(index)) * u64::from(self.step),
    }
}

/// Makes slot `index` (a dynamic one) a constant buffer view of host
/// memory, `size` bytes at `gpu` of `buffer`, which the slot holds.
///
/// The list holds it too, until it is reset; the slot shows it until it
/// is made again, and a shader that picks the slot by an index it
/// computes from wrong data reads it through there. The list's scratch
/// chunks go back to the pool and are freed past its limit: session n02
/// lost the device to a page fault in the memory of three freed ones.
/// `VICTORY_SLOT_HOLDS=0`: only the list holds it, as before.
pub(crate) fn constant_at(&self, index: u32, buffer: &ID3D12Resource, gpu: u64, size: u32) {
    // SAFETY: a live buffer.
    let buffer_gpu = unsafe { buffer.GetGPUVirtualAddress() };
    self.constant_at_with_base(index, buffer, buffer_gpu, gpu, size);
}

/// Like [`HostHeap::constant_at`], reusing an already-fetched `buffer_gpu`
/// base address across a batch of slots targeting the same buffer.
pub(crate) fn constant_at_with_base(
    &self,
    index: u32,
    buffer: &ID3D12Resource,
    buffer_gpu: u64,
    gpu: u64,
    size: u32,
) {
    static HOLDS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let holds = *HOLDS.get_or_init(|| std::env::var_os("VICTORY_SLOT_HOLDS").is_none_or(|v| v != "0"));
    let Some(host) = host() else { return };
    let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
        BufferLocation: gpu,
        SizeInBytes: constant_bytes(size),
    };
    // SAFETY: a slot of our heap; the memory is the caller's.
    unsafe {
        host.device
            .CreateConstantBufferView(Some(&desc), self.at(index))
    };
    self.put(index);
    // A program that reads it as raw bytes reads its twin.
    let twin = self.twin(index).filter(|_| desc.SizeInBytes > 0);
    if let Some(twin) = twin {
        let first = (gpu - buffer_gpu) / 4;
        let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: first,
                    NumElements: desc.SizeInBytes / 4,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        // SAFETY: as above, and a slot of our heaps.
        unsafe { host.device.CreateShaderResourceView(buffer, Some(&raw), twin) };
    }
    self.twin_made(index, twin.is_some());
    self.write_stride(index, 0);
    // After the descriptor: what it showed is let go when nothing shows
    // it any more.
    self.keep_ref(index, holds.then_some(buffer));
}

/// Renderer port 5 (`crate::port_cbv`): makes slot `index` (a dynamic
/// one) show the constant buffer of `size` bytes at `gpu` of `buffer`
/// (title memory in place) with nothing copied: its raw twin a raw view
/// of those bytes, which translated shaders read; the slot itself a
/// constant buffer view of them where that can be (on 256 bytes), else a
/// null one. Whether the twin was made (`false`: the caller copies the
/// bytes as before).
pub(crate) fn constant_raw_at(&self, index: u32, buffer: &ID3D12Resource, gpu: u64, size: u32) -> bool {
    let Some(host) = host() else { return false };
    let Some(twin) = self.twin(index) else { return false };
    // SAFETY: a live buffer.
    let (base, width) = unsafe { (buffer.GetGPUVirtualAddress(), buffer.GetDesc().Width) };
    let Some((cbv, Some(raw))) = constant_descs(base, width, gpu, size) else {
        return false;
    };
    // SAFETY: slots of our heaps; the ranges lie in the live buffer (a
    // zero location makes a null constant buffer view).
    unsafe {
        host.device.CreateConstantBufferView(Some(&cbv), self.at(index));
        host.device.CreateShaderResourceView(buffer, Some(&raw), twin);
    }
    self.put(index);
    self.twin_made(index, true);
    self.write_stride(index, 0);
    self.keep(index, Some(buffer.clone()));
    true
}

/// Where a descriptor for slot `index` is made, then [`HostHeap::put`]:
/// a slot of this thread's in a heap the card does not see
/// ([`staged`]), or the slot itself.
pub(super) fn at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    staged(self.sampler, 0).unwrap_or_else(|| self.cpu(index))
}

/// The descriptor this thread made last ([`HostHeap::at`]) goes to slot
/// `index`.
pub(super) fn put(&self, index: u32) {
    let _ = self.visible_mip_keeps.take(index, None);
    self.copy_to(index, 0);
}

/// The raw twin this thread made last goes to that of slot `index`.
pub(super) fn put_twin(&self, index: u32) {
    if self.twin(index).is_some() {
        self.copy_to(self.raw + index, 1);
    }
}

pub(super) fn copy_to(&self, to: u32, which: u32) {
    #[cfg(feature = "diagnostics")]
    if let Some(written) = self.written.get(to as usize) {
        written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(from) = staged(self.sampler, which) {
        let (Some(host), Some(at)) = (host(), self.cpu_for_write(to)) else { return };
        let kind = if self.sampler {
            D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
        } else {
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        };
        // SAFETY: a slot of our heap, and one of this thread's heap slots.
        unsafe { host.device.CopyDescriptorsSimple(1, at, from, kind) };
    }
    self.publish_view_place(to);
}

pub(super) fn cpu(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    self.cpu_for_write(index)
        .unwrap_or_else(|| self.cpu_at(self.places.as_ref().expect("only remapped heaps exhaust places").sink()))
}

pub(super) fn cpu_for_write(&self, index: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    let at = if let Some(places) = &self.places {
        if let Some(at) = places.claim(index) {
            at
        } else {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| tracing::warn!(index, "no free place for a title descriptor; it reads null"));
            return None;
        }
    } else {
        index
    };
    // New memory the descriptor could show must be resident first.
    crate::host::settle();
    Some(self.cpu_at(at))
}

pub(super) fn cpu_at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: self.cpu + index as usize * self.step as usize,
    }
}

pub(super) fn has_view_place(&self, index: u32) -> bool {
    self.places.as_ref().is_none_or(|places| places.get(index).is_some())
}

pub(super) fn view_place(&self, index: u32) -> u32 {
    self.places.as_ref().map_or(index, |places| places.get(index).unwrap_or_else(|| places.null()))
}

pub(super) fn publish_view_place(&self, index: u32) {
    if self.places.is_some() {
        self.write_view_place(index, self.view_place(index));
    }
}

pub(super) fn release_view_place(&self, index: u32) {
    if let Some(places) = &self.places {
        places.release(index, || self.write_view_place(index, places.null()));
    }
}

pub(super) fn write_view_place(&self, index: u32, at: u32) {
    if index >= victory_shader::emit::SLOT_STRIDES_COUNT {
        return;
    }
    if let Some((_, _, data)) = &self.strides {
        // SAFETY: the placement table starts right after the strides
        // in this heap's upload buffer. Each entry is one aligned word.
        unsafe {
            let table = (*data as *mut u8).add(VIEW_PLACES_OFFSET as usize).cast::<std::sync::atomic::AtomicU32>();
            (*table.add(index as usize)).store(at, Ordering::Release);
        }
    }
}

/// The records last seen of the title's heap, `step` bytes each, held for
/// threads that compare what they read of its changed pages beside one
/// another ([`Copied::changes`]; `super::super::sync_heaps`: the title copies
/// records into its heap as bytes).
///
/// The page says only that something on it was written, and `mirror`
/// by itself would take every buffer or placed-texture record on it for
/// newly written each time (it leaves such a slot unmade until a draw
/// or a pass uses it): the texture queue's entry for the slot would
/// start again, and the buffer pass would look at 2,048 slots for one
/// that changed.
pub(crate) fn copied_begin(&self, step: usize) -> Copied<'_> {
    let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
    if copied.is_empty() {
        // Nothing there: a slot never looked at that holds nothing is
        // as it was.
        copied.resize(self.count as usize * step, 0);
    }
    let (at, len) = (copied.as_mut_ptr(), copied.len());
    Copied { at, len, step, _held: copied }
}

/// Whether new records of draws' tables are left to the draws
/// (`VICTORY_HEAP_SYNC=all`: every new record is mirrored at once, as
/// it first was).
///
/// The title builds each draw's tables in its heap by copying records
/// there as bytes: 60,000 to 210,000 a frame in its world (session
/// play-1125-0127), 0.9 microseconds each on the submitting thread and
/// 1.4 more in the buffer pass they were all handed to, 120 to 600 ms
/// of every frame, and the draws make what they read of them anyway.
pub(crate) fn copied_waits(&self) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_SYNC").is_none_or(|v| v != "all"))
}

/// Whether a draw read title slot `index` through a table within the
/// last few frames before `frame` ([`HostHeap::tabled`]): what it holds
/// is such a draw's to make.
pub(crate) fn copied_tabled(&self, index: u32, frame: u64) -> bool {
    if !self.copied_waits() {
        return false;
    }
    let stamp = self.tabled_stamp(index) & !TABLED_READ;
    let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
    stamp != 0 && now.wrapping_sub(stamp) & !TABLED_READ <= COPIED_FRAMES
}

/// New records the title copied into slots `slots` in `frame` wait for
/// the draw that may read them through a table.
pub(crate) fn copied_wait(&self, frame: u64, slots: Vec<u32>) {
    self.waiting.lock().unwrap_or_else(|e| e.into_inner()).push_back((frame, slots));
}

/// The slots that have waited long enough at `frame`
/// ([`HostHeap::copied_wait`]), each once.
pub(crate) fn copied_before(&self, frame: u64) -> Vec<u32> {
    let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    while waiting.front().is_some_and(|(written, _)| written + COPIED_GRACE <= frame) {
        out.extend(waiting.pop_front().into_iter().flat_map(|(_, slots)| slots));
    }
    drop(waiting);
    out.sort_unstable();
    out.dedup();
    out
}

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

pub(super) fn stamp_tabled_atomic(&self, index: u32, read: bool, frame: u64) {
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

pub(super) fn mirror_inner(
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
        && let Some([_, i, generation]) = super::super::record_at(handle)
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
    let record = (tag == VIEW_TAG).then(|| super::super::with_view_at(i, generation, |v| {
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
            super::super::wait_for(texture, handle);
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

/// Keep a slot's existing descriptor through a late rewrite that
/// would otherwise put the neutral texture in it. The texture pass
/// still sees the new guest record and uploads it in the usual way.
pub(super) fn keep_delayed_visible_mips(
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

pub(super) fn visible_mip_state(&self, index: u32) -> u32 {
    self.slot_state[index as usize].load(Ordering::Acquire)
}

/// Notes (or forgets) a slot holding a ray-tracing structure's view, for
/// [`HostHeap::refresh_tlas`]. Only with hardware ray tracing.
pub(super) fn note_tlas_slot(&self, index: u32, console_va: Option<u64>) {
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

/// Slot `index` is made from record `key` and stays so (0: not). Under
/// the lock of `made`.
pub(super) fn quick_is(&self, index: u32, key: u64) {
    if let Some(quick) = self.quick.get(index as usize) {
        quick.store(key, std::sync::atomic::Ordering::Release);
    }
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

pub(super) fn raw_in(&self, index: u32) -> Option<usize> {
    use windows::core::Interface;
    let kept = self.kept.get(index as usize)?.lock().unwrap_or_else(|e| e.into_inner());
    Some(kept.as_ref()?.as_raw() as usize)
}

/// What slot `index` views (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn shown(&self, index: u32) -> Option<ID3D12Resource> {
    self.kept_in(index)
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
    self.queue(super::super::queue_site::OTHER).slot_state(index, frame)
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
