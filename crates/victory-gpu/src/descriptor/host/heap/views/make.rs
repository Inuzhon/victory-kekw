use super::*;

impl HostHeap {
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
        let view = super::super::super::super::view_at(words[1], words[2])?;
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
}
