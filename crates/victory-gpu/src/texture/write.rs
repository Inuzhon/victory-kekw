use super::*;

/// Whether a host copy or resolve has written the title's texture `resource`.
pub(crate) fn is_host_written(resource: usize) -> bool {
    HOST_WRITTEN.read().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|set| set.contains(&resource))
}

/// `VICTORY_PRELUDE_RECHECK=0`: a prelude upload is not checked again at
/// submission for a host write made after its list was recorded (as before).
pub(crate) fn prelude_recheck() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRELUDE_RECHECK").is_none_or(|v| v != "0"))
}

pub(crate) fn record_upload(
    list: &HostList,
    resource: This,
    texture: &ID3D12Resource,
    staging: &Staging,
    source: &ID3D12Resource,
    base: u64,
) {
    use std::sync::atomic::Ordering::Relaxed;
    const COPY_DEST: u32 = 0x400;
    // A texture cut from a block may lie where another did: what the card
    // holds of that one is done with before the first upload into this one.
    if !staging.uploaded.load(Relaxed) && crate::pool::is_pooled(texture) {
        let aliasing = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    // SAFETY: a borrowed pointer the barrier never releases.
                    pResourceAfter: unsafe { std::mem::transmute_copy(texture) },
                }),
            },
        };
        // SAFETY: an open list and a live texture.
        unsafe { crate::barstat::rb(&list.list, &[aliasing]) };
    }
    crate::list::ensure_state(list, resource, COPY_DEST);
    let guarded = guard_upload(list, resource);
    // The staging/plane upload buffer lives until the list is reset.
    for (i, footprint) in staging.footprints.iter().enumerate() {
        #[cfg(feature = "diagnostics")]
        {
            let f = footprint.Footprint;
            // SAFETY: live resources.
            let (gpu, d) = unsafe { (source.GetGPUVirtualAddress(), texture.GetDesc()) };
            let len = u64::from(f.RowPitch) * u64::from(staging.rows[i]) * u64::from(f.Depth);
            list.note_read(
                || {
                    format!(
                        "texture upload {resource:?} ({}x{}x{} f{} mips {}) sub {i} of {} from staging {gpu:#x}+{:#x}: offset {:#x} {}x{}x{} pitch {}",
                        d.Width,
                        d.Height,
                        d.DepthOrArraySize,
                        d.Format.0,
                        d.MipLevels,
                        staging.footprints.len(),
                        staging.size,
                        base + footprint.Offset,
                        f.Width,
                        f.Height,
                        f.Depth,
                        f.RowPitch
                    )
                },
                (gpu + base + footprint.Offset, len),
            );
        }
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: staging.first - staging.level0 + i as u32,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(source) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: base + footprint.Offset,
                    ..*footprint
                },
            },
        };
        // SAFETY: an open list; both locations name live resources.
        unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
    if guarded {
        // SAFETY: an open list; no predicate from here on (the title's lists
        // set none: the engine does not pass SetPredication on).
        unsafe { list.list.SetPredication(None, 0, D3D12_PREDICATION_OP_EQUAL_ZERO) };
    }
}

/// A list records a host copy or resolve into `resource`: noted at its
/// submission. ([`host_written`] is noted at recording: a list another
/// thread recorded a moment before may hold an upload of the texture and
/// still be submitted after this one.)
pub(crate) fn host_write_listed(list: &HostList, resource: This) {
    let r = resource as usize;
    list.defer_host(move || {
        WRITE_SUBMITTED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(r);
    });
}

pub(crate) fn write_submitted(resource: usize) -> bool {
    upload_guard()
        && WRITE_SUBMITTED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|set| set.contains(&resource))
}

/// An upload of `resource` from title memory was found to come after a
/// host write of it (`skipped`: and left out).
pub(crate) fn over_write(resource: usize, skipped: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let n = UPLOADS_OVER_WRITES[0].fetch_add(1, Relaxed) + 1;
    if skipped {
        UPLOADS_OVER_WRITES[1].fetch_add(1, Relaxed);
    }
    if n <= 50 || n.is_multiple_of(500) {
        tracing::warn!(
            resource = format_args!("{resource:#x}"),
            found = n,
            skipped,
            frame = crate::frame::current(),
            "UPLOAD OVER HOST WRITE: a list holds an upload of a texture from title memory and is submitted after another list wrote it on the host GPU"
        );
    }
}

/// Whether uploads from title memory that would run after a host write of
/// the same texture are left out (`VICTORY_UPLOAD_GUARD=0`: not). The title
/// records its lists on several threads: the decoration bake's copy into a
/// character's make-up texture in one list, an upload of that texture from
/// title memory (noise: the console GPU writes it, not the title) in
/// another, recorded a moment earlier and submitted later. The upload then
/// lay over the bake for the whole scene, on one face in about a quarter of
/// the launches (ScarlettPort, 2026-11-27: 15-37 found per run, no noise
/// face in 4 of 4 runs with the guard).
pub(crate) fn upload_guard() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UPLOAD_GUARD").is_none_or(|v| v != "0"))
}

pub(crate) fn predicates() -> Option<&'static Predicates> {
    static P: std::sync::OnceLock<Option<Predicates>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let (buffer, at) = host()?.upload_buffer(PREDICATE_SLOTS * 8)?;
        Some(Predicates { buffer, at: at as usize })
    })
    .as_ref()
}

/// Opens the guard of one upload of `resource` recorded in `list`: a
/// predicate set to run, turned to skip at the list's submission if a host
/// write of the texture was submitted before. Whether the list is
/// predicated now.
pub(crate) fn guard_upload(list: &HostList, resource: This) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if !upload_guard() {
        return false;
    }
    let Some(p) = predicates() else { return false };
    let r = resource as usize;
    let slot = NEXT.fetch_add(1, Relaxed) % PREDICATE_SLOTS;
    let value = p.at + slot as usize * 8;
    // SAFETY: a slot of the mapped buffer; the GPU reads it only when the
    // list runs, after its submission.
    unsafe { (value as *mut u64).write_volatile(0) };
    // SAFETY: an open list and a live upload buffer (GENERIC_READ holds
    // PREDICATION).
    unsafe { list.list.SetPredication(&p.buffer, slot * 8, D3D12_PREDICATION_OP_NOT_EQUAL_ZERO) };
    list.defer_host(move || {
        if write_submitted(r) {
            // SAFETY: as above; the list is being submitted, not run yet.
            unsafe { (value as *mut u64).write_volatile(1) };
            over_write(r, true);
        }
    });
    true
}

pub(crate) fn fill_plane(
    layout: &victory_formats::texture::Layout,
    (at, len): (usize, usize),
    dst: usize,
    bytes: usize,
    pitch: usize,
    straight: bool,
    remember: bool,
) -> Option<Digest> {
    // SAFETY: the list owns this full upload allocation until its GPU work completes.
    let out = unsafe { std::slice::from_raw_parts_mut(dst as *mut u8, bytes) };
    // First without the runtime's lock on its mappings: a read that has every
    // page reads the plane's bytes safely, and one that misses a page fails and
    // retries below with the mapping lock held. Avoids submitting-thread waits
    // behind XMemMapPhysicalPages (`readmet3xt-lab/foxhound` commit `4349ab56`,
    // GPL-3.0-or-later; opt8 tl.70: 19 waits, 4.9 ms/frame).
    // `VICTORY_PLANE_PIN=1`: always take the lock first, as before.
    let pin = crate::asked_for!("VICTORY_PLANE_PIN");
    if straight && !remember {
        if pin || !crate::host::read_into(at as *const _, out) {
            let _pin = crate::watch::title_memory_reading();
            if !crate::host::read_into(at as *const _, out) {
                crate::host::copy_mapped(out.as_mut_ptr(), at as *const u8, len, false);
            }
        }
        return None;
    }
    // Hash the same snapshot used for the upload, without reading back from
    // its write-combined memory. Partly mapped planes are always checked again.
    with_read(len, |read| {
        let complete = if !pin && crate::host::read_into(at as *const _, read) {
            true
        } else {
            let _pin = crate::watch::title_memory_reading();
            let complete = crate::host::read_into(at as *const _, read);
            if !complete {
                crate::host::copy_mapped(read.as_mut_ptr(), at as *const u8, len, false);
            }
            complete
        };
        if straight {
            out.copy_from_slice(read);
        } else if let Err(error) = layout.detile(read, 0, 0, out, pitch, bytes) {
            out.fill(0);
            once!("could not copy the linear plane into the list's upload buffer: {error:?}");
            return None;
        }
        (remember && complete).then(|| digest(read))
    })
}

/// Records copies of zeros into every subresource of `texture`, which is in
/// the copy destination state.
pub(crate) fn zeros(list: &HostList, host: &crate::host::Host, texture: &ID3D12Resource) {
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(d.DepthOrArraySize) };
    let count = u32::from(d.MipLevels) * layers;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut rows = vec![0u32; count as usize];
    let mut bytes = 0u64;
    // SAFETY: outputs for `count` subresources.
    unsafe {
        host.device.GetCopyableFootprints(
            &d,
            0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut bytes),
        );
    }
    if bytes == 0 || bytes == u64::MAX {
        return;
    }
    let most = footprints
        .iter()
        .zip(&rows)
        .map(|(f, &rows)| u64::from(f.Footprint.RowPitch) * u64::from(rows) * u64::from(f.Footprint.Depth))
        .max()
        .unwrap_or(0);
    let buffer = match shared_zeros(host, most) {
        Some(buffer) => {
            // Each subresource reads the same zeros from the start.
            for footprint in &mut footprints {
                footprint.Offset = 0;
            }
            buffer
        }
        None => {
            let Some((buffer, data)) = list.upload(host, bytes) else {
                return;
            };
            // SAFETY: a mapped buffer of `bytes` bytes, just made.
            unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
            buffer
        }
    };
    for (i, footprint) in footprints.iter().enumerate() {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above; the list holds an upload buffer until it is
            // reset, and the shared zeros are never let go.
            pResource: unsafe { std::mem::transmute_copy(&buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
        };
        // SAFETY: an open list; both locations name live resources.
        unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
}

/// A buffer of at least `size` bytes of zeros in card memory, which every
/// [`zeros`] copy reads and nothing writes; `None` past 256 MB or with
/// `VICTORY_SHARED_ZEROS=0`. Before it each texture's zeros were an upload
/// buffer of the whole texture (a level, for [`card_writes`]), made, waited
/// resident and cleared while the list was recorded, and sent over the bus
/// again. The buffer grows by powers of two; one outgrown stays, as a list
/// recorded with it may not have run.
pub(crate) fn shared_zeros(host: &crate::host::Host, size: u64) -> Option<ID3D12Resource> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_SHARED_ZEROS").is_none_or(|v| v != "0")) || size > 256 << 20 {
        return None;
    }
    static ZEROS: Mutex<(Option<(ID3D12Resource, u64)>, Vec<ID3D12Resource>)> = Mutex::new((None, Vec::new()));
    let mut zeros = ZEROS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((buffer, len)) = &zeros.0
        && *len >= size
    {
        return Some(buffer.clone());
    }
    let len = size.next_power_of_two().max(4 << 20);
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: len,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation; memory made without CREATE_NOT_ZEROED holds zeros.
    let made = unsafe {
        host.device
            .CreateCommittedResource(
                &heap,
                crate::host::not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
            .and_then(|()| crate::host::resident(&host.device, buffer.as_ref().ok_or_else(windows::core::Error::empty)?))
    };
    let buffer = match made {
        Ok(()) => buffer?,
        Err(e) => {
            tracing::warn!(error = %e, len, "no buffer of zeros");
            return None;
        }
    };
    crate::host::name(&buffer, || format!("zeros {len:#x}"));
    if let Some((outgrown, _)) = zeros.0.take() {
        zeros.1.push(outgrown);
    }
    zeros.0 = Some((buffer.clone(), len));
    Some(buffer)
}

/// Levels on demand (`crate::tiles`): the card itself is about to write
/// title texture `resource` in `list` (a copy or a resolve into level
/// `level`, or into every level). If its host copy `texture` was made
/// without memory, the levels written get theirs when the list is
/// submitted, ahead of it on the queue; the ones that have none yet are
/// first written with zeros, here in the same list, so that what the
/// card's write does not cover is not what the tiles' last owner left.
/// To be called before the list is brought to the state of that write.
/// shortcut: two lists that write the same new level, submitted in the
/// other order than recorded, lose the first one's write under the zeros
/// of the other; so does an upload recorded and not yet submitted.
pub(crate) fn card_writes(list: &HostList, resource: This, texture: &ID3D12Resource, level: Option<u32>) {
    let Some(on_demand) = crate::resource::host_tiled(resource) else {
        return;
    };
    let Some(tiled) = on_demand.tiled() else {
        return;
    };
    let levels = match level {
        Some(level) => tiled.with_level(level),
        None => tiled.every_level(),
    };
    if levels == 0 {
        return;
    }
    let fresh = tiled.claim(levels);
    // Of them, the ones whose zeros could not be recorded.
    let mut unzeroed = if host().is_none() { fresh } else { 0 };
    if fresh != 0
        && let Some(host) = host()
    {
        const COPY_DEST: u32 = 0x400;
        crate::list::ensure_state(list, resource, COPY_DEST);
        // SAFETY: a live resource.
        let d = unsafe { texture.GetDesc() };
        for level in (0..u32::from(d.MipLevels).min(32)).filter(|&level| fresh & (1u32 << level) != 0) {
            let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let mut bytes = 0u64;
            // SAFETY: outputs for one subresource.
            unsafe {
                host.device
                    .GetCopyableFootprints(&d, level, 1, 0, Some(&mut footprint), None, None, Some(&mut bytes));
            }
            let made = shared_zeros(host, bytes).or_else(|| {
                let (buffer, data) = list.upload(host, bytes)?;
                // SAFETY: a mapped buffer of `bytes` bytes, just made.
                unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
                Some(buffer)
            });
            let Some(buffer) = made else {
                // (With the levels that share its tiles, if it is one of
                // the small ones.)
                unzeroed |= tiled.with_level(level);
                continue;
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: level },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above; as in [`zeros`].
                pResource: unsafe { std::mem::transmute_copy(&buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
            };
            // SAFETY: an open list; both locations name live resources.
            unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
    }
    // A new level without its zeros gets no tiles from this list: the
    // card's write into it is lost (the level reads zeros, as before the
    // write), which is less wrong than a part write over what the tiles'
    // last owner left. The next list that writes it claims it again.
    unzeroed &= fresh;
    if unzeroed != 0 {
        tiled.unclaim(unzeroed);
    }
    let levels = levels & !unzeroed;
    if levels == 0 {
        return;
    }
    let memory = crate::resource::texture_memory(resource).map_or(0, |(memory, _)| memory as u64);
    let step = Claimed {
        on_demand,
        fresh: fresh & !unzeroed,
        ran: std::sync::atomic::AtomicBool::new(false),
    };
    list.defer_host(move || {
        step.ran.store(true, std::sync::atomic::Ordering::Relaxed);
        step.on_demand.card_wrote(levels, memory);
    });
}

/// Bink writes its luma plane as `R8_UNORM` (already recognised exactly) and
/// its alpha plane as `A8_UNORM`. The alpha plane is still a one-byte CPU
/// decoder plane whose still letterbox edges frame generation would move, so
/// it extends the movie gate even though its upload path stays as it was.
/// This is the format of the 22:12:09 near-miss in the 2026-11-27 log
/// (`format=65`, 2048x2048), where only the Bink signal held the gate.
pub(crate) fn movie_alpha_plane_format(format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT) -> bool {
    format == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_A8_UNORM
}
