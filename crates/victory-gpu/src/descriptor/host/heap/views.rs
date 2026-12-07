use super::super::*;

impl HostHeap {
pub(crate) fn new(sampler: bool, count: u32) -> Option<Self> {
    Self::new_with(sampler, count, None, dynamic_slots_override())
}

pub(crate) fn new_with(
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
pub(crate) fn fill_null(&self, kind: D3D12_DESCRIPTOR_HEAP_TYPE, total: u32) -> windows::core::Result<()> {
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
pub(crate) fn null_sampler(&self, index: u32) {
    null_sampler(self.at(index));
    self.put(index);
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

pub(crate) fn addresses_offset(&self) -> usize {
    view_addresses_offset(self.places.is_some()) as usize
}

pub(crate) fn view_addresses_gpu(&self) -> Option<u64> {
    self.strides_gpu().map(|gpu| gpu + self.addresses_offset() as u64)
}

/// The table's buffer, for a list to hold.
pub(crate) fn strides_buffer(&self) -> Option<&ID3D12Resource> {
    self.strides.as_ref().map(|s| &s.0)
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
pub(crate) fn take_kept(&self, slots: &DynamicSlots, at: u32, n: u32, retired: &mut Vec<ID3D12Resource>) {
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
        let view = super::super::super::view_at(words[1], words[2])?;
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
pub(crate) fn copy_from(&self, to: u32, from: D3D12_CPU_DESCRIPTOR_HANDLE) {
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
pub(crate) fn twin(&self, index: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    (index < self.twins.len() as u32).then(|| staged(self.sampler, 1).unwrap_or_else(|| self.cpu(self.raw + index)))
}

/// The raw twin of slot `index` was made by this thread ([`make_twinned`]),
/// or is a null view if it was not.
pub(crate) fn twin_made(&self, index: u32, made: bool) {
    if !made {
        return self.clear_twin(index);
    }
    if let Some(shown) = self.twins.get(index as usize) {
        self.put_twin(index);
        shown.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The raw twin of slot `index` is a null view again.
pub(crate) fn clear_twin(&self, index: u32) {
    if let Some(made) = self.twins.get(index as usize)
        && made.swap(false, std::sync::atomic::Ordering::Relaxed)
    {
        null_buffer_view(self.at(self.raw + index));
        self.put(self.raw + index);
    }
}

/// Slot `index` now views `resource` (or nothing of the host's).
pub(crate) fn keep(&self, index: u32, resource: Option<ID3D12Resource>) {
    if let Some(old) = self.replace_kept(index, Self::kept_id(resource.as_ref()), || resource) {
        crate::host::retire_resource(old);
    }
}

/// As [`HostHeap::keep`], borrowing `resource` so a repeat neither clones
/// its `AddRef` nor takes the slot's lock with `VICTORY_QUICK_KEEP=1`.
pub(crate) fn keep_ref(&self, index: u32, resource: Option<&ID3D12Resource>) {
    let id = Self::kept_id(resource);
    if id != 0 && self.kept_ids.get(index as usize).is_some_and(|kept| kept.load(Ordering::Acquire) == id) {
        return;
    }
    if let Some(old) = self.replace_kept(index, id, || resource.cloned()) {
        crate::host::retire_resource(old);
    }
}

pub(crate) fn kept_id(resource: Option<&ID3D12Resource>) -> usize {
    use windows::core::Interface;
    resource.map_or(0, |resource| resource.as_raw() as usize)
}

/// Publish any change to the actual owner and its identity under the same
/// slot lock, including detaching dynamic slots before they are recycled.
/// The caller retires the old owner after the relevant locks are released.
pub(crate) fn replace_kept(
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
pub(crate) fn kept_in(&self, index: u32) -> Option<ID3D12Resource> {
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
pub(crate) fn at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    staged(self.sampler, 0).unwrap_or_else(|| self.cpu(index))
}

/// The descriptor this thread made last ([`HostHeap::at`]) goes to slot
/// `index`.
pub(crate) fn put(&self, index: u32) {
    let _ = self.visible_mip_keeps.take(index, None);
    self.copy_to(index, 0);
}

/// The raw twin this thread made last goes to that of slot `index`.
pub(crate) fn put_twin(&self, index: u32) {
    if self.twin(index).is_some() {
        self.copy_to(self.raw + index, 1);
    }
}

pub(crate) fn copy_to(&self, to: u32, which: u32) {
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

pub(crate) fn cpu(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    self.cpu_for_write(index)
        .unwrap_or_else(|| self.cpu_at(self.places.as_ref().expect("only remapped heaps exhaust places").sink()))
}

pub(crate) fn cpu_for_write(&self, index: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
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

pub(crate) fn cpu_at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: self.cpu + index as usize * self.step as usize,
    }
}

pub(crate) fn has_view_place(&self, index: u32) -> bool {
    self.places.as_ref().is_none_or(|places| places.get(index).is_some())
}

pub(crate) fn view_place(&self, index: u32) -> u32 {
    self.places.as_ref().map_or(index, |places| places.get(index).unwrap_or_else(|| places.null()))
}

pub(crate) fn publish_view_place(&self, index: u32) {
    if self.places.is_some() {
        self.write_view_place(index, self.view_place(index));
    }
}

pub(crate) fn release_view_place(&self, index: u32) {
    if let Some(places) = &self.places {
        places.release(index, || self.write_view_place(index, places.null()));
    }
}

pub(crate) fn write_view_place(&self, index: u32, at: u32) {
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
        && let Some([_, i, generation]) = super::super::super::record_at(handle)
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
    let record = (tag == VIEW_TAG).then(|| super::super::super::with_view_at(i, generation, |v| {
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
            super::super::super::wait_for(texture, handle);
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

/// Slot `index` is made from record `key` and stays so (0: not). Under
/// the lock of `made`.
pub(crate) fn quick_is(&self, index: u32, key: u64) {
    if let Some(quick) = self.quick.get(index as usize) {
        quick.store(key, std::sync::atomic::Ordering::Release);
    }
}

pub(crate) fn raw_in(&self, index: u32) -> Option<usize> {
    use windows::core::Interface;
    let kept = self.kept.get(index as usize)?.lock().unwrap_or_else(|e| e.into_inner());
    Some(kept.as_ref()?.as_raw() as usize)
}

/// What slot `index` views (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn shown(&self, index: u32) -> Option<ID3D12Resource> {
    self.kept_in(index)
}
}
