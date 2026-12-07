use super::*;

impl HostHeap {
#[cfg(feature = "diagnostics")]
pub(crate) fn slot_binding(&self, index: u32, key: u64) -> slot_history::Binding {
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
pub(crate) fn before_slot_publish(&self, index: u32, shown: u64) -> Option<slot_history::Binding> {
    if self.sampler || index >= self.count || slot_history::active().is_none() {
        return None;
    }
    Some(self.slot_binding(index, shown))
}

#[cfg(feature = "diagnostics")]
pub(crate) fn after_slot_publish(
    &self, index: u32, old: Option<slot_history::Binding>, [handle, guest_key]: [u64; 2], reason: &'static str, after: u64,
) {
    self.record_slot_publish(index, old, [handle, guest_key], reason, after, None);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn record_slot_publish(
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

/// The queue of textures picked by index, locked by place `site`
/// (`super::super::super::super::queue_site`); the lock taken, a wait for it, and how long
/// the places that hold it for many slots held it are counted
/// (`super::super::LOCK_WAITS`, `super::super::super::super::QUEUE_LOCK`).
pub(crate) fn queue(&self, site: usize) -> QueueGuard<'_> {
    use super::super::super::super::queue_site::{DUE, MADE_DUE, STALE};
    use std::sync::atomic::Ordering::Relaxed;
    let queue = match self.textures.try_lock() {
        Ok(queue) => queue,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let started = std::time::Instant::now();
            let queue = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            super::super::super::super::QUEUE_LOCK[1][site].fetch_add(super::super::super::super::waited(0, started), Relaxed);
            queue
        }
    };
    super::super::super::super::QUEUE_LOCK[0][site].fetch_add(1, Relaxed);
    let held = matches!(site, DUE | MADE_DUE | STALE).then(|| (site, std::time::Instant::now()));
    QueueGuard { queue, held }
}

/// Whether the queue holds title slot `index`, by its marks
/// ([`QueueMarks`]), without its lock; `None`: ask the queue (the marks
/// are not used, or do not reach the slot).
pub(crate) fn queued(&self, index: u32) -> Option<bool> {
    if !queue_marks() {
        return None;
    }
    self.marks.get(index).map(|write| write != 0)
}
}
