use super::*;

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
}
