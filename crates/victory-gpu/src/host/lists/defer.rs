use super::super::*;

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

/// A device-local unordered-access buffer of at least `size` bytes for
/// clamped indirect arguments, reused across executions and resets of the
/// list. Smaller buffers replaced mid-list stay alive until
/// [`HostList::reset`].
pub(crate) fn indirect_scratch(&self, size: u64) -> Option<ID3D12Resource> {
    let needed = size.max(crate::ahead::SIZE);
    let mut slot = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((buffer, cap)) = &*slot
        && *cap >= needed
    {
        return Some(buffer.clone());
    }
    let prev = slot.as_ref().map_or(0, |(_, cap)| *cap);
    let alloc = uav_pool::uav_bucket_size(prev.saturating_mul(2).max(needed));
    let buffer = uav_pool::take_uav(host()?, alloc)?;
    name(&buffer, || format!("indirect arguments {alloc:#x}"));
    let old = slot.replace((buffer.clone(), alloc));
    drop(slot);
    if let Some((old_buf, old_cap)) = old {
        // It ends the list common, as every scratch buffer does.
        self.indirect_common(&old_buf);
        self.deferred().retired_uavs.push((old_buf, old_cap));
    }
    Some(buffer)
}

/// Where the next batch of clamped records goes: a device-local buffer
/// the list keeps from recording to recording, the batch's place in it
/// and the state the buffer is in. Every batch of a recording has a place
/// of its own: the executions before it may still read theirs.
pub(crate) fn batch_place(&self) -> Option<(ID3D12Resource, u32, D3D12_RESOURCE_STATES)> {
    use crate::indirect::batch::{JOBS, SLOT};
    let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
    let (buffer, i) = ((args.1 / BATCHES) as usize, args.1 % BATCHES);
    if buffer == args.0.len() {
        // One a list that has run gave back ([`HostList::reset`]), else a
        // new one.
        let spare = BATCH_SPARES.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let made = match spare {
            Some(spare) => spare,
            None => {
                let size = uav_pool::BATCH_ARGS_BYTES;
                let made = uav_pool::take_uav(host()?, size)?;
                name(&made, || format!("indirect batches {size:#x}"));
                made
            }
        };
        args.0.push(made);
    }
    args.1 += 1;
    // (Its first batch finds it as the recording before left it:
    // `batches_common`.)
    let state = if i == 0 { D3D12_RESOURCE_STATE_COMMON } else { D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT };
    Some((args.0[buffer].clone(), i * JOBS * SLOT, state))
}

/// Before the list closes: the buffers of `HostList::between` go back to
/// the common state, so repeated submissions and pool reuse find them so.
pub(in crate::host) fn between_common(&self) {
    let between = std::mem::take(&mut self.deferred().between_uavs);
    if between.is_empty() {
        return;
    }
    let barriers: Vec<D3D12_RESOURCE_BARRIER> = between
        .iter()
        .map(|(b, _)| transition(b, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON))
        .collect();
    // SAFETY: an open list and live buffers this recording left in
    // `COPY_SOURCE`.
    unsafe { self.list.ResourceBarrier(&barriers) };
    self.deferred().retired_uavs.extend(between);
}

/// Before the list closes: the scratch buffers of the batched clamps go
/// back to the common state, where the next recording expects them.
pub(in crate::host) fn batches_common(&self) {
    let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
    let used = std::mem::take(&mut args.1).div_ceil(BATCHES) as usize;
    if close_lean() >= 2 {
        return;
    }
    let barriers: Vec<D3D12_RESOURCE_BARRIER> = args.0[..used]
        .iter()
        .map(|b| transition(b, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COMMON))
        .collect();
    if !barriers.is_empty() {
        // SAFETY: an open list and live buffers this recording left in
        // `INDIRECT_ARGUMENT`.
        unsafe { crate::barstat::rb(&self.list, &barriers) };
    }
}

/// Moves `scratch` back to the common state if a clamp left it readable
/// as indirect arguments ([`HostList::indirect_readable`]): where the
/// list's first clamp expects it. Done before the list closes and before
/// a bigger scratch buffer replaces it: one barrier per list (where
/// there was one per indirect execution), and the list ends as it
/// begins however it is submitted.
pub(in crate::host) fn indirect_common(&self, scratch: &ID3D12Resource) {
    {
        let mut deferred = self.deferred();
        if deferred.indirect_readable != scratch.as_raw() as usize {
            return;
        }
        deferred.indirect_readable = 0;
    }
    let barrier = transition(
        scratch,
        D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
        D3D12_RESOURCE_STATE_COMMON,
    );
    // SAFETY: an open list and a live buffer this recording left in
    // `INDIRECT_ARGUMENT`.
    unsafe { crate::barstat::rb(&self.list, &[barrier]) };
}

/// The state the list's indirect scratch buffer `scratch` is in at this
/// point of the recording: indirect arguments if a clamp in this
/// recording left it so ([`HostList::indirect_readable`]), otherwise
/// common: the state a buffer is made in, and the one a recording
/// leaves it in when it closes or replaces it ([`HostList::indirect_common`]).
pub(crate) fn indirect_state(&self, scratch: &ID3D12Resource) -> D3D12_RESOURCE_STATES {
    if self.deferred().indirect_readable == scratch.as_raw() as usize {
        D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
    } else {
        D3D12_RESOURCE_STATE_COMMON
    }
}

/// A clamp recorded in this list left `scratch` readable as indirect
/// arguments. It stays so for every execution that reads it, until the
/// next clamp moves it back to unordered access.
pub(crate) fn indirect_readable(&self, scratch: &ID3D12Resource) {
    self.deferred().indirect_readable = scratch.as_raw() as usize;
}

/// Keeps `object` until the list is reset, after its last execution:
/// what it gives back when dropped is used again only then (the scratch
/// memory of `crate::hwrt`'s structure builds).
pub(crate) fn hold(&self, object: Box<dyn Send>) {
    self.deferred().held.push(object);
}

/// Keeps `object` alive until the list is reset.
pub(crate) fn keep(&self, object: &impl Interface) {
    if let Ok(object) = object.cast::<windows::core::IUnknown>() {
        self.deferred().kept.push(object);
    }
}

#[allow(dead_code)] // DLSS-only path
pub(crate) fn keep_fg_snapshot(&self, snapshot: std::sync::Arc<crate::streamline::FgSnapshot>) {
    self.deferred().fg_snapshots.push(snapshot);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_dlss_capture(&self, pair: crate::capture::dlss::Pair) {
    self.deferred().dlss_capture.push(pair);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_material_probe(&self, probe: crate::capture::material::Probe) {
    self.deferred().material_probes.push(probe);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn gbuffer_captures(&self) -> usize {
    self.deferred().gbuffer_capture.len()
}

#[cfg(feature = "diagnostics")]
pub(crate) fn matches_gbuffer_start(&self, burst: usize, serials: [u64; 2]) -> bool {
    self.deferred().gbuffer_capture.first().is_some_and(|sample| sample.same_group(burst, serials))
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_gbuffer_capture(&self, sample: crate::capture::dlss::GBufferSample) {
    self.deferred().gbuffer_capture.push(sample);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn has_gbuffer_depth(&self) -> bool {
    self.deferred().gbuffer_depth.is_some()
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_gbuffer_depth(&self, sample: crate::capture::dlss::DepthSample) {
    self.deferred().gbuffer_depth = Some(sample);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn first_gbuffer_pre_resolve(&self) -> bool {
    !std::mem::replace(&mut self.deferred().gbuffer_pre_resolve_attempted, true)
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_gbuffer_pre_resolve(&self, sample: crate::capture::dlss::PreResolveSample) {
    self.deferred().gbuffer_pre_resolve = Some(sample);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_gbuffer_cbv(
    &self,
    sample: crate::capture::dlss::CbvSample,
    third_draw: Option<Box<crate::capture::dlss::ThirdDrawSample>>,
) {
    let mut deferred = self.deferred();
    if let Some(third_draw) = third_draw.and_then(|draw| draw.confirmed(&sample)) {
        deferred.gbuffer_third_draw = Some(third_draw);
    }
    deferred.gbuffer_cbv.push(sample);
}

/// Counts only the immediate native ExecuteIndirect calls of the
/// selected pipeline, across this recording of the list.
#[cfg(feature = "diagnostics")]
pub(crate) fn note_gbuffer_native_mesh(&self) -> Option<crate::capture::dlss::ThirdDrawPrefix> {
    use crate::capture::dlss;

    let ordinal = dlss::native_draw_ordinal()?;
    let mut deferred = self.deferred();
    deferred.gbuffer_native_mesh_calls = deferred.gbuffer_native_mesh_calls.saturating_add(1);
    if deferred.gbuffer_native_mesh_calls as usize != ordinal || deferred.gbuffer_early_alias {
        return None;
    }
    let prefix = dlss::third_draw_prefix(&deferred.gbuffer_cbv, ordinal)?;
    if deferred.copies.iter().any(|step| matches!(step, Step::Placed(_))) {
        return None;
    }
    Some(prefix)
}

/// An explicit aliasing barrier can invalidate assumptions made from the
/// ordinary texture state table.
#[cfg(feature = "diagnostics")]
pub(crate) fn note_early_rt_alias(&self) {
    use crate::capture::dlss;
    if dlss::early_rt1_enabled() || dlss::third_draw_enabled() {
        self.deferred().gbuffer_early_alias = true;
    }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn early_rt1_at_close(
    &self,
) -> Option<(crate::capture::dlss::EarlyRt1Mark, std::sync::Arc<crate::resource::HostTexture>)> {
    let mark = {
        let deferred = self.deferred();
        let mark = crate::capture::dlss::early_rt1_mark(&deferred.gbuffer_cbv)?;
        if deferred.gbuffer_early_alias || deferred.gbuffer_pre_resolve.is_some()
            || deferred.copies.iter().any(|step| matches!(step, Step::Placed(_)))
        {
            return None;
        }
        mark
    };
    let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
    let (_, _, texture) = states.values().find(|(_, state, texture)| {
        texture.serial == mark.rt1_serial && *state == D3D12_RESOURCE_STATE_RENDER_TARGET.0 as u32
    })?;
    Some((mark, texture.clone()))
}

/// Runs `work` when the list is submitted, in order with its copies.
/// `work` may write title memory (refreshes after it copy again).
pub(crate) fn defer(&self, work: impl Fn() + Send + 'static) {
    let mut deferred = self.deferred();
    deferred.copies.push(Step::Run(Box::new(work)));
    deferred.title_written();
    drop(deferred);
    self.changed_something();
}

/// As [`HostList::defer`], for work that writes only host memory.
pub(crate) fn defer_host(&self, work: impl Fn() + Send + 'static) {
    self.deferred().copies.push(Step::Host(Box::new(work), (0, 0)));
}

/// As [`HostList::defer_host`], for work that reads `len` bytes of title
/// memory at `from`.
pub(crate) fn defer_host_read(&self, from: usize, len: usize, work: impl Fn() + Send + 'static) {
    self.deferred().copies.push(Step::Host(Box::new(work), (from, from + len)));
}

/// Brings a texture's staging buffer up to date when the list is
/// submitted, keeping it alive until the list is reset.
pub(crate) fn defer_texture(&self, staging: std::sync::Arc<crate::texture::Staging>) {
    self.deferred().copies.push(Step::Texture(staging));
}

/// Runs the list's submission-time steps; refreshes go into `batch`
/// (the title's big buffers, a 174 MB one among them, are read by most
/// lists of a submission, through many ranges). Copies and fills that
/// `taken` names (by their place) are left out: they are done on the
/// card ([`card_steps`]). `n`: the list's place in the submission.
pub(in crate::host) fn run_deferred(&self, batch: &mut Batch, air: &[(usize, usize)], n: usize, taken: impl Fn(usize) -> bool) {
    #[cfg(feature = "diagnostics")]
    use crate::copystat::{C, add};
    // The time and the bytes of the copies and fills, some 13,000 a
    // frame between 20,000 refreshes: summed here and added once.
    let (mut us, mut bytes) = (std::time::Duration::ZERO, 0u64);
    let mut cpu_constants = 0;
    #[cfg(feature = "diagnostics")]
    let (mut copies, mut refreshes, mut refreshed) = (0u64, 0u64, 0u64);
    for (i, step) in self.deferred().copies.iter().enumerate() {
        if let &Step::Copy(dst, src, len) = step {
            if taken(i) {
                batch.flush_copy();
                continue;
            }
            #[cfg(feature = "diagnostics")]
            {
                copies += 1;
            }
            if join_copies() && batch.join_copy((dst, src, len)) {
                bytes += len as u64;
                continue;
            }
            batch.flush_copy();
            batch.fill();
            batch.title_written();
            batch.copy = Some((dst, src, len));
            if !join_copies() {
                batch.flush_copy();
            }
            bytes += len as u64;
            continue;
        }
        batch.flush_copy();
        if matches!(step, Step::Fill(..)) && taken(i) {
            continue;
        }
        let (started, copied) = match step {
            &Step::Copy(_, _, _) => unreachable!(),
            &Step::Fill(dst, src, len, ref to) => {
                cpu_constants += u64::from(matches!(to, Some(card_steps::FillTo::Slot(..))));
                #[cfg(feature = "diagnostics")]
                {
                    copies += 1;
                }
                crate::port::filled(src, len);
                if let Some(f) = batch.forwards.iter().find(|f| f.fill == (n, i))
                    && let Some(from) = batch.kept.iter().find(|k| k.0 == f.copy).and_then(|k| k.1.get(f.at..f.at + len))
                {
                    let started = std::time::Instant::now();
                    // (A kept copy too short for the fill, as an earlier
                    // submission's could be, is not taken: the fill reads
                    // title memory below.)
                    // SAFETY: the fill's upload memory, `len` bytes.
                    unsafe { std::ptr::copy_nonoverlapping(from.as_ptr(), dst as *mut u8, len) };
                    place::STATS[4].fetch_add(1, Ordering::Relaxed);
                    (started, len)
                } else if wide_fills() {
                    batch.fills.push((dst, src, len));
                    bytes += len as u64;
                    continue;
                } else {
                    let started = std::time::Instant::now();
                    copy_mapped(dst as *mut u8, src as *const u8, len, false);
                    (started, len)
                }
            }
            Step::Placed(p) => {
                let started = std::time::Instant::now();
                if crate::heap_marks::on() && crate::descriptor::in_shader_heap(p.dst, p.len) {
                    crate::heap_marks::prep_wrote();
                }
                let free = !touches(air, p.src, p.src + p.len) && !touches(air, p.dst, p.dst + p.len);
                batch.fill();
                if free {
                    batch.title_written();
                }
                let kept = batch.forwards.iter().any(|f| f.copy == (n, i));
                match p.prepare(free, kept) {
                    Some((bytes, true)) => {
                        if kept {
                            batch.kept.push(((n, i), bytes.clone()));
                        }
                        batch.placed.push((p.shadow.clone(), p.dst, bytes));
                    }
                    Some((bytes, false)) if kept => batch.kept.push(((n, i), bytes)),
                    _ => {}
                }
                (started, p.len)
            }
            Step::Refresh(shadow, address, len) => {
                #[cfg(feature = "diagnostics")]
                {
                    refreshes += 1;
                    refreshed += *len as u64;
                }
                batch.add(shadow, *address, *len);
                continue;
            }
            Step::Run(work) | Step::Host(work, _) => {
                batch.fill();
                #[cfg(feature = "diagnostics")]
                let run_started = std::time::Instant::now();
                if matches!(step, Step::Run(_)) {
                    batch.title_written();
                    // (It may write anywhere, a heap's records too.)
                    if crate::heap_marks::on() {
                        crate::heap_marks::prep_wrote();
                    }
                }
                let _step = crate::timeline::span("a step of ours");
                work();
                // It wrote title memory, where is not known here: the
                // submission's one asking ends, later refreshes ask anew.
                if matches!(step, Step::Run(_)) {
                    crate::watch::ask_once_end();
                }
                #[cfg(feature = "diagnostics")]
                {
                    add(C::Runs, 1);
                    add(C::RunUs, run_started.elapsed().as_micros() as u64);
                }
                continue;
            }
            Step::GpuWrite(shadow, address, len) => {
                // The shaders start from the title's data: this copy's
                // pending refresh first. The other copies' wait for
                // the next flush of all (flushing all of them at every
                // range a dispatch writes made thousands of write-watch
                // askings a frame).
                batch.flush_one(shadow);
                #[cfg(feature = "diagnostics")]
                add(C::GpuWrites, 1);
                if batch.note_gpu_write(shadow, *address, *len) {
                    #[cfg(feature = "diagnostics")]
                    let snapshot = std::time::Instant::now();
                    shadow.writing(*address, *len);
                    #[cfg(feature = "diagnostics")]
                    add(C::SnapshotUs, snapshot.elapsed().as_micros() as u64);
                }
                continue;
            }
            Step::Texture(staging) => {
                if batch.texture_due(staging) {
                    batch.due.push(staging.clone());
                    if !wide_textures() {
                        batch.refresh_textures();
                    }
                }
                continue;
            }
            Step::Plane((_, len), fill) => {
                let started = std::time::Instant::now();
                fill();
                PREPARING[2].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
                PREPARING[3].fetch_add(*len as u64, Ordering::Relaxed);
                continue;
            }
        };
        us += started.elapsed();
        bytes += copied as u64;
    }
    PREPARING[0].fetch_add(us.as_micros() as u64, Ordering::Relaxed);
    card_steps::cpu_constants(cpu_constants);
    PREPARING[1].fetch_add(bytes, Ordering::Relaxed);
    crate::cores::log::note(crate::cores::log::COPIES, us.as_micros() as u64);
    SPLIT[7].fetch_add(us.as_nanos() as u64, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    {
        add(C::Copies, copies);
        add(C::CopyBytes, bytes);
        add(C::Refreshes, refreshes);
        add(C::RefreshBytes, refreshed);
    }
}
}
