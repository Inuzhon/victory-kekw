use super::*;

/// Title texture `resource` was given its host copy (called under that
/// texture's own lock: nothing else is locked here).
#[cfg(windows)]
pub(crate) fn texture_made(resource: usize) {
    let mut made = MADE_LATE.lock().unwrap_or_else(|e| e.into_inner());
    made.push(resource);
    HAS_MADE_LATE.store(true, std::sync::atomic::Ordering::Release);
}

/// The slot at `handle` was written with a view of texture `resource`,
/// which has no host copy: it waits for one.
#[cfg(windows)]
pub(crate) fn wait_for(resource: usize, handle: u64) {
    /// A texture with more slots waiting than this is in use for all we
    /// know (its views are being copied about): its host copy is made.
    const MOST: usize = 64;
    let many = {
        let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
        let slots = waiting.entry(resource).or_default();
        if !slots.contains(&handle) {
            slots.push(handle);
        }
        slots.len() > MOST
    };
    // A small texture written through unordered access alone may be taken
    // from the heap by index only, by the programs that write it and those
    // that read it: no list would ever name it, and the slot would wait for
    // ever (`crate::resource::made_with_its_view`).
    static UNORDERED_NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = !many && crate::resource::made_with_its_view(resource as This);
    if now {
        let n = UNORDERED_NOW.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::info!(
                n,
                "host copies made for small unordered-access textures when their views were written into the view heap, since the start (VICTORY_UNORDERED_NOW_KB)"
            );
        }
    }
    if many || now {
        // Makes it, and notes it made.
        let _ = crate::resource::host_copy(resource as This);
    } else if !crate::resource::host_waits(resource as This) {
        // Made by another thread since the slot was looked at: that making
        // may have been taken by `make_waiting` before this slot was noted.
        texture_made(resource);
    }
}

/// Makes the host slots that waited for a texture's host copy, for the
/// textures made since the last call. Called before a submission runs, by
/// the thread that submits: a slot is read when a list runs.
#[cfg(windows)]
pub(crate) fn make_waiting() {
    if !HAS_MADE_LATE.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let made = {
        let mut guard = MADE_LATE.lock().unwrap_or_else(|e| e.into_inner());
        HAS_MADE_LATE.store(false, std::sync::atomic::Ordering::Release);
        std::mem::take(&mut *guard)
    };
    for resource in made {
        let handles = WAITING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&resource);
        for handle in handles.into_iter().flatten() {
            // Only if the slot still holds a view of that texture: the
            // title may have written it since (and a view of another
            // texture without a host copy must go on waiting).
            // (Looked up first: the handle is read only while its heap is
            // there.)
            // (The heap stays while the lock is held: `mirror`.)
            let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
            let Some(&(_, _, at)) = heaps.iter().find(|&&(start, end, _)| (start..end).contains(&handle)) else {
                continue;
            };
            // SAFETY: a registered heap, live while the lock is held.
            let heap = unsafe { &*(at as *const Heap) };
            let Some(index) = heap.index(handle) else {
                continue;
            };
            let same = match view(handle) {
                Some(View::Shader(r, _) | View::Unordered(r, _, _)) => r == resource,
                _ => false,
            };
            if same && let Some(Some(host)) = heap.host.get() {
                host.mirror(index, handle, true);
            }
        }
    }
}

/// For `crate::resource::slot_evict`: of the host textures `raws` (raw
/// pointer to title texture), those shown only by title slots a draw makes
/// again by itself (`HostHeap::slots_showing`), with their descriptor identities.
/// A texture any other slot shows is left out (the third result
/// counts them). So is one any of whose slots a draw's table showed after
/// frame `cutoff` (the second result counts them): a texture drawn through
/// a table every frame never asks for its host copy again, so its last use
/// is old although it is on screen. The fourth result: with
/// `VICTORY_SAMPLED_MARKS=1`, the textures left out for the third reason
/// that no shader marked since `cutoff` through any of their slots, and no
/// table showed (`crate::sampled`): those eviction could take if it trusted
/// the marks. With `VICTORY_SAMPLED_EVICT=1` it does, for those whose
/// other slots are all a draw's to make again: their slots picked by index
/// come with the others, flagged as indexed, and are queued again
/// once a shader reads them (`crate::sampled::evicted`).
#[cfg(windows)]
#[allow(clippy::type_complexity)]
pub(crate) fn evictable_slots(
    raws: &std::collections::HashMap<usize, usize>,
    frame: u64,
    cutoff: u64,
) -> (std::collections::HashMap<usize, Vec<EvictionSlot>>, u64, u64, Vec<usize>) {
    let set: std::collections::HashSet<usize> = raws.keys().copied().collect();
    let mut by_texture: std::collections::HashMap<usize, Vec<EvictionSlot>> = std::collections::HashMap::new();
    let mut blocked = std::collections::HashSet::new();
    // Blocked for another reason than being picked by index.
    let mut other = std::collections::HashSet::new();
    let mut seen = std::collections::HashSet::new();
    let mut sampled = std::collections::HashSet::new();
    {
        // (The heaps stay while the lock is held: `mirror`.)
        let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
        for &(_, _, at) in heaps.iter() {
            // SAFETY: a registered heap, live while the lock is held.
            let Some(Some(host)) = unsafe { &*(at as *const Heap) }.host.get() else {
                continue;
            };
            for (index, raw, key, ok, lately, indexed) in host.slots_showing(&set, frame, cutoff) {
                if lately {
                    seen.insert(raw);
                }
                if crate::sampled::sampled_since(index, cutoff).unwrap_or(true) {
                    sampled.insert(raw);
                }
                if ok || indexed {
                    by_texture.entry(raw).or_default().push(EvictionSlot { heap: at, heap_id: host.id(), index, indexed, key });
                }
                if !ok {
                    blocked.insert(raw);
                }
                if !ok && !indexed {
                    other.insert(raw);
                }
            }
        }
    }
    let kept = seen.iter().filter(|raw| !blocked.contains(raw)).count() as u64;
    let cold = blocked
        .iter()
        .filter(|raw| !sampled.contains(raw) && !seen.contains(raw))
        .filter_map(|raw| raws.get(raw).copied())
        .collect();
    let trusted = crate::sampled::evict_on();
    by_texture.retain(|raw, _| {
        !seen.contains(raw) && (!blocked.contains(raw) || trusted && !other.contains(raw) && !sampled.contains(raw))
    });
    (
        by_texture.into_iter().filter_map(|(raw, slots)| Some((*raws.get(&raw)?, slots))).collect(),
        kept,
        blocked.len() as u64,
        cold,
    )
}

/// For slot eviction aside (`crate::resource`, `VICTORY_SLOT_EVICT_ASIDE`):
/// whether every one of `slots`, found by
/// [`evictable_slots`] a while ago to show host texture `raw`, still does
/// and may still be put back to waiting
/// ([`host::HostHeap::slot_still_evictable`]); with a slot picked by index
/// among them, also that no shader marked any of them since `cutoff`
/// (`crate::sampled`), as [`evictable_slots`] asked. A heap gone since: no.
#[cfg(windows)]
pub(crate) fn slots_still_evictable(raw: usize, slots: &[EvictionSlot], frame: u64, cutoff: u64) -> bool {
    let indexed = slots.iter().any(|slot| slot.indexed);
    if indexed && !crate::sampled::evict_on() {
        return false;
    }
    // (The heaps stay while the lock is held: `mirror`.)
    let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
    slots.iter().all(|slot| {
        let at = slot.heap;
        if !heaps.iter().any(|&(_, _, h)| h == at) {
            return false;
        }
        if indexed && crate::sampled::sampled_since(slot.index, cutoff).unwrap_or(true) {
            return false;
        }
        // SAFETY: a registered heap, live while the lock is held.
        let heap = unsafe { &*(at as *const Heap) };
        heap.host
            .get()
            .and_then(|h| h.as_ref())
            .is_some_and(|host| host.slot_still_evictable(slot, raw, frame, cutoff))
    })
}

/// Puts the slots of title texture `resource` back to waiting for its host
/// copy ([`evictable_slots`]): null now, made again when the texture is
/// ([`make_waiting`]) or after the draw that reads them through a table.
/// Returns how many slots were reset and whether a slot was busy or had
/// changed ([`HostHeap::texture_slot_evicted`]). In that case the copy stays.
#[cfg(windows)]
pub(crate) fn evict_slots(resource: usize, raw: usize, slots: &[EvictionSlot]) -> (u64, bool) {
    let (mut n, mut changed) = (0, false);
    for slot in slots {
        let EvictionSlot { heap: at, index, indexed, .. } = *slot;
        // (The heap stays while the lock is held: `mirror`.)
        let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
        if !heaps.iter().any(|&(_, _, h)| h == at) {
            continue;
        }
        // SAFETY: a registered heap, live while the lock is held.
        let heap = unsafe { &*(at as *const Heap) };
        let (Some(handle), Some(Some(host))) = (heap.handle(index), heap.host.get()) else {
            continue;
        };
        let Some(evicted) = host.texture_slot_evicted(slot, raw) else {
            changed = true;
            continue;
        };
        if evicted {
            drop(heaps);
            if indexed {
                crate::sampled::evicted(at, index);
            }
            let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
            let handles = waiting.entry(resource).or_default();
            if !handles.contains(&handle) {
                handles.push(handle);
            }
            n += 1;
        }
    }
    (n, changed)
}

#[cfg(all(test, windows))]
pub(crate) fn with_texture_eviction_heap<T>(test: impl FnOnce(usize, &host::HostHeap) -> T) -> T {
    #[repr(C)]
    struct HeapWithPlacement {
        desc: HeapDesc,
        placement: Placement,
    }
    let spec = HeapWithPlacement {
        desc: HeapDesc { kind: VIEWS_KIND, count: 1, flags: SHADER_VISIBLE, nodes: 0 },
        placement: Placement { address: 0, size: 0 },
    };
    let mut at = std::ptr::null();
    assert_eq!(create_heap(std::ptr::null(), &spec.desc, &HEAP_IIDS[0], &mut at), crate::object::S_OK);
    let result = {
        let host = heap(at).host().expect("test descriptor heap");
        test(at as usize, host)
    };
    assert_eq!(release(at), 0);
    result
}

/// For `crate::resource::reclaim_dead_render_targets`: of the idle dead
/// (superseded or unmapped) render-target copies in `raws` (raw `ID3D12Resource`
/// pointer -> title `Resource` address), returns those shown solely by title
/// non-sampler slots that no draw table showed and (when sampled marks are
/// active) no shader sampled since `cutoff`.
#[cfg(windows)]
pub(crate) fn evictable_dead_rt_slots(
    raws: &std::collections::HashMap<usize, usize>,
    frame: u64,
    cutoff: u64,
) -> std::collections::HashMap<usize, Vec<(usize, u32)>> {
    let set: std::collections::HashSet<usize> = raws.keys().copied().collect();
    let mut by_texture: std::collections::HashMap<usize, Vec<(usize, u32)>> = std::collections::HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let mut other = std::collections::HashSet::new();
    {
        // (The heaps stay while the lock is held: `mirror`.)
        let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
        for &(_, _, at) in heaps.iter() {
            // SAFETY: a registered heap, live while the lock is held.
            let Some(Some(host)) = unsafe { &*(at as *const Heap) }.host.get() else {
                continue;
            };
            for (index, raw, _key, ok, lately, indexed) in host.slots_showing(&set, frame, cutoff) {
                if lately || crate::sampled::sampled_since(index, cutoff) == Some(true) {
                    seen.insert(raw);
                }
                if ok || indexed {
                    by_texture.entry(raw).or_default().push((at, index));
                } else {
                    other.insert(raw);
                }
            }
        }
    }
    by_texture.retain(|raw, _| !seen.contains(raw) && !other.contains(raw));
    by_texture
        .into_iter()
        .filter_map(|(raw, slots)| Some((*raws.get(&raw)?, slots)))
        .collect()
}

/// Resets title descriptor slots still pinning a dead render-target host copy
/// (`expected_raw`) back to null and records them in `WAITING` (so a rare reuse
/// remakes them via [`texture_made`]), without re-queuing them into the sampled
/// texture pass. Returns `(reset_count, busy)`.
#[cfg(windows)]
pub(crate) fn evict_dead_rt_slots(
    resource: usize,
    expected_raw: usize,
    slots: &[(usize, u32)],
) -> (u64, bool) {
    let (mut n, mut busy) = (0, false);
    for &(at, index) in slots {
        // (The heap stays while the lock is held: `mirror`.)
        let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
        if !heaps.iter().any(|&(_, _, h)| h == at) {
            continue;
        }
        // SAFETY: a registered heap, live while the lock is held.
        let heap = unsafe { &*(at as *const Heap) };
        let (Some(handle), Some(Some(host))) = (heap.handle(index), heap.host.get()) else {
            continue;
        };
        let Some(evicted) = host.texture_slot_evicted_raw(index, Some(expected_raw)) else {
            busy = true;
            continue;
        };
        if evicted {
            drop(heaps);
            let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
            let handles = waiting.entry(resource).or_default();
            if !handles.contains(&handle) {
                handles.push(handle);
            }
            n += 1;
        }
    }
    (n, busy)
}

/// Slot `index` of heap `at`, picked by index and put back to null by slot
/// eviction, was read by a shader since (`crate::sampled`): queued again
/// ([`HostHeap::texture_slot_sampled_again`]) if the heap is still there.
#[cfg(windows)]
pub(crate) fn sampled_again(at: usize, index: u32) {
    // (The heap stays while the lock is held: `mirror`.)
    let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
    if !heaps.iter().any(|&(_, _, h)| h == at) {
        return;
    }
    // SAFETY: a registered heap, live while the lock is held.
    if let Some(Some(host)) = unsafe { &*(at as *const Heap) }.host.get() {
        host.texture_slot_sampled_again(index);
    }
}

pub(crate) fn record(handle: u64, view: View) {
    if handle == 0 {
        return;
    }
    let [i, generation] = words_for(view);
    let words = [VIEW_TAG, i, generation];
    // Descriptor heap hooks: into the hooked view heap through our view of
    // it (its pages are read-only at the title's address), and noted.
    #[cfg(windows)]
    let hooked = {
        let mut bytes = [0u8; 12];
        for (k, word) in words.iter().enumerate() {
            bytes[4 * k..4 * k + 4].copy_from_slice(&word.to_le_bytes());
        }
        crate::heap_hooks::write(handle, &bytes)
    };
    #[cfg(not(windows))]
    let hooked = false;
    if !hooked {
        // SAFETY: the handle is a descriptor slot, at least 16 bytes.
        unsafe { (handle as *mut [u32; 3]).write_unaligned(words) };
    }
    #[cfg(windows)]
    mirror(handle);
}

/// The title released `resource`: the views naming it go stale.
pub(crate) fn forget(resource: usize) {
    #[cfg(windows)]
    WAITING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&resource);
    if !views_read().by_resource.contains_key(&resource) {
        return;
    }
    let mut views = views_write();
    let Some(entries) = views.by_resource.remove(&resource) else {
        return;
    };
    for i in entries {
        let (view, generation) = views.list[i as usize].clone();
        // Entries freed through a view's other resource may hold another
        // view by now.
        if views.index.get(&view) != Some(&i) || !view.resources().contains(&resource) {
            continue;
        }
        views.index.remove(&view);
        // (Below the bits that say a record is no table entry.)
        views.list[i as usize].1 = ((generation + 1) & GENERATIONS).max(1);
        // The view's other resource (a counter) keeps a stale entry, which
        // `forget` of that resource skips.
        views.free.push(i);
    }
}
