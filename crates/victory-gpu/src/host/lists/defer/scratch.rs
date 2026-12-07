use super::*;

impl HostList {
/// A batched clamp was recorded: what shaders are declared to write
/// from here on is noted for [`HostList::batch_written`]
/// (`VICTORY_INDIRECT_BATCH=3`).
pub(crate) fn batch_opened(&self) {
    self.deferred().batch_writes = Some(crate::indirect::batch::WriteLog::default());
}

/// Shaders of the list write `len` bytes from title `address` on, in
/// memory no step is deferred for (title memory itself).
pub(crate) fn note_batch_write(&self, address: u64, len: u64) {
    if let Some(log) = &mut self.deferred().batch_writes {
        log.note(address, len);
    }
}

/// Whether shaders may have written any of `len` bytes from title
/// `address` on since the last batched clamp (true if none was noted).
pub(crate) fn batch_written(&self, address: u64, len: u64) -> bool {
    self.deferred().batch_writes.as_ref().is_none_or(|log| log.touches(address, len))
}

/// A read back: once the list has run, `rows` rows of `row` bytes go
/// from `buffer` (rows 256-byte pitched, see `PlacedFootprint::host_rows`)
/// to title memory at `dst`, pitched `pitch`. The buffer lives until
/// the list is reset.
pub(crate) fn defer_read_back(&self, buffer: crate::texback::ReadBack, dst: *mut u8, shape: crate::resource::ReadbackRows) {
    self.deferred().backs.push((buffer, dst as usize, shape));
}

#[cfg(test)]
pub(crate) fn defer_texture_back(&self, back: crate::texback::Back) {
    self.deferred().texture_backs.push(back);
}

/// Stores `what` (`bytes` of it) at `dst` once the list has run.
pub(crate) fn defer_write(&self, dst: *mut u8, what: crate::queue::Written, bytes: usize) {
    self.deferred().writes.push((dst as usize, what, bytes));
}

pub(crate) fn query_readback(&self) -> Option<(&ID3D12Resource, usize)> {
    self.query_readback.get_or_init(crate::query::readback).as_ref().map(|(buffer, data)| (buffer, *data))
}

pub(crate) fn taint_queries(&self) {
    if crate::query::enabled() {
        self.queries.lock().unwrap_or_else(|e| e.into_inner()).taint();
    }
}

/// A mapped upload buffer of at least `size` bytes, alive until the list
/// is reset: from a pool by size class ([`UPLOAD_SPARE`]), so that it may
/// hold what an earlier list wrote. Callers write or zero the bytes they
/// use and copy by offset, never the whole buffer.
pub(crate) fn upload(&self, host: &Host, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    // With [`card_steps`] the card may be the one that fills it.
    let shared = card_steps::stage() > 1;
    if upload_pool_most() > 0 {
        let class = size.max(64 << 10).next_power_of_two();
        let chunk = match take_upload(shared, class) {
            Some(chunk) => chunk,
            None => {
                let (buffer, data) = if shared { host.shared_buffer(class)? } else { host.upload_buffer(class)? };
                name(&buffer, || format!("list upload, pooled {class:#x}"));
                {
                    // SAFETY: a live buffer.
                    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                    Chunk { buffer, data: data as usize, gpu, wb: false }
                }
            }
        };
        let out = (chunk.buffer.clone(), chunk.data as *mut u8);
        self.deferred().pooled.push((chunk, class, shared));
        return Some(out);
    }
    // (Every caller writes all `size` bytes: one taken again may be.)
    let (buffer, data) = if shared {
        recycled(recycle::Kind::Shared, size, |size| host.shared_buffer(size))?
    } else {
        recycled(recycle::Kind::Upload, size, |size| host.upload_buffer(size))?
    };
    name(&buffer, || format!("list upload {size:#x}"));
    self.deferred().hold_upload(buffer.clone(), size);
    Some((buffer, data))
}

/// `len` bytes of scratch memory (256-byte aligned; CPU write-back `L0`
/// when `VICTORY_SCRATCH_WB=1`, otherwise write-combined upload memory)
/// alive until the list is reset: the host GPU address and the CPU pointer.
pub(crate) fn scratch(&self, len: u64) -> Option<(u64, *mut u8)> {
    let (_, gpu, _, data) = self.scratch_alloc(len, false)?;
    Some((gpu, data))
}

/// [`HostList::scratch`] and the buffer it lies in, for a descriptor
/// slot to hold: the slot outlives the list's use of it.
pub(crate) fn scratch_held(&self, len: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
    let (buffer, gpu, _, data) = self.scratch_alloc(len, true)?;
    Some((buffer.expect("need_buffer"), gpu, data))
}

/// [`HostList::scratch`]: the buffer, the offset in it and the CPU
/// pointer.
pub(in crate::host) fn scratch_at(&self, len: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
    let (buffer, _, at, data) = self.scratch_alloc(len, true)?;
    Some((buffer.expect("need_buffer"), at, data))
}

/// [`HostList::scratch`]: optional cloned buffer (only when `need_buffer`),
/// GPU virtual address, byte offset in the buffer, and CPU pointer.
pub(in crate::host) fn scratch_alloc(&self, len: u64, need_buffer: bool) -> Option<(Option<ID3D12Resource>, u64, u64, *mut u8)> {
    self.scratch_alloc_from(&self.scratch, len, need_buffer)
}

pub(in crate::host) fn scratch_alloc_from(
    &self,
    scratch: &Mutex<Scratch>,
    len: u64,
    need_buffer: bool,
) -> Option<(Option<ID3D12Resource>, u64, u64, *mut u8)> {
    let host = host()?;
    let mut s = scratch.lock().unwrap_or_else(|e| e.into_inner());
    let shared = s.shared;
    let len = len.max(1).next_multiple_of(256);
    if len > SCRATCH_CHUNK {
        drop(s);
        // One-shot streaming allocation (>4 MiB): stay write-combined for upload scratch to avoid L3 eviction.
        let (buffer, data) = if shared { host.shared_buffer(len)? } else { host.upload_buffer(len)? };
        name(&buffer, || format!("list {}scratch {len:#x}", if shared { "shared " } else { "" }));
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        let out_buf = need_buffer.then(|| buffer.clone());
        self.deferred().hold_upload(buffer, len);
        return Some((out_buf, gpu, 0, data));
    }
    // The chunk in use while `len` fits in what is left of it, else the
    // next one (a list's first chunk may be a small one).
    while s.current < s.chunks.len() && s.used + len > s.chunks[s.current].1 {
        (s.current, s.used) = (s.current + 1, 0);
    }
    if s.current == s.chunks.len() {
        let size = if scratch_pool() && s.chunks.is_empty() && len <= SCRATCH_FIRST {
            SCRATCH_FIRST
        } else {
            SCRATCH_CHUNK
        };
        let (chunk, size) = take_chunk_kind(host, size, !shared && scratch_wb(host), shared)?;
        s.chunks.push((chunk, size));
        s.used = 0;
    }
    let chunk = &s.chunks[s.current].0;
    let at = s.used;
    let gpu = chunk.gpu + at;
    let ptr = (chunk.data + at as usize) as *mut u8;
    let out_buf = need_buffer.then(|| chunk.buffer.clone());
    s.used += len;
    Some((out_buf, gpu, at, ptr))
}

/// The bytes of scratch chunks the list holds now (after a reset:
/// none while lists share their chunks).
pub(crate) fn scratch_kept(&self) -> u64 {
    [&self.scratch, &self.shared_scratch]
        .into_iter()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).chunks.iter().map(|c| c.1).sum::<u64>())
        .sum()
}

/// The resource and host address of the list's indirect-work budget,
/// zeroed at each submission of the list from the first use after a reset on.
pub(crate) fn budget(&self) -> Option<(&ID3D12Resource, u64)> {
    // (`VICTORY_BUDGET_PACK=1`: a slot of a shared buffer; memory stack by skornuta,
    // skornuta/victory-memory-stack 57fb136, GPL-3.0.)
    let budget = self.budget.get_or_init(Budget::new).as_ref()?;
    let (buffer, offset) = budget.place();
    let data = budget.data();
    let card = self.card_budget.get_or_init(|| self.make_card_budget()).as_ref();
    let mut deferred = self.deferred();
    if !deferred.budget_zeroed {
        deferred.budget_zeroed = true;
        let at = data;
        // SAFETY: the list's own mapped words, written before it runs.
        // The words after the budget hold what the clamp noted about the
        // list's last run (mesh dispatches: the largest group count
        // asked for, the groups asked in all; the records refused, the
        // largest cost; with the card's copy, as
        // the list's end copied them here): taken, then zeroed.
        let notes = Box::new(move || unsafe {
            let words = at as *mut u32;
            let (largest, all) = (words.add(1).read_volatile(), words.add(2).read_volatile());
            MESH_GROUPS[0].fetch_max(u64::from(largest), Ordering::Relaxed);
            MESH_GROUPS[1].fetch_add(u64::from(all), Ordering::Relaxed);
            let (refused, biggest) = (words.add(3).read_volatile(), words.add(4).read_volatile());
            BUDGET_NOTES[0].fetch_add(u64::from(refused), Ordering::Relaxed);
            BUDGET_NOTES[1].fetch_max(u64::from(biggest), Ordering::Relaxed);
            for k in 0..5 {
                words.add(k).write_volatile(0);
            }
        });
        deferred.copies.push(Step::Host(notes, (0, 0)));
        drop(deferred);
        if let Some(card) = card {
            self.zero_card_budget(card);
        }
    }
    // SAFETY: a live buffer; a packed budget lies `offset` into its own.
    let (resource, gpu) = unsafe {
        card.map_or_else(
            || (buffer, buffer.GetGPUVirtualAddress() + offset),
            |card| (card, card.GetGPUVirtualAddress()),
        )
    };
    Some((resource, gpu))
}

/// The budget's words in the card's own memory ([`card_budget`]), if
/// the list can zero them itself (`WriteBufferImmediate`).
pub(in crate::host) fn make_card_budget(&self) -> Option<ID3D12Resource> {
    if !card_budget() {
        return None;
    }
    self.list.cast::<ID3D12GraphicsCommandList2>().ok()?;
    let buffer = uav_pool::take_uav(host()?, uav_pool::CARD_BUDGET_BYTES)?;
    name(&buffer, || "indirect budget".to_owned());
    Some(buffer)
}

/// Records, before the list's first clamp, the zeroing of the card's
/// copy of the budget: common, written as a copy, then left for
/// unordered access until the list closes ([`HostList::card_budget_out`]).
pub(in crate::host) fn zero_card_budget(&self, card: &ID3D12Resource) {
    let Ok(list2) = self.list.cast::<ID3D12GraphicsCommandList2>() else {
        return;
    };
    // SAFETY: a live buffer.
    let at = unsafe { card.GetGPUVirtualAddress() };
    let zeros = [0u64, 4, 8, 12, 16].map(|offset| D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
        Dest: at + offset,
        Value: 0,
    });
    // SAFETY: an open list; the buffer is the list's own and in the
    // common state at the start of every recording.
    unsafe {
        crate::barstat::rb(&self.list, &[transition(
            card,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
        list2.WriteBufferImmediate(zeros.len() as u32, zeros.as_ptr(), None);
        crate::barstat::rb(&self.list, &[transition(
            card,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )]);
    }
}

/// Before the list closes, if this recording charged the card's copy
/// of the budget: its notes on mesh records go to the mapped words
/// (read at the next submission), and it goes back to common.
pub(in crate::host) fn card_budget_out(&self) {
    if !self.deferred().budget_zeroed || close_lean() >= 1 {
        return;
    }
    let (Some(Some(card)), Some(Some(budget))) =
        (self.card_budget.get(), self.budget.get())
    else {
        return;
    };
    let (mapped, offset) = budget.place();
    // SAFETY: an open list; both buffers are the list's own. The
    // mapped one is promoted from common to the copy destination.
    unsafe {
        crate::barstat::rb(&self.list, &[transition(
            card,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        self.list.CopyBufferRegion(mapped, offset + 4, card, 4, 16);
        crate::barstat::rb(&self.list, &[transition(
            card,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COMMON,
        )]);
    }
}
}
