use super::*;

impl State {
/// Brings a host copy up to date from `address` to its end for a root
/// SRV table, less what an earlier tail of the list since its last
/// title write already asked for (`root_tails`). With
/// `VICTORY_ROOT_TAILS` unset every one is asked in full, as before.
pub(crate) fn refresh_tail(&mut self, list: &HostList, s: &std::sync::Arc<crate::shadow::Shadow>, address: u64) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let left = s.root_left(address);
    if !*ON.get_or_init(|| crate::switch::on("VICTORY_ROOT_TAILS")) {
        s.refresh(list, address, left);
        return;
    }
    let epoch = list.epoch();
    let key = (std::sync::Arc::as_ptr(s) as usize, address + left);
    let low = match self.root_tails.get(&key) {
        Some(&(e, low)) if e == epoch => low,
        _ => u64::MAX,
    };
    let len = left.min(low.saturating_sub(address));
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::RootTailAsked, left);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::RootTailCovered, left - len);
    if len > 0 {
        s.refresh(list, address, len);
        self.root_tails.insert(key, (epoch, address));
    }
}

/// For a shader that picks buffers from the view heap by an index it
/// computes (SM 6.6 dynamic resources): the GPU address of the heap's
/// table of element strides, with every buffer view of the heap given
/// its host slot and its memory brought up to date when `list` is
/// submitted. Tables tell us which views a draw reads; nothing tells
/// us which of the heap's a computed index names, so all of them are
/// made ready, once per list.
/// shortcut: the buffers are read, not written: what such a shader
/// writes through a picked unordered access view stays in the host
/// copy. A list refreshes them where it first runs such a shader;
/// title writes recorded later in the same list are not seen.
pub(crate) fn heap_buffers(&self, list: &HostList) -> Option<u64> {
    let heap = self
        .heaps
        .iter()
        .filter(|&&h| h != 0)
        .map(|&h| crate::descriptor::heap(h as This))
        .find(|h| !h.samplers())?;
    let host = heap.host()?;
    let gpu = host.strides_gpu()?;
    // Stride buffers have aligned GPU addresses. Tag the list key so it
    // is distinct from aligned guest resource pointers.
    if !list.first_use(gpu as usize | 1) {
        return Some(gpu);
    }
    // The list may outlive the title's heap object, which owns the table.
    if let Some(buffer) = host.strides_buffer() {
        list.keep(buffer);
    }
    // The pass itself once per frame: per list it ran up to 51 times a
    // frame over 81,000 views and 4,100 host copies, 18 s of every
    // frame (2026-11-24, run 11).
    // shortcut: what the title writes into such buffers between lists
    // of one frame is seen a frame late.
    let frame = crate::frame::current();
    if host.buffer_frame.swap(frame, Ordering::Relaxed) == frame {
        return Some(gpu);
    }
    let started = std::time::Instant::now();
    let mut stage = crate::timeline::span("the heap pass: begun, or done here");
    if crate::host::aside::on() {
        let at = std::ptr::from_ref(heap) as usize;
        list.refreshes_coming(move || {
            crate::descriptor::with_heap(at, |heap| {
                // The list retains the original stride buffer. A newly
                // allocated heap at the same CPU address has another one.
                heap.host().filter(|h| h.strides_gpu() == Some(gpu)).map(|h| heap_buffer_pass(heap, h, frame))
            })
                .flatten()
                .unwrap_or_default()
        });
    } else {
        for (shadow, from, to) in heap_buffer_pass(heap, host, frame) {
            shadow.refresh(list, from, to - from);
        }
    }
    #[cfg(feature = "diagnostics")]
    let refreshed = std::time::Instant::now();
    stage.next("the heap pass: textures");
    let _ = self.heap_textures(list, heap, host, None);
    stage.end();
    #[cfg(feature = "diagnostics")]
    HEAP_SPLIT[2].fetch_add(refreshed.elapsed().as_nanos() as u64, Ordering::Relaxed);
    HEAP_BUFFER_PASSES.fetch_add(1, Ordering::Relaxed);
    HEAP_BUFFER_MICROS.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    crate::cores::log::note(crate::cores::log::HEAP, started.elapsed().as_micros() as u64);
    Some(gpu)
}

/// The GPU address of the bound view heap's stride/kind table without
/// running the bindless heap buffer/texture sweep (for shaders that only
/// inspect descriptors already mirrored via their descriptor tables).
pub(crate) fn heap_strides(&self, list: &HostList, addresses: bool) -> Option<u64> {
    let heap = self
        .heaps
        .iter()
        .filter(|&&h| h != 0)
        .map(|&h| crate::descriptor::heap(h as This))
        .find(|h| !h.samplers())?;
    let host = heap.host()?;
    let gpu = host.strides_gpu()?;
    // Tag bit 1 (distinct from `heap_buffers`'s `| 1` and aligned guest pointers).
    if list.first_use(gpu as usize | 2)
        && let Some(buffer) = host.strides_buffer()
    {
        list.keep(buffer);
    }
    if addresses { host.view_addresses_gpu() } else { Some(gpu) }
}

/// Ensures textures claimed by background copy-queue uploads
/// (`VICTORY_UPLOAD_AHEAD=1`) or deferred behind the `neutral()` gray
/// stand-in (`VICTORY_SHOW_AFTER=1` / `shows_other`) have finished
/// uploading and flipped to their real descriptors before a one-shot
/// decoration bake draw samples them.
pub(crate) fn flush_for_bake(
    &self,
    list: &HostList,
    host: &crate::descriptor::host::HostHeap,
    mut sync: Option<&mut BakeSync>,
) {
    static RESCUED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    let drained = crate::texture::ahead::drain();
    let mut settled = false;
    let mut flipped = 0usize;
    for _ in 0..4 {
        let need_settle = host.needs_gpu_settle_for_bake();
        if need_settle {
            settled = true;
            crate::host::settle_for_fence();
        }
        flipped += host.texture_views_remade();
        flipped += host.texture_slots_flip();
        if !need_settle || !host.needs_gpu_settle_for_bake() {
            break;
        }
    }
    let pending = host.take_pending_list_flips();
    let mut promoted = 0usize;
    if !pending.is_empty() {
        let this_list = (std::ptr::from_ref(list) as usize, list.epoch());
        let sampled = UsedResource {
            kind: ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        };
        for item in pending {
            let (origin, index, handle, key) = (item.origin, item.index(), item.handle(), item.key());
            if !host.slot_still_at(handle, key) {
                continue;
            }
            let Some(view) = crate::descriptor::view(handle) else {
                continue;
            };
            if let View::Placed(_, resource, desc) = &view {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let len = crate::resource::placed_bytes(resource).unwrap_or(1);
                if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                    host.restore_pending_list_flip(item);
                    continue;
                }
            }
            if sync.is_some() || origin != this_list {
                let placed = crate::descriptor::host::placed_texture(&view);
                if let Some(&View::Shader(resource, _)) = placed.as_ref().or(Some(&view)) {
                    let resource = resource as This;
                    let Ok(texture) = crate::resource::host_resource_for_upload(resource) else {
                        host.restore_pending_list_flip(item);
                        continue;
                    };
                    let title_fills = texture.is_some_and(crate::texture::title_written);
                    let first = match (&placed, &view) {
                        (Some(_), View::Placed(_, _, desc)) => crate::resource::first_mip(desc),
                        _ => 0,
                    };
                    if let (Some(sync), Some(copy)) = (sync.as_deref_mut(), crate::resource::host_copy(resource)) {
                        sync.keep.push(copy);
                    }
                    if title_fills
                        && !crate::texture::ahead::there(resource)
                        && (sync.is_some() || !crate::texture::unchanged(resource, first))
                    {
                        let was_staged = crate::texture::is_staged(resource);
                        let _ = crate::residency::take_staging_deferred();
                        readable(list, sampled.kind, &view);
                        let failed = crate::residency::take_staging_deferred() || crate::residency::upload_refused();
                        if !was_staged {
                            crate::texture::unstage(resource);
                        }
                        if failed {
                            host.restore_pending_list_flip(item);
                            continue;
                        }
                    }
                }
            }
            if let Some(sync) = sync.as_deref_mut() {
                sync.publish.push((index, handle, key));
            } else {
                let _ = host.mirror(index, handle, true);
            }
            promoted += 1;
        }
    }
    if drained > 0 || settled || flipped > 0 || promoted > 0 {
        let n = RESCUED[0].fetch_add(1, Ordering::Relaxed) + 1;
        let all_drained = RESCUED[1].fetch_add(drained as u64, Ordering::Relaxed) + drained as u64;
        let all_flipped = RESCUED[2].fetch_add(flipped as u64, Ordering::Relaxed) + flipped as u64;
        let all_promoted = RESCUED[3].fetch_add(promoted as u64, Ordering::Relaxed) + promoted as u64;
        if n.is_power_of_two() {
            tracing::info!(
                frame = crate::frame::current(),
                flushes = n,
                drained_ahead = all_drained,
                flipped = all_flipped,
                promoted_from_lists = all_promoted,
                settled,
                "flushed deferred texture stand-ins before decoration bake"
            );
        }
    }
}
}
