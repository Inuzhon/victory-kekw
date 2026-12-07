use super::*;

impl State {
/// Binds a root UAV: a raw unordered access view of the title buffer's
/// host copy from `address` on, as a one-view table (a null view
/// without an address, without a host copy shaders can write, or at an
/// address not on 16 bytes), or as a root descriptor with
/// `VICTORY_ROOT_SRV_DIRECT=1` (the dispatch is dropped then if there
/// is nothing to bind). With `writes`, what the shader stored is copied
/// back into title memory when the list has run. False if the draw
/// must be dropped.
/// shortcut: a root view has no size: the view, the refresh and the
/// copy back cover all that is left of the title's buffer
/// (`VICTORY_ROOT_UAV_MB` sets a limit for all three).
pub(crate) fn root_uav(
    &mut self,
    list: &HostList,
    address: Option<u64>,
    param: u32,
    compute: bool,
    writes: bool,
) -> bool {
    const UNORDERED: i32 = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0;
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let limit = *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_ROOT_UAV_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(u64::MAX, |mb| mb << 20)
    });
    let find = |a: u64| {
        let s = crate::shadow::find(a, 1)?;
        // SAFETY: a live buffer.
        let flags = unsafe { s.buffer.GetDesc() }.Flags;
        if flags.0 & UNORDERED == 0 {
            once!("a root UAV of a buffer whose host copy shaders cannot write");
            return None;
        }
        s.expose_gpu_write();
        Some(s)
    };
    let pipeline = self.pipeline;
    let ready = |a: u64, s: &std::sync::Arc<crate::shadow::Shadow>| {
        let len = s.root_left(a).min(limit);
        s.refresh(list, a, len);
        if writes {
            s.shader_writes(list, a, len, pipeline);
        }
    };
    if !crate::pipeline::host::bounded_root_srvs() {
        let Some((a, s)) = address.and_then(|a| Some((a, find(a)?))) else {
            once!("a root UAV with nothing to bind: the draw is dropped");
            return false;
        };
        ready(a, &s);
        // From the 16 bytes below: the shader adds the rest.
        // SAFETY: a live buffer.
        let base = unsafe { s.buffer.GetGPUVirtualAddress() };
        let gpu = base + ((s.gpu(a) - base) & !15);
        // SAFETY: an open list; the address is in a live buffer.
        unsafe {
            if compute {
                list.list.SetComputeRootUnorderedAccessView(param, gpu);
            } else {
                list.list.SetGraphicsRootUnorderedAccessView(param, gpu);
            }
        }
        return true;
    }
    let heap = match self.heaps[0] {
        0 => None,
        h => Some(crate::descriptor::heap(h as This)),
    };
    let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
        once!("a root UAV without a bound view heap: the draw is dropped");
        return false;
    };
    let key = (std::ptr::from_ref(heap) as usize, address.unwrap_or(0));
    let index = if let Some(&(index, ref shadow)) = self.root_uav_slots.get(&key) {
        if let Some((a, s)) = address.zip(shadow.as_ref()) {
            ready(a, s);
        }
        index
    } else {
        let shadow = address.and_then(|a| find(a).map(|s| (a, s)));
        let Some(index) = host.dynamic(1).or_else(|| unparked_room(key.0, host, 1)).or_else(|| {
            crate::host::settle_for_fence();
            host.dynamic(1)
        }) else {
            return false;
        };
        self.dynamic.push((key.0, host.id(), index, 1));
        if let Some((a, s)) = &shadow {
            // SAFETY: a live buffer.
            let base = unsafe { s.buffer.GetGPUVirtualAddress() };
            let offset = s.gpu(*a) - base;
            // Raw views start on 16 bytes: from the 16 bytes
            // below, and the shader adds the rest to its offsets
            // (`victory_shader::emit::USER_VIEW_BIAS`). (An address
            // not on 16 bytes got a null view at first: the
            // builder's counters are at such addresses.)
            let bias = offset & 15;
            host.raw_uav_at(index, &s.buffer, offset - bias, s.root_left(*a).min(limit) + bias);
            ready(*a, s);
        } else {
            host.null_raw_uav_at(index);
        }
        self.root_uav_slots
            .insert(key, (index, shadow.map(|(_, s)| s)));
        index
    };
    let handle = host.gpu_handle(index);
    // SAFETY: an open list; the slot is in the bound view heap.
    unsafe {
        if compute {
            list.list.SetComputeRootDescriptorTable(param, handle);
        } else {
            list.list.SetGraphicsRootDescriptorTable(param, handle);
        }
    }
    true
}

/// Binds a root SRV as a one-view table
/// ([`crate::pipeline::host::bounded_root_srvs`]): a raw view of the
/// title buffer's host copy from `address` to the copy's end, or a null
/// view (no address, no host copy, or an address not on 16 bytes). One
/// dynamic slot per address per list, given back with the list's
/// others. False if no slot could be had or no view heap is bound.
pub(crate) fn root_srv_table(
    &mut self,
    list: &HostList,
    address: Option<u64>,
    param: u32,
    compute: bool,
    biased: bool,
) -> bool {
    let heap = match self.heaps[0] {
        0 => None,
        h => Some(crate::descriptor::heap(h as This)),
    };
    let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
        once!("a root SRV without a bound view heap: the draw is dropped");
        return false;
    };
    // A view that begins early is another view than one that does not
    // (title addresses stay below bit 63).
    let key = (
        std::ptr::from_ref(heap) as usize,
        address.unwrap_or(0) | u64::from(biased) << 63,
    );
    let index = if let Some((index, shadow)) = self.root_srv_slots.get(&key).map(|(i, s)| (*i, s.clone())) {
        // As for root descriptors (`root_view`): all that is left of the
        // buffer is brought up to date. The first 1 MiB only left what lay
        // past it stale (most mesh vertex streams reach further).
        if let Some((a, s)) = address.zip(shadow.as_ref()) {
            self.refresh_tail(list, s, a);
        }
        index
    } else {
        let shadow = address.and_then(|a| crate::shadow::find(a, 1).map(|s| (a, s)));
        let Some(index) = host.dynamic(1).or_else(|| unparked_room(key.0, host, 1)).or_else(|| {
            crate::host::settle_for_fence();
            host.dynamic(1)
        }) else {
            return false;
        };
        self.dynamic.push((key.0, host.id(), index, 1));
        match &shadow {
            Some((a, s)) => {
                // SAFETY: a live buffer.
                let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                let offset = s.gpu(*a) - base;
                if biased {
                    // From the 16 bytes below; the shader adds the
                    // rest (`victory_shader::emit::USER_VIEW_BIAS`).
                    let bias = offset & 15;
                    host.raw_at(index, &s.buffer, offset - bias, s.root_left(*a) + bias);
                } else if offset.is_multiple_of(16) {
                    host.raw_at(index, &s.buffer, offset, s.root_left(*a));
                } else {
                    // Raw views start on 16 bytes; one from the
                    // aligned start would shift every read.
                    once!(
                        address = format_args!("{a:#x}"),
                        "a root SRV not on 16 bytes reads zeros"
                    );
                    host.null_raw_at(index);
                }
                self.refresh_tail(list, s, *a);
            }
            None => host.null_raw_at(index),
        }
        self.root_srv_slots
            .insert(key, (index, shadow.map(|(_, s)| s)));
        index
    };
    let handle = host.gpu_handle(index);
    // SAFETY: an open list; the slot is in the bound view heap.
    unsafe {
        if compute {
            list.list.SetComputeRootDescriptorTable(param, handle);
        } else {
            list.list.SetGraphicsRootDescriptorTable(param, handle);
        }
    }
    true
}

/// [`root_view`], or what it gave for the same view earlier in the list
/// when nothing it looks at has moved since (`root_views`). Draws mostly
/// bind the root views the draw before bound.
pub(crate) fn root_view(&mut self, list: &HostList, address: u64, srv: bool) -> Option<u64> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| crate::switch::on("VICTORY_ROOT_SAME")) {
        return root_view(list, address, srv);
    }
    let key = (address, u64::from(srv));
    let at = (list.epoch(), crate::shadow::changes());
    if let Some(&(epoch, changes, gpu, _len)) = self.root_views.get(&key)
        && (epoch, changes) == at
    {
        #[cfg(feature = "diagnostics")]
        {
            crate::copystat::add(crate::copystat::C::RootSameHit, 1);
            crate::book::root(gpu, _len);
        }
        return Some(gpu);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::RootSameMiss, 1);
    let (gpu, len) = root_view_len(list, address, srv)?;
    if let Some(len) = len {
        self.root_views.insert(key, (at.0, at.1, gpu, len));
    }
    Some(gpu)
}
}
