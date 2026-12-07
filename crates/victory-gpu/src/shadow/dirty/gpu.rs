use super::*;

impl Shadow {
pub(crate) fn graphics_copy(start: u64, len: u64) -> Option<Arc<Shadow>> {
    let buffer = card_room_for(len)?;
    let Some((staging, data)) = CardCpu::allocate(len) else {
        CARD_BYTES[0].fetch_sub(len, Ordering::Relaxed);
        return None;
    };
    crate::host::name(&buffer, || "shared title graphics heap".into());
    // SAFETY: this is a live D3D12 buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    let mut copy = Self::new(buffer, data, gpu, start, len);
    copy.heap_feed = true;
    copy.card = Some(Card {
        staging,
        before: std::sync::OnceLock::new(),
        before_lock: Mutex::new(()),
        dirty: Mutex::default(),
        sent: Mutex::default(),
        touched: Default::default(),
        me: std::sync::OnceLock::new(),
        size: len,
        counted: Some(&CARD_BYTES[0]),
    });
    let copy = Arc::new(copy);
    carded(&copy);
    Some(copy)
}

/// `[address, address + len)` cut to the buffer, as offsets in the copy.
pub(crate) fn inside(&self, address: usize, len: usize) -> (usize, usize) {
    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
    let from = address.clamp(start, end);
    (from - start, (address + len).clamp(from, end) - start)
}

/// Acquires shared locks on every [`MERGE_STRIPES`] bucket covering
/// title pages `[first_page, last_page)`, in strictly ascending stripe order.
pub(crate) fn merge_read_pages(&self, first_page: usize, last_page: usize) -> Vec<std::sync::RwLockReadGuard<'_, ()>> {
    let mut mask = merge_mask(first_page, last_page);
    let mut guards = Vec::with_capacity(mask.count_ones() as usize);
    while mask != 0 {
        let idx = mask.trailing_zeros() as usize;
        guards.push(self.merging[idx].read().unwrap_or_else(|e| e.into_inner()));
        mask &= mask - 1;
    }
    guards
}

/// Acquires exclusive locks on every [`MERGE_STRIPES`] bucket covering
/// title pages `[first_page, last_page)`, in strictly ascending stripe order.
pub(crate) fn merge_write_pages(&self, first_page: usize, last_page: usize) -> Vec<std::sync::RwLockWriteGuard<'_, ()>> {
    let mut mask = merge_mask(first_page, last_page);
    let mut guards = Vec::with_capacity(mask.count_ones() as usize);
    while mask != 0 {
        let idx = mask.trailing_zeros() as usize;
        guards.push(self.merging[idx].write().unwrap_or_else(|e| e.into_inner()));
        mask &= mask - 1;
    }
    guards
}

/// Shaders of `list` may write `[address, address + len)` of the copy
/// (unordered access): after the list's submission has run, the range
/// is copied back into title memory, where the title reads it; until
/// then no refresh copies title memory over it. Call after the
/// [`Shadow::refresh`] that gives the shaders the title's data.
///
/// shortcut: what shaders wrote is found by keeping the range's bytes
/// before the submission (a copy per declared range and submission);
/// a GPU-side dirty mask would save that if big ranges make it slow.
pub(crate) fn gpu_writes(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
    crate::streamed::invalidate(address as usize, len as usize);
    // A slot made before a longer window took the place of this one's
    // window may be what the shaders write through.
    self.forward(address, len, |before, address, len| before.gpu_writes(list, address, len));
    #[cfg(feature = "diagnostics")]
    crate::facewatch::wrote(self.face_side(), address, len);
    // In place the shaders write title memory itself: no snapshot, no
    // compare, nothing to copy back, and no wait on its account.
    // shortcut: another host copy of the same bytes (a title buffer
    // inside this one with a copy of its own, a texture in it) is not
    // told: the card's writes are not seen by write watching.
    if self.place.is_some() {
        list.note_batch_write(address, len);
        // In place the shaders write title memory itself: no snapshot, no compare and nothing
        // to copy back. The range is still declared, so the copy machinery and the late waits
        // know a flight may write these title bytes: a CPU step that reads them (a refresh of
        // an overlapping copy, a fill of upload memory, a buffer copy) then waits for the
        // flight instead of reading ahead of the GPU's writes.
        // shortcut (pre-existing, not placement's): a host copy of the same bytes that a
        // shader writes through a *different* copy is not told: the card's writes are not
        // seen by write watching.
        self.written.store(true, Ordering::Relaxed);
        let len = len.min(self.left(address));
        list.defer_gpu_write(self, address as usize, len as usize);
        return;
    }
    // Only the WC size exclusion is waived for the diagnosed output.
    // Class exclusions and directly mapped copies retain their rules.
    let wc_cutoff = wc_no_back_cutoff().filter(|_| !self.needs_skin_writeback());
    // `VICTORY_UNIFIED_BACK`: the memory class of each piece decides.
    if unified_back().is_some() {
        self.written.store(true, Ordering::Relaxed);
        let wc_left = if wc_pieces_any() {
            wc_cutoff.is_some_and(|min| self.len >= min) || self.mapped && !self.window
        } else {
            (self.card.is_some() && wc_cutoff.is_some_and(|min| self.len >= min)
                || self.mapped && !self.window)
                && (wc_pieces() || self.write_combined())
        };
        if wc_left {
            self.back_tiled_write(address as usize, len.min(self.left(address)) as usize);
        }
        for (a, b) in unified_pieces(address, len.min(self.left(address)), false, wc_left, Some(self)) {
            list.defer_gpu_write(self, a as usize, (b - a) as usize);
        }
        return;
    }
    // Write-combined title memory, which the title's CPU does not read
    // (`VICTORY_WC_NO_BACK`, and always for `VICTORY_WC_BAR`'s copies,
    // which the CPU would read through the bus): what shaders write stays
    // on the card.
    if (self.card.is_some() && wc_cutoff.is_some_and(|min| self.len >= min)
        || wc_no_back_pc() && self.card.is_none() && !self.mapped && wc_cutoff.is_some_and(|min| self.len >= min)
        || self.mapped && !self.window)
        && self.write_combined()
    {
        let clamped = len.min(self.left(address));
        self.back_tiled_write(address as usize, clamped as usize);
        list.note_batch_write(address, clamped);
        self.written.store(true, Ordering::Relaxed);
        WC_LEFT.fetch_add(clamped, Ordering::Relaxed);
        if unified_stats() {
            unified_pieces(address, clamped, true, false, None);
        }
        return;
    }
    self.written.store(true, Ordering::Relaxed);
    let len = len.min(self.left(address));
    if unified_stats() {
        unified_pieces(address, len, false, false, None);
    }
    list.defer_gpu_write(self, address as usize, len as usize);
}

/// Shaders of `list` may write `[address, address + len)` through an
/// unordered-access view. Unlike [`Shadow::gpu_writes`] (which also serves
/// explicit host-recorded `CopyBufferRegion` destinations), this subtracts
/// sub-ranges whose title page protection forbids GPU writes
/// ([`title_memory_gpu_readonly`]) when `VICTORY_GPU_RO_SKIP` is enabled.
pub(crate) fn shader_writes(self: &Arc<Self>, list: &HostList, address: u64, len: u64, pipeline: usize) {
    let _ = pipeline;
    if self.place.is_some() {
        list.note_batch_write(address, len);
        return;
    }
    let wc_cutoff = wc_no_back_cutoff().filter(|_| !self.needs_skin_writeback());
    // `VICTORY_UNIFIED_BACK`: the memory class of each piece decides.
    if unified_back().is_some() {
        let len = len.min(self.left(address));
        if len == 0 {
            return;
        }
        self.written.store(true, Ordering::Relaxed);
        let wc_left = if wc_pieces_any() {
            wc_cutoff.is_some_and(|min| self.len >= min) || self.mapped && !self.window
        } else {
            (self.card.is_some() && wc_cutoff.is_some_and(|min| self.len >= min) || self.mapped && !self.window)
                && (wc_pieces() || self.write_combined())
        };
        if wc_left {
            self.back_tiled_write(address as usize, len as usize);
        }
        for (a, b) in unified_pieces(address, len, false, wc_left, Some(self)) {
            #[cfg(feature = "diagnostics")]
            crate::host::wide_write(a, b - a, pipeline);
            list.defer_gpu_write(self, a as usize, (b - a) as usize);
        }
        return;
    }
    if (self.card.is_some() && wc_cutoff.is_some_and(|min| self.len >= min)
        || wc_no_back_pc() && self.card.is_none() && !self.mapped && wc_cutoff.is_some_and(|min| self.len >= min)
        || self.mapped && !self.window)
        && self.write_combined()
    {
        let clamped = len.min(self.left(address));
        self.back_tiled_write(address as usize, clamped as usize);
        list.note_batch_write(address, clamped);
        self.written.store(true, Ordering::Relaxed);
        WC_LEFT.fetch_add(clamped, Ordering::Relaxed);
        if unified_stats() {
            unified_pieces(address, clamped, true, false, None);
        }
        return;
    }
    let len = len.min(self.left(address));
    if len == 0 {
        return;
    }
    if unified_stats() {
        unified_pieces(address, len, false, false, None);
    }
    if gpu_ro_skip()
        && let Some(ranges) = writable_subranges(address, len)
    {
        let kept: u64 = ranges.iter().map(|&(a, b)| b - a).sum();
        let clipped = len - kept;
        GPU_RO_LEFT.fetch_add(clipped, Ordering::Relaxed);
        {
            static LOGGED: Mutex<Option<std::collections::HashSet<(u64, u64)>>> = Mutex::new(None);
            let mut seen = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
            let set = seen.get_or_insert_with(Default::default);
            if set.len() < 64 && set.insert((address, len)) {
                let kept_desc: Vec<String> = ranges.iter().map(|&(a, b)| format!("{a:#x}..{b:#x}")).collect();
                tracing::info!(
                    declared = format_args!("{address:#x}..{:#x}", address + len),
                    clipped_mb = format_args!("{:.1}", clipped as f64 / 1e6),
                    kept = kept_desc.join(", "),
                    "shader UAV write clipped GPU-read-only prefix/sub-range (VICTORY_GPU_RO_SKIP=0 disables)"
                );
            }
        }
        if !ranges.is_empty() {
            self.written.store(true, Ordering::Relaxed);
            for (a, b) in ranges {
                #[cfg(feature = "diagnostics")]
                crate::host::wide_write(a, b - a, pipeline);
                list.defer_gpu_write(self, a as usize, (b - a) as usize);
            }
        }
        return;
    }
    self.written.store(true, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    crate::host::wide_write(address, len, pipeline);
    list.defer_gpu_write(self, address as usize, len as usize);
}

/// Whether all of the copy's title memory was asked for write-combined
/// ([`title_memory_write_combined`]); found once.
pub(crate) fn write_combined(&self) -> bool {
    // 0 unknown, 1 no, 2 yes.
    match self.wc.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let wc = is_write_combined(self.start, self.len);
            self.wc.store(if wc { 2 } else { 1 }, Ordering::Relaxed);
            if wc {
                tracing::info!(
                    start = format_args!("{:#x}", self.start),
                    len = format_args!("{:#x}", self.len),
                    "write-combined title memory: what shaders write in its copy is not copied back (VICTORY_WC_NO_BACK)"
                );
            }
            wc
        }
    }
}
}
