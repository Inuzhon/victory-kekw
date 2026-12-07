use super::*;

impl Kin {
/// Whether the slot goes on showing what it shows, by [`keep_shown`].
pub(super) fn kept(self, keep: u8) -> bool {
    match self {
        Kin::Same => true,
        Kin::Moved | Kin::Sized => keep >= 1,
        Kin::Other => keep >= 2,
        Kin::None => false,
    }
}
}


impl MipKeepStage {
pub(super) fn prior_state(self) -> Option<u32> {
    match self {
        Self::Mirror => None,
        Self::Ahead(state) | Self::After(state) | Self::OlderSubmissions { state, .. } => Some(state),
    }
}

pub(super) fn after(self) -> u64 {
    match self {
        Self::OlderSubmissions { after, .. } => after,
        _ => 0,
    }
}

pub(super) fn reason(self, reused: bool) -> &'static str {
    match (self, reused) {
        (Self::Mirror, _) => "mirror_keep_visible_mips",
        (Self::Ahead(_), false) => "show_ahead_keep_visible_mips",
        (Self::After(_), false) => "show_after_keep_visible_mips",
        (Self::Ahead(_), true) => "show_ahead_reuse_visible_mips",
        (Self::After(_), true) => "show_after_reuse_visible_mips",
        (Self::OlderSubmissions { .. }, false) => "older_submits_keep_visible_mips",
        (Self::OlderSubmissions { .. }, true) => "older_submits_reuse_visible_mips",
    }
}
}


impl VisibleMipEvidence {
pub(super) fn applies(&self, keys: [u64; 2], handle: u64, state: u32, present: u64, now: u64) -> bool {
    self.keys == keys && self.handle == handle && self.state == state && self.live(present, now)
}

pub(super) fn live(&self, present: u64, now: u64) -> bool {
    // The V22 handlers ran 6–8 ms apart in the same present. Allow
    // half a frame at 30 FPS, never into another present.
    present == self.present && now.saturating_sub(self.checked_at) <= 16_000
}
}


impl VisibleMipKeeps {
pub(super) fn slot(&self, index: u32) -> Option<&VisibleMipKeepSlot> {
    let slot = &self.slots.get()?[index as usize % VISIBLE_MIP_KEEP_SLOTS];
    (slot.index.load(Ordering::Acquire) == index + 1).then_some(slot)
}

pub(super) fn get(&self, index: u32) -> Option<VisibleMipEvidence> {
    let slot = self.slot(index)?;
    let saved = slot.evidence.lock().unwrap_or_else(|e| e.into_inner());
    (slot.index.load(Ordering::Relaxed) == index + 1).then_some(*saved).flatten()
}

pub(super) fn take(&self, index: u32, keep_if_guest_key: Option<u64>) -> Option<VisibleMipEvidence> {
    let slot = self.slot(index)?;
    let mut saved = slot.evidence.lock().unwrap_or_else(|e| e.into_inner());
    if slot.index.load(Ordering::Relaxed) != index + 1
        || saved.as_ref().is_some_and(|proof| Some(proof.keys[1]) == keep_if_guest_key)
    {
        return None;
    }
    slot.index.store(0, Ordering::Release);
    saved.take()
}

pub(super) fn advance(&self, index: u32, prior: VisibleMipEvidence, state: u32) -> bool {
    let Some(slot) = self.slot(index) else { return false };
    let mut saved = slot.evidence.lock().unwrap_or_else(|e| e.into_inner());
    if slot.index.load(Ordering::Relaxed) != index + 1 || *saved != Some(prior) {
        return false;
    }
    *saved = Some(VisibleMipEvidence { state, ..prior });
    true
}

pub(super) fn remember(&self, index: u32, evidence: VisibleMipEvidence, present: u64, now: u64) {
    if !evidence.live(present, now) {
        return;
    }
    let slots = self.slots.get_or_init(|| Box::new(std::array::from_fn(|_| VisibleMipKeepSlot::default())));
    let slot = &slots[index as usize % VISIBLE_MIP_KEEP_SLOTS];
    let mut saved = slot.evidence.lock().unwrap_or_else(|e| e.into_inner());
    *saved = Some(evidence);
    slot.index.store(index + 1, Ordering::Release);
}
}


impl<'a> MovedMips<'a> {
pub(super) fn new(old: &'a View, new: &View) -> Option<Self> {
    if kin(old, new) != Kin::Moved {
        return None;
    }
    let (View::Placed(false, resource, from), View::Placed(false, _, to)) = (old, new) else {
        return None;
    };
    if from[1] != D3D12_SRV_DIMENSION_TEXTURE2D.0 as u32 || from[6] != 0
        || from[..4] != to[..4] || from[6..10] != to[6..10] || from[12..] != to[12..]
    {
        return None;
    }
    let first_mip = from[4];
    let layout = crate::resource::moved_texture_layout(resource)?;
    let end = layout.desc.mips;
    let reaches_end = |first: u32, count: u32| first < end && (count == u32::MAX || first.checked_add(count) == Some(end));
    if !reaches_end(first_mip, from[5]) || !reaches_end(to[4], to[5]) || to[4] > first_mip {
        return None;
    }
    let layout_from = crate::resource::read_from(&layout, first_mip);
    let prefix_bytes = usize::try_from(layout.bytes_from(layout_from)).ok()?;
    let visible_bytes = layout.mips[first_mip as usize..].iter()
        .map(|mip| mip.width as usize * mip.height as usize * layout.desc.element_bytes as usize)
        .sum::<usize>();
    let address = |desc: &[u32]| usize::try_from(u64::from(desc[10]) | u64::from(desc[11]) << 32).ok();
    let (old_address, new_address) = (address(from)?, address(to)?);
    if old_address == 0 || new_address == 0 || visible_bytes == 0
        || visible_bytes > prefix_bytes || prefix_bytes > MOVED_MIP_PREFIX_LIMIT
    {
        return None;
    }
    old_address.checked_add(prefix_bytes)?;
    new_address.checked_add(prefix_bytes)?;
    Some(Self { resource, layout, first_mip, layout_from, prefix_bytes, visible_bytes, old_address, new_address })
}

pub(super) fn old_copy(&self) -> Option<std::sync::Arc<crate::resource::HostTexture>> {
    crate::resource::try_placed_copy(self.old_address as u64, self.resource)
}

pub(super) fn read_pair(&self, old_len: usize) -> (Option<MipPrefixRead>, Option<MipPrefixRead>) {
    // Keep both mappings in place while taking the snapshots. A busy
    // remap can make either snapshot unavailable. Title writes can
    // still run while these mapping guards are held.
    let old_map = crate::watch::title_memory_reading_of_now(self.old_address, old_len);
    let new_map = crate::watch::title_memory_reading_of_now(self.new_address, self.prefix_bytes);
    let old = old_map.as_ref().map(|_| read_mip_prefix(self.old_address, old_len));
    let new = new_map.as_ref().map(|_| read_mip_prefix(self.new_address, self.prefix_bytes));
    (old, new)
}

pub(super) fn matches_kept(&self, kept: &ID3D12Resource) -> Option<HeldMipMatch> {
    use windows::core::Interface;

    let copy = self.old_copy()?;
    if copy.texture.as_raw() != kept.as_raw() || copy.tiled.is_some() || copy.aliased_rt.is_some() {
        return None;
    }
    let (first, digest) = (*copy.holds.try_lock().ok()?)?;
    if !(copy.base..=self.layout_from).contains(&first) {
        return None;
    }
    let bytes = usize::try_from(self.layout.bytes_from(first)).ok()?;
    if !(self.prefix_bytes..=MOVED_MIP_PREFIX_LIMIT).contains(&bytes) {
        return None;
    }
    if !reserve_mip_read(bytes + self.prefix_bytes) {
        return None;
    }
    let _zone = victory_trace::tracy_zone!("Textures verify visible mip bytes");
    self.old_address.checked_add(bytes)?;
    let (old, new) = self.read_pair(bytes);
    let (old, new) = (old.as_ref()?.complete()?, new.as_ref()?.complete()?);
    // The layout is the same at both addresses, so an exact tiled
    // prefix match already covers every visible block. Hash the whole
    // old upload range, even when it started at a larger mip.
    if &old[..self.prefix_bytes] != new || crate::texture::digest(old) != digest {
        return None;
    }
    // Holds records staging bytes and can be set before the GPU copy
    // completes. The digest corroborates the old slot's staging bytes,
    // not a post-fence certificate of the texture on the GPU.
    if !std::sync::Arc::ptr_eq(&copy, &self.old_copy()?)
        || *copy.holds.try_lock().ok()? != Some((first, digest))
    {
        return None;
    }
    Some(HeldMipMatch { serial: copy.serial, base: copy.base, first, bytes })
}
}


impl MipPrefixRead {
pub(super) fn complete(&self) -> Option<&[u8]> {
    (self.amount == self.bytes.len()).then_some(self.bytes.as_slice())
}
}


impl Copied<'_> {
/// The slots of `records` (as the title has them now, from slot `first`
/// on) that are not the ones last seen, which they are from here on.
/// (`records`: as the caller read them, through the kernel, which fails on
/// a page the title unmapped meanwhile where a read in place would fault:
/// the title unmaps heap pages too.)
///
/// # Safety
/// No other call beside this one has any of these slots.
pub(crate) unsafe fn changes(&self, first: u32, records: &[u8], out: &mut Vec<u32>) {
    let at = first as usize * self.step;
    let end = (at + records.len()).min(self.len);
    if at >= end {
        return;
    }
    // SAFETY: within the records held; the caller's slots alone.
    let last = unsafe { std::slice::from_raw_parts_mut(self.at.add(at), end - at) };
    changed_records(last, &records[..end - at], self.step, first, out);
}

/// As [`Copied::changes`] for the `count` records of title memory at
/// `title` (slot `first` on), 32 bytes each, read where they are, each
/// once ([`crate::safecopy::changed`]); `bits` is room. False when a page
/// of them could not be read: those before it are done, the others
/// stay as last seen.
///
/// # Safety
/// As [`Copied::changes`]; `title` is title memory (read by a copy that
/// fails where a page is not there).
pub(crate) unsafe fn changes_in_place(&self, first: u32, title: *const u8, count: usize, bits: &mut Vec<u64>, out: &mut Vec<u32>) -> bool {
    let at = first as usize * self.step;
    let count = count.min(self.len.saturating_sub(at) / 32);
    if self.step != 32 || count == 0 {
        return true;
    }
    bits.clear();
    bits.resize(count.div_ceil(64), 0);
    // SAFETY: within the records held; the caller's slots alone.
    let whole = unsafe { crate::safecopy::changed(title, self.at.add(at), count, bits) };
    for (n, &word) in bits.iter().enumerate() {
        let mut word = word;
        while word != 0 {
            out.push(first + (n * 64) as u32 + word.trailing_zeros());
            word &= word - 1;
        }
    }
    whole
}

/// The `count` records last seen from slot `first` on (fewer where the
/// heap ends).
///
/// # Safety
/// As [`Copied::changes`]: no other call beside this one has any of
/// these slots.
pub(crate) unsafe fn seen(&self, first: u32, count: usize) -> &[u8] {
    let at = (first as usize * self.step).min(self.len);
    let len = (count * self.step).min(self.len - at);
    // SAFETY: within the records held; the caller's slots alone.
    unsafe { std::slice::from_raw_parts(self.at.add(at), len) }
}
}


impl ListViews {
pub(super) fn new() -> Option<ListViews> {
    let host = host()?;
    // SAFETY: plain object creation.
    unsafe {
        let heap: ID3D12DescriptorHeap = host
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: Self::SLOTS,
                ..Default::default()
            })
            .ok()?;
        let step = host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let start = heap.GetCPUDescriptorHandleForHeapStart().ptr;
        LIST_VIEW_SLOTS.with(|range| range.set((start, start + Self::SLOTS as usize * step)));
        Some(ListViews { recording: 0, heap, step, start, made: Default::default() })
    }
}

pub(super) fn slot(&self, i: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    debug_assert!(i < Self::SLOTS && !windows::core::Interface::as_raw(&self.heap).is_null());
    D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.start + i as usize * self.step }
}
}
