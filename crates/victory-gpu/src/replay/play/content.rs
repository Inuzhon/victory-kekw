use super::*;

impl Player {
/// Makes a view; one of a resource that is not there is null.
///
/// # Safety
/// `at` is a slot of a heap of the view's type.
pub(super) unsafe fn view(&self, s: &Slot, at: D3D12_CPU_DESCRIPTOR_HANDLE, sampler: bool) {
    let gone = s.res != NONE && !self.objects.contains_key(&s.res);
    let res = self.objects.get(&s.res).map(|o| &o.res);
    let counter = self.objects.get(&s.counter).map(|o| &o.res);
    // The descriptions lie in the slot unaligned.
    // SAFETY: the slot's description is of its kind; the resources live.
    unsafe {
        match (s.kind, s.described != 0 && !gone) {
            (slot::CBV, described) => {
                let mut d: D3D12_CONSTANT_BUFFER_VIEW_DESC = Default::default();
                if described && let Some(o) = self.objects.get(&s.res) {
                    d = s
                        .desc
                        .as_ptr()
                        .cast::<D3D12_CONSTANT_BUFFER_VIEW_DESC>()
                        .read_unaligned();
                    d.BufferLocation = o.va + s.address();
                }
                self.device.CreateConstantBufferView(Some(&d), at);
            }
            (slot::SRV, true) => {
                let d = s
                    .desc
                    .as_ptr()
                    .cast::<D3D12_SHADER_RESOURCE_VIEW_DESC>()
                    .read_unaligned();
                self.device.CreateShaderResourceView(res, Some(&d), at);
            }
            (slot::SRV, false) if res.is_some() => {
                self.device.CreateShaderResourceView(res, None, at)
            }
            (slot::UAV, true) => {
                let d = s
                    .desc
                    .as_ptr()
                    .cast::<D3D12_UNORDERED_ACCESS_VIEW_DESC>()
                    .read_unaligned();
                self.device
                    .CreateUnorderedAccessView(res, counter, Some(&d), at);
            }
            (slot::UAV, false) if res.is_some() => {
                self.device
                    .CreateUnorderedAccessView(res, None::<&ID3D12Resource>, None, at)
            }
            (slot::SAMPLER, true) => {
                let d = s
                    .desc
                    .as_ptr()
                    .cast::<D3D12_SAMPLER_DESC>()
                    .read_unaligned();
                self.device.CreateSampler(&d, at);
            }
            _ if sampler => {
                let d = D3D12_SAMPLER_DESC {
                    Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    ..Default::default()
                };
                self.device.CreateSampler(&d, at);
            }
            (slot::UAV, _) => {
                let d = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT(41),
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    ..Default::default()
                };
                self.device.CreateUnorderedAccessView(
                    None::<&ID3D12Resource>,
                    None::<&ID3D12Resource>,
                    Some(&d),
                    at,
                );
            }
            _ => {
                let d = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT(41),
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    ..Default::default()
                };
                self.device
                    .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&d), at);
            }
        }
    }
}

pub(super) fn make_descriptors(&mut self) -> Result<()> {
    // A submission whose views replace ones that were in use gets a
    // version of the heaps of its own: lists are sent without waiting,
    // so a heap cannot be written between them.
    let mut now: HashMap<(u32, u32), Slot> = HashMap::new();
    let replaced: HashSet<(u32, u32)> = self
        .frame
        .submits
        .iter()
        .flat_map(|s| s.views.iter().map(|v| (v.0, v.1)))
        .collect();
    for h in &self.frame.descriptor_heaps {
        for (id, i) in replaced.iter().filter(|k| k.0 == h.id) {
            let k = h.runs.partition_point(|run| run.0 <= *i);
            if let Some((first, n, s)) = k.checked_sub(1).and_then(|k| h.runs.get(k))
                && i - first < *n
            {
                now.insert((*id, *i), *s);
            }
        }
    }
    // What each version changes against the one before.
    let mut versions: Vec<Vec<(u32, u32, Slot)>> = vec![Vec::new()];
    let mut touched: HashSet<(u32, u32)> = HashSet::new();
    for s in &self.frame.submits {
        let live =
            |old: Option<&Slot>| old.is_some_and(|o| o.kind == slot::SAMPLER || o.res != NONE);
        let news: Vec<&(u32, u32, Slot)> = s
            .views
            .iter()
            .filter(|(h, i, v)| now.get(&(*h, *i)) != Some(v))
            .collect();
        if news
            .iter()
            .any(|(h, i, _)| live(now.get(&(*h, *i))) || touched.contains(&(*h, *i)))
        {
            versions.push(Vec::new());
            touched.clear();
        }
        for (h, i, v) in news {
            now.insert((*h, *i), *v);
            touched.insert((*h, *i));
            if let Some(last) = versions.last_mut() {
                last.push((*h, *i, *v));
            }
        }
        self.version_of.push(versions.len() - 1);
    }
    let mut made = HashMap::new();
    let mut full = 0;
    for h in &self.frame.descriptor_heaps {
        let sampler = h.kind == D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER.0;
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE(h.kind);
        let make = |flags| -> windows::core::Result<ID3D12DescriptorHeap> {
            let d = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: h.count,
                Flags: flags,
                NodeMask: 0,
            };
            // SAFETY: plain creation.
            unsafe { self.device.CreateDescriptorHeap(&d) }
        };
        let cpu = make(D3D12_DESCRIPTOR_HEAP_FLAG_NONE)?;
        // SAFETY: slots of the heap just made; threads write other ones.
        unsafe {
            let step = self.device.GetDescriptorHandleIncrementSize(kind) as usize;
            let start = cpu.GetCPUDescriptorHandleForHeapStart();
            let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: start.ptr + i as usize * step,
            };
            self.view(&Slot::EMPTY, start, sampler);
            let mut filled = 1;
            while filled < h.count {
                let n = filled.min(h.count - filled).min(1 << 16);
                // Sources and destinations do not overlap.
                self.device
                    .CopyDescriptorsSimple(n, at(filled), start, kind);
                filled += n;
            }
            for (first, n, s) in &h.runs {
                self.view(s, at(*first), sampler);
                for i in 1..*n {
                    self.device
                        .CopyDescriptorsSimple(1, at(first + i), at(*first), kind);
                }
            }
            let mut all = Vec::new();
            for changes in &versions {
                let mine: Vec<&(u32, u32, Slot)> =
                    changes.iter().filter(|(id, _, _)| *id == h.id).collect();
                for (_, i, s) in &mine {
                    if *i < h.count {
                        self.view(s, at(*i), sampler);
                    }
                }
                if mine.is_empty()
                    && let Some(Version { heap, gpu }) = all.last()
                {
                    let same = Version {
                        heap: ID3D12DescriptorHeap::clone(heap),
                        gpu: *gpu,
                    };
                    all.push(same);
                    continue;
                }
                let heap = match make(D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE) {
                    Ok(heap) => heap,
                    // Room for no more of them: the changes go into the
                    // last one, and lists before see them too.
                    Err(_) if !all.is_empty() => {
                        full += 1;
                        let Some(Version { heap, gpu }) = all.last() else {
                            break;
                        };
                        let same = Version {
                            heap: ID3D12DescriptorHeap::clone(heap),
                            gpu: *gpu,
                        };
                        self.device.CopyDescriptorsSimple(
                            h.count,
                            same.heap.GetCPUDescriptorHandleForHeapStart(),
                            start,
                            kind,
                        );
                        all.push(same);
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                self.device.CopyDescriptorsSimple(
                    h.count,
                    heap.GetCPUDescriptorHandleForHeapStart(),
                    start,
                    kind,
                );
                let gpu = heap.GetGPUDescriptorHandleForHeapStart().ptr;
                all.push(Version { heap, gpu });
            }
            made.insert(h.id, (all, step as u64));
        }
    }
    self.descriptors = made;
    if versions.len() > 1 {
        self.notes.push(format!(
            "{} versions of the descriptor heaps (views replaced during the frame)",
            versions.len()
        ));
    }
    if full > 0 {
        self.note(format!(
            "{full} versions of descriptor heaps had no room: earlier lists see later views"
        ));
    }
    // CPU-only views for render targets, depth, and UAV clears.
    let mut views: [HashSet<Slot>; 3] = Default::default();
    for c in self.commands.iter().flatten() {
        match c {
            Cmd::Targets { colors, depth } => {
                views[0].extend(colors);
                views[1].extend(depth);
            }
            Cmd::ClearTarget { view, .. } => _ = views[0].insert(*view),
            Cmd::ClearDepth { view, .. } => _ = views[1].insert(*view),
            Cmd::ClearUavFloat { view, .. } => _ = views[2].insert(*view),
            _ => {}
        }
    }
    for (i, all) in views.iter().enumerate() {
        if all.is_empty() {
            continue;
        }
        let kind = [
            D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        ][i];
        let d = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: kind,
            NumDescriptors: all.len() as u32,
            ..Default::default()
        };
        // SAFETY: plain creation; slots of the heap just made.
        unsafe {
            let heap: ID3D12DescriptorHeap = self.device.CreateDescriptorHeap(&d)?;
            let step = self.device.GetDescriptorHandleIncrementSize(kind) as usize;
            let mut at = heap.GetCPUDescriptorHandleForHeapStart();
            for s in all {
                let res = self.objects.get(&s.res).map(|o| &o.res);
                if i == 0 {
                    let d = s
                        .desc
                        .as_ptr()
                        .cast::<D3D12_RENDER_TARGET_VIEW_DESC>()
                        .read_unaligned();
                    // Without either there is nothing to make a view of.
                    let null = D3D12_RENDER_TARGET_VIEW_DESC {
                        Format: DXGI_FORMAT(28),
                        ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                        ..Default::default()
                    };
                    let d = if s.described != 0 {
                        Some(&d as *const _)
                    } else if res.is_none() {
                        Some(&null as *const _)
                    } else {
                        None
                    };
                    self.device.CreateRenderTargetView(res, d, at);
                } else if i == 1 {
                    let d = s
                        .desc
                        .as_ptr()
                        .cast::<D3D12_DEPTH_STENCIL_VIEW_DESC>()
                        .read_unaligned();
                    let null = D3D12_DEPTH_STENCIL_VIEW_DESC {
                        Format: DXGI_FORMAT(40),
                        ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
                        ..Default::default()
                    };
                    let d = if s.described != 0 {
                        Some(&d as *const _)
                    } else if res.is_none() {
                        Some(&null as *const _)
                    } else {
                        None
                    };
                    self.device.CreateDepthStencilView(res, d, at);
                } else {
                    self.view(s, at, false);
                }
                self.targets.insert(*s, at);
                at.ptr += step;
            }
            self._target_heaps.push(heap);
        }
    }
    Ok(())
}

/// Reads parts of files into upload memory and has `copy` record what
/// is done with each.
pub(super) fn upload<T: Sync>(
    &mut self,
    parts: &[(T, u64, u64)],
    file: &File,
    mut copy: impl FnMut(&Player, &ID3D12GraphicsCommandList, &[(&T, u64, u64)], &ID3D12Resource),
) -> Result<()> {
    // Batches of parts with their place in the buffer.
    let mut batches: Vec<Vec<(usize, u64)>> = vec![Vec::new()];
    let (mut at, mut most) = (0u64, 0u64);
    // (`VICTORY_REPLAY_STEPS`: each part alone and waited for.)
    let stepped = std::env::var_os("VICTORY_REPLAY_STEPS").is_some();
    for (i, (_, len, _)) in parts.iter().enumerate() {
        at = at.next_multiple_of(512);
        if (at + len > STAGING || stepped) && at > 0 {
            batches.push(Vec::new());
            at = 0;
        }
        if let Some(b) = batches.last_mut() {
            b.push((i, at));
        }
        at += len;
        most = most.max(at);
    }
    if parts.is_empty() {
        return Ok(());
    }
    let mut stagings: Vec<(ID3D12Resource, usize, u64)> = Vec::new();
    for _ in 0..batches.len().min(2) {
        let (b, data) = gpu::buffer(
            &self.device,
            D3D12_HEAP_TYPE_UPLOAD,
            most,
            D3D12_RESOURCE_FLAG_NONE,
        )?;
        stagings.push((b, data as usize, 0));
    }
    for (n, batch) in batches.iter().enumerate() {
        let k = n % stagings.len();
        self.worker.wait(stagings[k].2)
            .with_context(|| format!("waiting to reuse staging for upload batch {n}"))?;
        let map = stagings[k].1;
        let next = AtomicUsize::new(0);
        let failed: std::sync::Mutex<Option<std::io::Error>> = std::sync::Mutex::default();
        std::thread::scope(|scope| {
            for _ in 0..8.min(batch.len()) {
                scope.spawn(|| {
                    while let Some(&(i, at)) = batch.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let (_, len, from) = &parts[i];
                        // SAFETY: this part's own bytes of the mapping.
                        let to = unsafe {
                            std::slice::from_raw_parts_mut(
                                (map + at as usize) as *mut u8,
                                *len as usize,
                            )
                        };
                        if *from == ZERO {
                            to.fill(0);
                        } else if let Err(e) = read_at(file, to, *from) {
                            failed
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_or_insert(e);
                        }
                    }
                });
            }
        });
        if let Some(e) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(e).context("the capture's contents");
        }
        let list: Vec<(&T, u64, u64)> = batch
            .iter()
            .map(|&(i, at)| (&parts[i].0, parts[i].1, at))
            .collect();
        let buffer = stagings[k].0.clone();
        // The worker is another part of the player than `copy` uses.
        let other = Worker::new(&self.device, &self.worker.queue)?;
        let mut worker = std::mem::replace(&mut self.worker, other);
        let sent = worker.send(|l| copy(self, l, &list, &buffer));
        self.worker = worker;
        stagings[k].2 = sent?;
        if stepped {
            self.worker.idle().with_context(|| format!("upload batch {n}"))?;
        }
    }
    self.worker.idle()?;
    Ok(())
}

pub(super) fn load_contents(&mut self) -> Result<()> {
    // Idle aliases first: a change of their state may write memory the
    // one in use holds.
    let known: HashSet<u32> = self.frame.contents.iter().map(|c| c.res).collect();
    let mut early = Vec::new();
    let mut into = Vec::new();
    for r in &self.frame.resources {
        let (Some(o), Some(state)) = (self.objects.get(&r.id), self.start.get(&r.id)) else {
            continue;
        };
        let loaded = !r.idle && known.contains(&r.id);
        gpu::moves(
            &o.res,
            &[COMMON],
            if loaded { &[COPY_DEST] } else { state },
            if loaded { &mut into } else { &mut early },
        );
    }
    // `VICTORY_REPLAY_KEEP=<file>`: contents only of the resources whose numbers the
    // file lists (what a few commands read, from `--flow`): the others stay as made.
    let keep: Option<HashSet<u32>> = std::env::var_os("VICTORY_REPLAY_KEEP").and_then(|f| {
        let text = std::fs::read_to_string(f).ok()?;
        Some(text.split(|c: char| !c.is_ascii_digit()).filter_map(|w| w.parse().ok()).collect())
    });
    let textures: Vec<(Content, u64, u64)> = self
        .frame
        .contents
        .iter()
        .filter(|c| self.objects.contains_key(&c.res))
        .filter(|c| keep.as_ref().is_none_or(|k| k.contains(&c.res)))
        .map(|c| (c.clone(), c.len, c.file))
        .collect();
    let missing = self.frame.contents.len() - textures.len();
    // `VICTORY_REPLAY_STEPS=<n>`: the state changes in lists of n, each waited for and
    // counted in the log (to find the one another vendor's card stops at).
    if let Some(n) = std::env::var("VICTORY_REPLAY_STEPS").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|&n| n > 0) {
        for (k, all) in early.chunks(n).enumerate() {
            // SAFETY: an open list; live resources.
            self.worker.run(|list| unsafe { list.ResourceBarrier(all) }).with_context(|| format!("state changes of idle resources, step {k} of {n}"))?;
        }
        // SAFETY: as above.
        self.worker.run(|list| unsafe { list.ResourceBarrier(&[alias()]) }).context("the alias barrier")?;
        for (k, all) in into.chunks(n).enumerate() {
            // SAFETY: as above.
            self.worker.run(|list| unsafe { list.ResourceBarrier(all) }).with_context(|| format!("state changes of loaded resources, step {k} of {n}"))?;
        }
        tracing::info!("state changes done: {} idle, {} loaded", early.len(), into.len());
    } else {
        self.worker.run(|list| {
            // SAFETY: an open list; live resources.
            unsafe {
                for all in early.chunks(1000) {
                    list.ResourceBarrier(all);
                }
                list.ResourceBarrier(&[alias()]);
                for all in into.chunks(1000) {
                    list.ResourceBarrier(all);
                }
            }
        })?;
    }
    let file = File::open(self.folder.join("contents.bin"))?;
    self.upload(&textures, &file, |player, list, parts, staging| {
        for (c, len, at) in parts {
            let Some(o) = player.objects.get(&c.res) else {
                continue;
            };
            let r = &player.frame.resources[o.index];
            if std::env::var_os("VICTORY_REPLAY_STEPS").is_some() {
                tracing::info!("contents of {} ({}): first {} count {} bytes {}", r.id, r.name, c.first, c.count, len);
            }
            // SAFETY: an open list; live resources.
            unsafe {
                if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 {
                    list.CopyBufferRegion(&o.res, c.first, staging, *at, *len);
                    continue;
                }
                let (all, _) = gpu::footprints(
                    &player.device,
                    &gpu::to_desc(&r.desc),
                    c.first as u32,
                    c.count,
                );
                for (i, mut f) in all.into_iter().enumerate() {
                    f.Offset += at;
                    let to = gpu::sub_location(&o.res, c.first as u32 + i as u32);
                    list.CopyTextureRegion(
                        &to,
                        0,
                        0,
                        0,
                        &gpu::placed_location(staging, f),
                        None,
                    );
                }
            }
        }
    }).context("uploading the recorded resource contents")?;
    // To the states of the frame's start.
    let mut back = Vec::new();
    for r in &self.frame.resources {
        let (Some(o), Some(state)) = (self.objects.get(&r.id), self.start.get(&r.id)) else {
            continue;
        };
        if !r.idle && known.contains(&r.id) {
            gpu::moves(&o.res, &[COPY_DEST], state, &mut back);
        }
    }
    self.worker.run(|list| {
        for all in back.chunks(1000) {
            // SAFETY: an open list; live resources.
            unsafe { list.ResourceBarrier(all) };
        }
    }).context("restoring initial resource states after upload")?;
    if missing > 0 {
        self.note(format!(
            "contents of {missing} parts of resources that could not be made are left out"
        ));
    }
    // What the CPU had put into the memory both see by the first
    // submission: part of the start of the frame.
    let file = File::open(self.folder.join("deltas.bin"))?;
    let named = self.named_buffers();
    let of = |s: &wire::Submit| {
        s.deltas
            .iter()
            .filter(|d| named.contains(&d.res))
            .cloned()
            .collect::<Vec<Delta>>()
    };
    // In memory the card cannot write, bytes looked at first when a
    // later submission read them can stand there from the start.
    let upload: HashSet<u32> = self
        .frame
        .resources
        .iter()
        .filter(|r| matches!(&r.place, Place::Committed { props, .. } if props.kind == D3D12_HEAP_TYPE_UPLOAD.0))
        .map(|r| r.id)
        .collect();
    let mut first = of(&self.frame.submits[0]);
    let mut seen: HashSet<(u32, u64)> = HashSet::new();
    let pages = |d: &Delta| {
        (d.at / 4096..(d.at + d.len).div_ceil(4096))
            .map(|p| (d.res, p))
            .collect::<Vec<_>>()
    };
    first.iter().for_each(|d| seen.extend(pages(d)));
    let mut rest: Vec<Vec<Delta>> = vec![Vec::new()];
    for s in self.frame.submits.iter().skip(1) {
        let (early, late): (Vec<Delta>, Vec<Delta>) = of(s).into_iter().partition(|d| {
            upload.contains(&d.res) && pages(d).iter().all(|p| !seen.contains(p))
        });
        early.iter().for_each(|d| seen.extend(pages(d)));
        first.extend(early);
        rest.push(late);
    }
    let first: Vec<(Delta, u64, u64)> = first
        .into_iter()
        .map(|d| (d.clone(), d.len, d.file))
        .collect();
    self.upload(&first, &file, |player, list, parts, staging| {
        for (d, len, at) in parts {
            if let Some(o) = player.objects.get(&d.res) {
                // SAFETY: an open list; live buffers.
                unsafe { list.CopyBufferRegion(&o.res, d.at, staging, *at, *len) };
            }
        }
    }).context("uploading initial CPU writes")?;
    // The later ones wait in a buffer of their own.
    let mut later: Vec<((u64, Delta), u64, u64)> = Vec::new();
    let mut total = 0u64;
    self.delta_parts = vec![Vec::new(); self.frame.submits.len()];
    for (i, all) in rest.into_iter().enumerate() {
        for d in all {
            later.push(((total, d.clone()), d.len, d.file));
            total += d.len;
            self.delta_parts[i].push((d, total - later.last().map_or(0, |l| l.1)));
        }
    }
    if total > 0 {
        let (buffer, _) = gpu::buffer(
            &self.device,
            D3D12_HEAP_TYPE_DEFAULT,
            total,
            D3D12_RESOURCE_FLAG_NONE,
        )?;
        self.deltas = Some(buffer.clone());
        self.upload(&later, &file, |_, list, parts, staging| {
            for ((to, _), len, at) in parts {
                // SAFETY: an open list; live buffers.
                unsafe { list.CopyBufferRegion(&buffer, *to, staging, *at, *len) };
            }
        }).context("uploading later CPU writes")?;
    }
    Ok(())
}

/// The buffers the frame names, in commands or descriptors: what the CPU
/// writes to others (buffers it has results fetched to) is of no use.
pub(super) fn named_buffers(&self) -> HashSet<u32> {
    let mut named = HashSet::new();
    let mut va = |va: &Va| {
        if let Va::At { res, .. } = va {
            named.insert(*res);
        }
    };
    for c in self.commands.iter().flatten() {
        match c {
            Cmd::RootView { va: v, .. } => va(v),
            Cmd::IndexBuffer {
                view: Some((v, _, _)),
            } => va(v),
            Cmd::VertexBuffers {
                views: Some(all), ..
            } => all.iter().for_each(|(v, _, _)| va(v)),
            Cmd::WriteImmediate { all } => all.iter().for_each(|(v, _, _)| va(v)),
            _ => {}
        }
    }
    for c in self.commands.iter().flatten() {
        match c {
            Cmd::CopyBuffer { dst, src, .. } | Cmd::CopyResource { dst, src } => {
                named.extend([*dst, *src])
            }
            Cmd::CopyTexture { dst, src, .. } => {
                for Loc::Sub { res, .. } | Loc::Placed { res, .. } in [dst, src] {
                    named.insert(*res);
                }
            }
            Cmd::Indirect { args, count, .. } => named.extend([*args, *count]),
            Cmd::ResolveQuery { dst, .. } => _ = named.insert(*dst),
            Cmd::ClearUavFloat { view, .. } => _ = named.insert(view.res),
            _ => {}
        }
    }
    for h in &self.frame.descriptor_heaps {
        named.extend(h.runs.iter().flat_map(|(_, _, s)| [s.res, s.counter]));
    }
    for s in &self.frame.submits {
        named.extend(s.views.iter().flat_map(|(_, _, s)| [s.res, s.counter]));
    }
    named
}

/// Copies of what the frame changes; and the states it leaves.
pub(super) fn make_masters(&mut self, buffers: Buffers, wanted: bool) -> Result<()> {
    let mut states = States::default();
    for r in &self.frame.resources {
        if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 {
            continue;
        }
        let subs = gpu::subresources(&r.desc);
        let decays = r.desc.flags & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS.0 != 0;
        states.add(r.id, subs, r.state[0], decays);
        if r.state.len() > 1 {
            for (i, s) in r.state.iter().enumerate() {
                states.change(&states::Change {
                    res: r.id,
                    sub: i as u32,
                    after: *s,
                    promoted: false,
                    alias: false,
                });
            }
        }
    }
    // Resources in a state they are written in at some time, or written
    // some other way.
    const WRITE: u32 =
        RENDER_TARGET | UNORDERED_ACCESS | DEPTH_WRITE | COPY_DEST | RESOLVE_DEST;
    let mut written: HashSet<u32> = self
        .frame
        .resources
        .iter()
        .filter(|r| r.state.iter().any(|s| s & WRITE != 0))
        .map(|r| r.id)
        .collect();
    let mut by_cpu: HashSet<u32> = HashSet::new();
    for (i, s) in self.frame.submits.iter().enumerate() {
        for &l in s.lists.iter().filter(|&&l| l != MISSING) {
            for c in &self.commands[l as usize] {
                let mut changes = Vec::new();
                states::changes(c, &mut changes);
                for ch in &changes {
                    states.change(ch);
                }
                match c {
                    Cmd::Barriers { all } => {
                        for b in all {
                            if let Barrier::Transition {
                                res, before, after, ..
                            } = b
                                && (*before | *after) as u32 & WRITE != 0
                            {
                                written.insert(*res);
                            }
                        }
                    }
                    Cmd::CopyBuffer { dst, .. }
                    | Cmd::CopyResource { dst, .. }
                    | Cmd::ResolveQuery { dst, .. } => _ = written.insert(*dst),
                    Cmd::ClearUavFloat { view, .. } => _ = written.insert(view.res),
                    Cmd::CopyTexture {
                        dst: Loc::Sub { res, .. } | Loc::Placed { res, .. },
                        ..
                    } => _ = written.insert(*res),
                    Cmd::Resolve { dst, .. } | Cmd::ResolveRegion { dst, .. } => {
                        _ = written.insert(*dst)
                    }
                    Cmd::RootView {
                        kind: slot::UAV,
                        va: Va::At { res, .. },
                        ..
                    } => _ = written.insert(*res),
                    Cmd::WriteImmediate { all } => {
                        written.extend(all.iter().filter_map(|(va, _, _)| {
                            if let Va::At { res, .. } = va {
                                Some(*res)
                            } else {
                                None
                            }
                        }));
                    }
                    _ => {}
                }
            }
        }
        states.decay();
        if i > 0 {
            by_cpu.extend(self.delta_parts[i].iter().map(|(d, _)| d.res));
        }
    }
    // Buffers any unordered-access view names.
    let is_buffer = |id: u32| {
        self.objects.get(&id).is_some_and(|o| {
            self.frame.resources[o.index].desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0
        })
    };
    let simultaneous = |id: u32| {
        self.objects.get(&id).is_some_and(|o| {
            self.frame.resources[o.index].desc.flags
                & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS.0
                != 0
        })
    };
    let views = self
        .frame
        .descriptor_heaps
        .iter()
        .flat_map(|h| h.runs.iter().map(|(_, _, s)| s));
    let late = self
        .frame
        .submits
        .iter()
        .flat_map(|s| s.views.iter().map(|(_, _, s)| s));
    for s in views.chain(late).filter(|s| s.kind == slot::UAV) {
        for id in [s.res, s.counter] {
            if is_buffer(id) || simultaneous(id) {
                written.insert(id);
            }
        }
    }
    self.card_writes = written.clone();
    written.extend(by_cpu);
    for id in self.start.keys() {
        self.end
            .insert(*id, states.get(*id).unwrap_or(vec![COMMON]));
    }
    let mut ids: Vec<u32> = written
        .into_iter()
        .filter(|id| {
            self.objects.get(id).is_some_and(|o| {
                let r = &self.frame.resources[o.index];
                let back = matches!(&r.place, Place::Committed { props, .. } if gpu::seen(props) == Seen::ReadBack);
                !r.idle && !back && !matches!(r.place, Place::BackBuffer {})
            })
        })
        .collect();
    ids.sort_unstable();
    // Without restoring they are of no use, and their room may be what
    // the frame itself lacks.
    if !wanted {
        ids.clear();
    }
    let mut total = 0u64;
    let mut in_pc = 0u64;
    for id in ids {
        let o = &self.objects[&id];
        let r = &self.frame.resources[o.index];
        let mut desc = gpu::to_desc(&r.desc);
        desc.Alignment = 0;
        // Copies are only copied to and from; a depth format needs its
        // flag.
        if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 {
            desc.Flags = D3D12_RESOURCE_FLAG_NONE;
        }
        // SAFETY: a plain query.
        let size = unsafe { self.device.GetResourceAllocationInfo(0, &[desc]) }.SizeInBytes;
        let room = self.room();
        let buffer = r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0;
        // With all buffers in the card's memory there is no room for
        // their copies as well.
        let pc = buffer
            && (buffers == Buffers::Card || room.is_some_and(|room| room < size + (1 << 30)));
        let props = if pc {
            D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            }
        } else {
            D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            }
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain creation.
        let result = unsafe {
            self.device.CreateCommittedResource(
                &props,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut made,
            )
        };
        match (result, made) {
            (Ok(()), Some(m)) => {
                total += size;
                in_pc += if pc { size } else { 0 };
                self.masters.push((id, m));
            }
            (e, _) => self.note(format!(
                "no copy of resource {id} to restore it from ({e:?})"
            )),
        }
    }
    tracing::info!(
        resources = self.masters.len(),
        mb = total >> 20,
        in_pc_memory_mb = in_pc >> 20,
        "copies of what the frame changes"
    );
    // Filled now: the resources are as at the frame's start. Masters
    // stay in the copy-source state (buffers decay).
    let (masters, objects, start) = (&self.masters, &self.objects, &self.start);
    for some in masters.chunks(256) {
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for (id, m) in some {
            let Some(state) = start.get(id) else { continue };
            let o = &objects[id];
            let to: Vec<u32> = state
                .iter()
                .map(|&s| if s & COPY_SOURCE != 0 { s } else { COPY_SOURCE })
                .collect();
            gpu::moves(&o.res, state, &to, &mut before);
            gpu::moves(&o.res, &to, state, &mut after);
            before.push(gpu::transition(m, ALL, COMMON, COPY_DEST));
            after.push(gpu::transition(m, ALL, COPY_DEST, COPY_SOURCE));
        }
        self.worker.run(|list| {
            // SAFETY: an open list; live resources of one size.
            unsafe {
                barriers(list, &before);
                for (id, m) in some {
                    list.CopyResource(m, &objects[id].res);
                }
                barriers(list, &after);
            }
        })?;
    }
    Ok(())
}
}
