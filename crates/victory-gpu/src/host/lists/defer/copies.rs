use super::*;

impl HostList {
pub(in crate::host) fn deferred(&self) -> std::sync::MutexGuard<'_, Deferred> {
    self.deferred.lock().unwrap_or_else(|e| e.into_inner())
}

/// Copies `len` bytes from `src` to `dst` when the list is submitted.
pub(crate) fn defer_copy(&self, dst: *mut u8, src: *const u8, len: usize) {
    let mut deferred = self.deferred();
    let copy_dst = dst as usize;
    deferred.placed_written.retain(|(a, b, _)| *b <= copy_dst || *a >= copy_dst.saturating_add(len));
    COPIES_JOINED[0].fetch_add(1, Ordering::Relaxed);
    // A copy that goes on where the one recorded just before it ended,
    // source and destination both: with `join_copies` the two are one
    // step.
    if let Some(Step::Copy(d, s, n)) = deferred.copies.last_mut()
        && continues((*d, *s, *n), (dst as usize, src as usize, len))
    {
        COPIES_JOINED[1].fetch_add(1, Ordering::Relaxed);
        if join_copies() {
            *n += len;
            return;
        }
    }
    deferred
        .copies
        .push(Step::Copy(dst as usize, src as usize, len));
    deferred.title_written();
    self.changed_something();
}

/// Copies `len` bytes of title memory at `src` into the list's upload
/// memory at `dst` when the list is submitted.
pub(crate) fn defer_fill(&self, dst: *mut u8, src: *const u8, len: usize) {
    self.deferred()
        .copies
        .push(Step::Fill(dst as usize, src as usize, len, None));
}

/// The host address of `len` bytes of scratch memory that hold the title
/// memory at `src` as of the list's submission: one fill for every ask
/// until the list next writes title memory.
pub(crate) fn fill_scratch(&self, src: *const u8, len: u64) -> Option<u64> {
    let key = (src as usize, len as usize);
    let known = self.deferred().filled.get(&key).copied();
    if known.is_some() {
        return known;
    }
    if card_steps::stage() > 0
        && scratch_shared()
        && let Some(gpu) = self.fill_scratch_shared(key, src, len)
    {
        return Some(gpu);
    }
    let (gpu, to) = self.scratch(len)?;
    self.defer_fill(to, src, len as usize);
    self.deferred().filled.insert(key, gpu);
    Some(gpu)
}

pub(in crate::host) fn fill_scratch_shared(&self, key: (usize, usize), src: *const u8, len: u64) -> Option<u64> {
    let (buffer, gpu, at, to) = self.scratch_alloc_from(&self.shared_scratch, len, true)?;
    let fill = card_steps::FillTo::Buffer(buffer.expect("need_buffer"), at);
    let mut deferred = self.deferred();
    deferred.copies.push(Step::Fill(to as usize, src as usize, len as usize, Some(fill)));
    deferred.filled.insert(key, gpu);
    Some(gpu)
}

/// Scratch memory that holds the `len` bytes of title memory at `src` as
/// of the list's submission, for the constant view in `slot` (a title
/// heap's address, and the slot): the buffer and the GPU address.
/// `VICTORY_CBV_ONCE=1`: the constant views of the same bytes share one
/// copy until the list next writes title memory. Without it every view
/// has a copy of its own, even when many views point at the same bytes.
/// A shared copy
/// is filled on the CPU, not by the card ([`card_steps`]), which makes
/// a slot show its own copy.
pub(crate) fn constants_held(&self, src: *const u8, len: u64, slot: (usize, u32)) -> Option<(ID3D12Resource, u64)> {
    let key = (src as usize, len as usize);
    if cbv_once() {
        let mut deferred = self.deferred();
        if let Some((buffer, gpu, to, shared)) = deferred.constants.get(&key).cloned() {
            // Its fill, one of the last steps: no longer the card's.
            let left = shared
                || deferred.copies.iter_mut().rev().take(256).any(|step| match step {
                    Step::Fill(dst, _, _, fill_to) if *dst == to => {
                        *fill_to = None;
                        true
                    }
                    _ => false,
                });
            if left {
                if !shared && let Some(known) = deferred.constants.get_mut(&key) {
                    known.3 = true;
                }
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::CbvShared, 1);
                return Some((buffer, gpu));
            }
        }
    }
    let (buffer, gpu, to) = self.scratch_held(len)?;
    self.defer_constants(to, src, len as usize, slot);
    if cbv_once() {
        self.deferred().constants.insert(key, (buffer.clone(), gpu, to as usize, false));
    }
    Some((buffer, gpu))
}

/// As [`HostList::defer_fill`], for upload memory that only `slot` (a
/// title heap's address, and the slot) shows.
pub(in crate::host) fn defer_constants(&self, dst: *mut u8, src: *const u8, len: usize, slot: (usize, u32)) {
    self.deferred()
        .copies
        .push(Step::Fill(dst as usize, src as usize, len, Some(card_steps::FillTo::Slot(slot.0, slot.1))));
}

/// As [`HostList::defer_fill`], for the beginning of a buffer
/// [`HostList::upload`] made.
pub(crate) fn defer_fill_buffer(&self, buffer: &ID3D12Resource, dst: *mut u8, src: *const u8, len: usize) {
    let to = (card_steps::stage() > 1).then(|| card_steps::FillTo::Buffer(buffer.clone(), 0));
    self.deferred().copies.push(Step::Fill(dst as usize, src as usize, len, to));
}

/// Brings `[address, address + len)` of a buffer's host copy up to date
/// when the list is submitted (once per range until a title copy
/// intervenes), keeping the copy alive until the list is reset.
pub(crate) fn defer_refresh(
    &self,
    shadow: &std::sync::Arc<crate::shadow::Shadow>,
    address: usize,
    len: usize,
) {
    let mut deferred = self.deferred();
    let key = (std::sync::Arc::as_ptr(shadow) as usize, address, len);
    if deferred.refreshed.insert(key) {
        deferred
            .copies
            .push(Step::Refresh(shadow.clone(), address, len));
    }
}

/// Shaders of the list write `[address, address + len)` of a buffer's
/// host copy: copied back into title memory once the list has run.
/// Declared once until the list next writes title memory (but with
/// `VICTORY_DECLARE_ONCE=0`): the dispatches of a frame declared the
/// same ranges thousands of times, each a step of its own.
pub(crate) fn defer_gpu_write(
    &self,
    shadow: &std::sync::Arc<crate::shadow::Shadow>,
    address: usize,
    len: usize,
) {
    let mut deferred = self.deferred();
    if let Some(log) = &mut deferred.batch_writes {
        log.note(address as u64, len as u64);
    }
    let key = (std::sync::Arc::as_ptr(shadow) as usize, address, len);
    if deferred.gpu_written.insert(key) || !declare_once() {
        deferred.copies.push(Step::GpuWrite(shadow.clone(), address, len));
    }
}
}
