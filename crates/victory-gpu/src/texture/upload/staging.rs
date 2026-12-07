use super::*;

/// Whether a refresh that does not wait ([`no_wait`]) and finds a page
/// missing fills a staging buffer that was never filled from the pages that
/// are there (`VICTORY_TEXTURE_FILL=0`: it was left as it was made).
///
/// Left for the next refresh, it was uploaded as it was: the upload is
/// recorded before the refresh, and a texture picked by index has no next
/// refresh (its staging buffer goes with the upload). A texture the title
/// holds only the smaller levels of is never all there, so whenever the
/// runtime was remapping at that moment, its levels became zeros on the
/// card, good ones too: of 16,135 textures a recorded frame's slots show,
/// 2,382 had zeros in the first level shown; 137 of that frame's 787 repeated
/// uploads put zeros over a filled level (run pic1-1; 68,700 refreshes left
/// in the 150 s of world of run play1).
pub(crate) fn fill_unlocked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_FILL").is_none_or(|v| v != "0"))
}

/// Whether an exact refresh (the uploads before a bake, `BAKING`) that
/// finds the runtime remapping title memory first reads the texture whole
/// through the kernel, and waits for the remapping to end only if a page of
/// it is not there (`VICTORY_EXACT_NO_WAIT=0`: it always waits, as before).
/// A read through the kernel that succeeds got every byte as title memory
/// holds it at that moment, which is what waiting gave; it fails, rather
/// than reading something else, where a page is away. Waiting made the
/// texture refreshes of a cutscene second 866 ms a frame, 808 of them
/// waiting for title memory to hold still (diag run of 2026-11-26 15:58,
/// with `VICTORY_TEXTURE_NO_WAIT=1`, where only exact refreshes wait).
pub(crate) fn exact_unlocked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_EXACT_NO_WAIT").is_none_or(|v| v != "0"))
}

/// `f`'s result, its time added to [`REFRESH_WAITS`]' place `slot`.
pub(crate) fn waited<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    REFRESH_WAITS[slot].fetch_add(started.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    out
}

/// Calls `f` with `size` bytes of this thread's read buffer (their
/// contents are whatever the last texture left).
pub(crate) fn with_read<R>(size: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    READ.with(|read| {
        let mut read = read.borrow_mut();
        if read.len() < size {
            read.resize(size, 0);
        }
        f(&mut read[..size])
    })
}

/// Whether a texture all of whose memory is mapped is read through the
/// kernel's copy instead of in place (`VICTORY_TEXTURE_COPY=1`; off by
/// default). Round 3 of the memory work read every such texture that way
/// to be safe from pages taken away under the read; it cost 0.6 ms per MB
/// against 0.3 in place (90-105 ms a frame while the world streams in, runs
/// 72 and 73, against 20-40), and both runs with it lost the graphics
/// device, for a reason not found. The read in place is safe now for
/// another reason (`crate::watch::title_memory_reading`); this switch is
/// left to tell whether the copy was what lost the device.
pub(crate) fn through_copy() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_COPY").is_some_and(|v| v == "1"))
}

/// Calls `f` with the `size` bytes of title memory at `memory`, read
/// through the kernel into this thread's read buffer; pages that are not
/// there read as zeros. The bytes are those a read in place would see.
pub(crate) fn with_title<R>(memory: *const u8, size: usize, f: impl FnOnce(&[u8]) -> R) -> R {
    with_read(size, |read| {
        crate::host::copy_mapped(read.as_mut_ptr(), memory, size, false);
        f(read)
    })
}

pub(crate) fn live_staging_bytes() -> u64 {
    STAGED[1].load(std::sync::atomic::Ordering::Relaxed)
}

/// For the memory line: staging buffers alive, their bytes, and how many
/// of them their texture still has (the others wait for a list's reset).
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn memory() -> [u64; 3] {
    use std::sync::atomic::Ordering::Relaxed;
    let kept = STAGING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or(0, |map| map.len() as u64);
    [STAGED[0].load(Relaxed), STAGED[1].load(Relaxed), kept]
}

/// For the memory line: staging buffers let go as idle, and their bytes.
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn let_go() -> [u64; 2] {
    use std::sync::atomic::Ordering::Relaxed;
    [LET_GO[0].load(Relaxed), LET_GO[1].load(Relaxed)]
}

/// Lets go of the staging buffers no list recorded a use of for `IDLE_MS`
/// and `IDLE_FRAMES` frames and no list holds: a staging buffer is system memory the size of its
/// texture, kept so that an unchanged texture is not uploaded again, and
/// those of textures no longer sampled were kept for the run (2,246 of
/// them, 2.1 GB, at the end of run 24). The next list that samples such a
/// texture makes a staging buffer anew, detiles and uploads once more.
/// Called before a submission starts, by the thread that submits.
pub(crate) fn let_go_idle() {
    // Upload buffers count against non-local GPU memory even on a PC with
    // plenty of free RAM. A low-VRAM profile can release them earlier once
    // the texture is on the card and no recorded work holds the buffer.
    static MAX_IDLE_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let max_idle_ms = *MAX_IDLE_MS.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_STAGING_IDLE_MS")
            .ok()
            .and_then(|ms| ms.trim().parse::<u64>().ok())
            .map_or(u64::MAX, |ms| ms.max(2000))
    });
    let idle_ms = crate::host::ram_idle_ms(crate::residency::headroom()).min(max_idle_ms);
    let_go_staging(idle_ms);
}

/// [`let_go_idle`] with the idle time given; how many went and their bytes.
pub(crate) fn let_go_staging(idle_ms: u64) -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    const IDLE_FRAMES: u64 = 4;
    let mut map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = map.as_mut() else {
        return (0, 0);
    };
    if map.is_empty() {
        return (0, 0);
    }
    // A list that recorded an upload or a check holds the staging until it
    // is reset: one only the table holds is named by no list, recorded or
    // running.
    let (mut went, mut bytes) = (0u64, 0u64);
    map.retain(|_, s| {
        let keep = Arc::strong_count(s) > 1
            || !crate::host::long_ago(s.used.load(Relaxed), idle_ms, IDLE_FRAMES);
        if !keep {
            LET_GO[0].fetch_add(1, Relaxed);
            LET_GO[1].fetch_add(s.bytes, Relaxed);
            went += 1;
            bytes += s.bytes;
        }
        keep
    });
    if went > 0 {
        crate::host::trail(|| format!("sweep: {went} staging buffers of textures let go ({} KiB), held by no list", bytes >> 10));
    }
    (went, bytes)
}

/// A host copy or resolve writes `resource`.
pub(crate) fn host_written(resource: This) {
    let new = {
        let mut set = HOST_WRITTEN.write().unwrap_or_else(|e| e.into_inner());
        set.get_or_insert_with(Default::default).insert(resource as usize)
    };
    // Diagnostics (run 177): where its title memory is, for placed views
    // the title reads that memory through ([`placed_in_host_written`]).
    if new && let Some((at, desc)) = crate::resource::texture_memory(resource) {
        // SAFETY: 56 bytes in the description's layout.
        let words = unsafe { std::ptr::from_ref(&desc).cast::<[u32; 14]>().read_unaligned() };
        let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
        if !at.is_null() && bytes > 0 {
            HOST_WRITTEN_AT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(at as u64, (bytes, words[4], words[6], words[7], words[8], resource as usize));
        }
    }
}

/// The title texture the host copied into whose memory starts at `address`
/// and that is laid out as description words `desc` say (width, height,
/// layers and levels, a format of the same family): a view the title
/// places there reads what the copy wrote ([`crate::resource::texture_at`]).
pub(crate) fn host_written_like(address: u64, desc: &[u32; 14]) -> Option<This> {
    let map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
    let &(_, width, height, layers_levels, format, resource) = map.get(&address)?;
    let family = |f: u32| crate::resource::family(crate::resource::pc_format(f));
    (desc[5] == 0 && (desc[4], desc[6], desc[7]) == (width, height, layers_levels) && family(desc[8]) == family(format))
        .then_some(resource as This)
}

/// A title texture the host copied into at `address` whose levels a view
/// with description words `desc` can take: the same width, height and
/// layers, the same bytes per element or block, no fewer levels.
pub(crate) fn host_written_block_like(address: u64, desc: &[u32; 14]) -> Option<This> {
    let map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
    let &(_, width, height, layers_levels, format, resource) = map.get(&address)?;
    let block = |f: u32| crate::resource::element(crate::resource::pc_format(f));
    (desc[5] == 0
        && (desc[4], desc[6]) == (width, height)
        && desc[7] & 0xFFFF == layers_levels & 0xFFFF
        && (1..=layers_levels >> 16).contains(&(desc[7] >> 16))
        && block(desc[8]).is_some()
        && block(desc[8]) == block(format))
    .then_some(resource as This)
}

/// View resource `view` takes its levels from `source` at its first use, and
/// never from title memory (which the host's copies into `source` did not
/// reach). Later copies into `source` reach it too (`crate::resource::placed_twins`).
pub(crate) fn seed_later(view: This, source: This) {
    SEEDS.write().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(view as usize, source as usize);
    host_written(view);
    tracing::info!(view = ?view, source = ?source, "a view over a texture the host copied into takes its levels from it");
}

/// If `view` is waiting for its levels ([`seed_later`]): they are copied
/// now, through a buffer (the formats differ: a BC3 texture's blocks read as
/// BC7). Whether something was recorded.
pub(crate) fn seed_pending(list: &HostList, view: This) -> bool {
    let source = {
        // Read first: nearly every read is "not waiting", and readers go together.
        let seeds = SEEDS.read().unwrap_or_else(|e| e.into_inner());
        let Some(waiting) = seeds.as_ref().filter(|s| !s.is_empty()) else { return false };
        match waiting.get(&(view as usize)) {
            Some(s) => *s as This,
            None => return false,
        }
    };
    SEEDS.write().unwrap_or_else(|e| e.into_inner()).as_mut().map(|seeds| seeds.remove(&(view as usize)));
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    crate::resource::want_level(view, 0);
    let (Some(to), Some(from), Some(host)) =
        (crate::resource::host_resource(view), crate::resource::host_resource(source), host())
    else {
        return false;
    };
    // SAFETY: live textures.
    let (of_to, of_from) = unsafe { (to.GetDesc(), from.GetDesc()) };
    let layers = u32::from(of_to.DepthOrArraySize.max(1));
    let (levels_to, levels_from) = (u32::from(of_to.MipLevels.max(1)), u32::from(of_from.MipLevels.max(1)));
    // Either host copy may begin at a later level than the title's (held
    // levels): the view's level k is title level k + its base, the
    // source's level of that is title level - its base.
    let base = |r: This| crate::resource::made_copy(r).map_or(0, |c| c.base);
    let (base_to, base_from) = (base(view), base(source));
    let Some(shift) = base_to.checked_sub(base_from) else { return false };
    if levels_to + shift > levels_from || layers != u32::from(of_from.DepthOrArraySize.max(1)) {
        return false;
    }
    let mut parts = Vec::new();
    let mut at = 0u64;
    for layer in 0..layers {
        for level in 0..levels_to {
            let (mut a, mut b) = (D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(), D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default());
            let (mut rows, mut total) = (0u32, 0u64);
            let (sf, st) = (level + shift + layer * levels_from, level + layer * levels_to);
            // SAFETY: plain queries of one subresource each.
            unsafe {
                host.device.GetCopyableFootprints(&of_from, sf, 1, 0, Some(&mut a), Some(&mut rows), None, Some(&mut total));
                host.device.GetCopyableFootprints(&of_to, st, 1, 0, Some(&mut b), None, None, None);
            }
            let (fa, fb) = (a.Footprint, b.Footprint);
            if (fa.Width, fa.Height, fa.Depth, fa.RowPitch) != (fb.Width, fb.Height, fb.Depth, fb.RowPitch) {
                return false;
            }
            at = at.next_multiple_of(512);
            a.Offset = at;
            b.Offset = at;
            parts.push((sf, st, a, b));
            at += u64::from(fa.RowPitch) * u64::from(rows) * u64::from(fa.Depth.max(1));
        }
    }
    let Some(buffer) = host.uav_buffer(at.max(512)) else { return false };
    list.keep(&buffer);
    crate::list::ensure_state(list, source, COPY_SOURCE);
    crate::list::ensure_state(list, view, COPY_DEST);
    let location = |r: &ID3D12Resource, kind: D3D12_TEXTURE_COPY_TYPE, any: D3D12_TEXTURE_COPY_LOCATION_0| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(r) },
        Type: kind,
        Anonymous: any,
    };
    // SAFETY: an open list; live resources in the states set above; the
    // buffer (common, promoted to a copy destination) holds every part.
    unsafe {
        for &(sf, _, a, _) in &parts {
            let into = location(&buffer, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: a });
            let out = location(from, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sf });
            list.list.CopyTextureRegion(&into, 0, 0, 0, &out, None);
        }
        let barrier = crate::host::transition(&buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
        list.list.ResourceBarrier(&[barrier]);
        for &(_, st, _, b) in &parts {
            let into = location(to, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: st });
            let out = location(&buffer, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: b });
            list.list.CopyTextureRegion(&into, 0, 0, 0, &out, None);
        }
    }
    true
}
