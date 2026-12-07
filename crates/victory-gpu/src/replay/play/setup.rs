use super::*;

impl Player {
pub fn load(folder: &Path, options: &Options) -> Result<Player> {
    let folder = find(folder)?;
    let began = Instant::now();
    let frame = Frame::read(&folder.join("frame.bin"))?;
    let (device, info) = make_device(&frame, options.debug, options.breadcrumbs)?;
    // SAFETY: plain creation and queries.
    let (queue, frequency) = unsafe {
        let queue: ID3D12CommandQueue =
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })?;
        let frequency = queue.GetTimestampFrequency()? as f64;
        (queue, frequency)
    };
    let commands: Vec<Vec<Cmd>> = frame
        .lists
        .iter()
        .map(|l| Cmd::all(&l.commands.0))
        .collect::<std::result::Result<_, _>>()?;
    let mut player = Player {
        folder,
        worker: Worker::new(&device, &queue)?,
        device,
        info,
        frequency,
        objects: HashMap::new(),
        _heaps: HashMap::new(),
        roots: HashMap::new(),
        pipelines: HashMap::new(),
        signatures: HashMap::new(),
        queries: HashMap::new(),
        descriptors: HashMap::new(),
        version_of: Vec::new(),
        targets: HashMap::new(),
        _target_heaps: Vec::new(),
        masters: Vec::new(),
        deltas: None,
        delta_parts: Vec::new(),
        start: HashMap::new(),
        end: HashMap::new(),
        merger: None,
        merging: false,
        card_writes: HashSet::new(),
        results: None,
        extra: HashMap::new(),
        commands,
        fresh: true,
        at: States::default(),
        notes: frame
            .notes
            .iter()
            .map(|n| format!("recorder: {n}"))
            .collect(),
        frame,
    };
    player.check()?;
    let mut steps: Vec<(&str, std::time::Duration)> = Vec::new();
    let mut step = |what: &'static str, at: &mut Instant| {
        steps.push((what, at.elapsed()));
        *at = Instant::now();
    };
    let mut at = Instant::now();
    player.make_resources(options.buffers, &options.only_buffers).context("creating replay resources")?;
    step("resources", &mut at);
    player.make_pipelines(options.shaders.as_deref()).context("creating replay pipelines")?;
    step("pipelines", &mut at);
    player.make_descriptors().context("creating replay descriptor heaps")?;
    step("descriptors", &mut at);
    if let Err(error) = player.load_contents() {
        if let Some(queue) = &player.info {
            for message in debug_messages(queue) {
                tracing::error!("{message}");
            }
        }
        if options.breadcrumbs {
            log_replay_breadcrumbs(&player.device);
        }
        return Err(error).context("loading the frame's initial contents");
    }
    step("contents", &mut at);
    player.make_masters(options.buffers, options.restore).context("preparing replay restore copies")?;
    step("copies to restore from", &mut at);
    let steps: Vec<String> = steps
        .iter()
        .map(|(w, d)| format!("{w} {:.1} s", d.as_secs_f64()))
        .collect();
    if let Some([budget, used, pc]) = player.memory() {
        let over = if used + 256 > budget {
            ": over the budget, so the system moves memory to the PC's and the times are not the card's"
        } else {
            ""
        };
        player.notes.push(format!(
            "{used} MB of the card's memory used, budget {budget} MB; {pc} MB of the PC's{over}"
        ));
    }
    player.notes.push(format!(
        "loaded in {:.1} s: {}",
        began.elapsed().as_secs_f64(),
        steps.join(", ")
    ));
    Ok(player)
}

pub(super) fn note(&mut self, n: String) {
    tracing::warn!("{n}");
    self.notes.push(n);
}

/// Says what of the frame is not there.
pub(super) fn check(&mut self) -> Result<()> {
    let missing = self
        .frame
        .submits
        .iter()
        .flat_map(|s| &s.lists)
        .filter(|&&l| l == MISSING)
        .count();
    if missing > 0 {
        self.note(format!(
            "{missing} lists of the frame were not recorded: the frame is incomplete"
        ));
    }
    if self.frame.submits.is_empty() {
        bail!("the capture has no submission");
    }
    let unknown = self
        .commands
        .iter()
        .flatten()
        .filter(|c| {
            matches!(
                c,
                Cmd::RootView {
                    va: Va::Unknown { .. },
                    ..
                }
            )
        })
        .count();
    if unknown > 0 {
        self.note(format!(
            "{unknown} root views name memory in no known buffer: they are null in the replay"
        ));
    }
    Ok(())
}

pub(super) fn resource(&self, id: u32) -> Option<&ID3D12Resource> {
    if id == RESULTS {
        return self.results.as_ref();
    }
    self.objects
        .get(&id)
        .map(|o| &o.res)
        .or_else(|| self.extra.get(&id))
}

pub(super) fn va(&self, va: &Va) -> u64 {
    match va {
        Va::At { res, offset } => self.objects.get(res).map_or(0, |o| o.va + offset),
        _ => 0,
    }
}

pub(super) fn make_resources(&mut self, buffers: Buffers, only: &[String]) -> Result<()> {
    // A heap of memory the CPU sees becomes one the card may write too:
    // what the CPU wrote is put back by the card.
    let props = |p: &wire::HeapProps, buffer: bool| -> D3D12_HEAP_PROPERTIES {
        let pc = |page| D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: page,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let card = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        // (Another vendor's card, `VICTORY_REPLAY_VENDOR`: a card with no memory of its
        // own has no pool L1, so custom heaps there become plain ones.)
        let made = gpu::to_props(p);
        if std::env::var_os("VICTORY_REPLAY_VENDOR").is_some()
            && made.Type == D3D12_HEAP_TYPE_CUSTOM
            && made.MemoryPoolPreference == D3D12_MEMORY_POOL_L1
        {
            return card;
        }
        match (gpu::seen(p), buffers) {
            (Seen::ReadBack, _) => gpu::to_props(p),
            (_, Buffers::Card) if buffer => card,
            (Seen::No, Buffers::Pc) if buffer => pc(D3D12_CPU_PAGE_PROPERTY_WRITE_BACK),
            (Seen::Combined, _) if p.kind > D3D12_HEAP_TYPE_CUSTOM.0 => card,
            (Seen::Combined, _) => pc(D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE),
            _ => gpu::to_props(p),
        }
    };
    // The title makes its non-resident allocations resident separately.
    // Replay does not record residency calls and needs them from its first copy.
    const DROP: i32 = 0x1 | 0x8 | 0x20 | D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT.0
        | D3D12_HEAP_FLAG_CREATE_NOT_ZEROED.0;
    let nonresident = |flags: i32| flags & D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT.0 != 0;
    let heaps = self.frame.heaps.iter().filter(|h| nonresident(h.flags)).count();
    let resources = self.frame.resources.iter().filter(|r| {
        matches!(r.place, Place::Committed { flags, .. } if nonresident(flags))
    }).count();
    tracing::debug!(heaps, resources, "recreating non-resident allocations as resident");
    let used_by_buffers_only: HashSet<u32> = {
        let mut textures = HashSet::new();
        for r in &self.frame.resources {
            if let Place::Placed { heap, .. } = r.place
                && r.desc.dimension != D3D12_RESOURCE_DIMENSION_BUFFER.0
            {
                textures.insert(heap);
            }
        }
        self.frame
            .heaps
            .iter()
            .map(|h| h.id)
            .filter(|id| !textures.contains(id))
            .collect()
    };
    // `VICTORY_REPLAY_KEEP=<file>` with `VICTORY_REPLAY_LEAN=1`: only the resources the
    // file lists are made at all (a few commands on another vendor's card).
    let lean: Option<HashSet<u32>> = std::env::var("VICTORY_REPLAY_LEAN")
        .is_ok_and(|v| v.trim() == "1")
        .then(|| std::env::var_os("VICTORY_REPLAY_KEEP"))
        .flatten()
        .and_then(|f| {
            let text = std::fs::read_to_string(f).ok()?;
            Some(text.split(|c: char| !c.is_ascii_digit()).filter_map(|w| w.parse().ok()).collect())
        });
    // (and only the heaps they lie in)
    let lean_heaps: Option<HashSet<u32>> = lean.as_ref().map(|k| {
        self.frame
            .resources
            .iter()
            .filter(|r| k.contains(&r.id))
            .filter_map(|r| match r.place {
                Place::Placed { heap, .. } => Some(heap),
                _ => None,
            })
            .collect()
    });
    for h in &self.frame.heaps {
        if lean_heaps.as_ref().is_some_and(|k| !k.contains(&h.id)) {
            continue;
        }
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: h.size,
            Properties: props(&h.props, only.is_empty() && used_by_buffers_only.contains(&h.id)),
            Alignment: h.alignment,
            Flags: D3D12_HEAP_FLAGS(h.flags & !DROP),
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        unsafe { self.device.CreateHeap(&desc, &mut heap) }
            .with_context(|| format!("heap {}", h.id))?;
        self._heaps.extend(heap.map(|heap| (h.id, heap)));
    }
    let mut failed = 0;
    let mut moves: BTreeMap<String, (u32, u64)> = BTreeMap::new();
    for (index, r) in self.frame.resources.iter().enumerate() {
        if lean.as_ref().is_some_and(|k| !k.contains(&r.id)) {
            continue;
        }
        let is_buffer = r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0;
        let moved = is_buffer && chosen(r, only);
        if moved && let Place::Committed { props, .. } = &r.place {
            let seen = gpu::seen(props);
            let m = moves.entry(format!("{seen:?}")).or_insert((0u32, 0u64));
            *m = (m.0 + 1, m.1 + r.desc.width);
        }
        let desc = gpu::to_desc(&r.desc);
        let mut made: Option<ID3D12Resource> = None;
        let clear: Option<D3D12_CLEAR_VALUE> = r.clear.map(|c| {
            // SAFETY: 20 bytes that were a clear value.
            unsafe { std::mem::transmute::<[u32; 5], D3D12_CLEAR_VALUE>(c) }
        });
        let clear = clear.as_ref().map(|c| c as *const _);
        // SAFETY: plain creation from a description the host took.
        let result = unsafe {
            match &r.place {
                Place::Placed { heap, offset } => match self._heaps.get(heap) {
                    Some(h) => self.device.CreatePlacedResource(
                        h,
                        *offset,
                        &desc,
                        D3D12_RESOURCE_STATE_COMMON,
                        clear,
                        &mut made,
                    ),
                    None => Err(windows::core::Error::empty()),
                },
                Place::Committed { props: p, flags } => {
                    let p = props(p, moved);
                    let state = if p.Type == D3D12_HEAP_TYPE_READBACK {
                        D3D12_RESOURCE_STATE_COPY_DEST
                    } else {
                        D3D12_RESOURCE_STATE_COMMON
                    };
                    self.device.CreateCommittedResource(
                        &p,
                        D3D12_HEAP_FLAGS(flags & !DROP),
                        &desc,
                        state,
                        clear,
                        &mut made,
                    )
                }
                Place::BackBuffer {} => {
                    let p = D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    };
                    self.device.CreateCommittedResource(
                        &p,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut made,
                    )
                }
            }
        };
        match (result, made) {
            (Ok(()), Some(res)) => {
                // SAFETY: a live resource.
                let va = if is_buffer {
                    unsafe { res.GetGPUVirtualAddress() }
                } else {
                    0
                };
                self.objects.insert(
                    r.id,
                    Object {
                        res,
                        va,
                        index,
                        subs: gpu::subresources(&r.desc),
                    },
                );
            }
            (e, _) => {
                if failed == 0 {
                    tracing::warn!("resource {} not made: {e:?}: {r:?}", r.id);
                }
                failed += 1;
            }
        }
        if !is_buffer {
            self.start.insert(r.id, r.state.clone());
        }
    }
    if failed > 0 {
        self.note(format!("{failed} resources could not be made again"));
    }
    if buffers != Buffers::AsRecorded {
        self.notes.push(format!(
            "--buffers is of, by how the CPU saw them (buffers, bytes): {moves:?}"
        ));
    }
    Ok(())
}

pub(super) fn make_pipelines(&mut self, shaders: Option<&Path>) -> Result<()> {
    for (id, blob) in &self.frame.roots {
        if self.roots.contains_key(id) {
            // (Made for another set of shaders: the root signatures are the same.)
            continue;
        }
        // SAFETY: a blob the host took.
        let made: windows::core::Result<ID3D12RootSignature> = unsafe { self.device.CreateRootSignature(0, &blob.0) };
        match made {
            Ok(root) => {
                self.roots.insert(*id, root);
            }
            // (Another vendor's card than the one recorded on may refuse one: what
            // uses it is then not made.)
            Err(e) => tracing::warn!("root signature {id} not made ({} bytes): {e}", blob.0.len()),
        }
    }
    for s in &self.frame.signatures {
        if self.signatures.contains_key(&s.id) {
            continue;
        }
        let desc = D3D12_COMMAND_SIGNATURE_DESC {
            ByteStride: s.stride,
            NumArgumentDescs: s.args.len() as u32,
            pArgumentDescs: s.args.as_ptr().cast(),
            NodeMask: 0,
        };
        let mut made: Option<ID3D12CommandSignature> = None;
        // SAFETY: a description the host took.
        unsafe {
            self.device
                .CreateCommandSignature(&desc, self.roots.get(&s.root), &mut made)?
        };
        self.signatures.extend(made.map(|m| (s.id, m)));
    }
    for q in &self.frame.query_heaps {
        if self.queries.contains_key(&q.id) {
            continue;
        }
        let desc = D3D12_QUERY_HEAP_DESC {
            Type: D3D12_QUERY_HEAP_TYPE(q.kind),
            Count: q.count,
            NodeMask: 0,
        };
        let mut made: Option<ID3D12QueryHeap> = None;
        // SAFETY: plain creation.
        unsafe { self.device.CreateQueryHeap(&desc, &mut made)? };
        self.queries.extend(made.map(|m| (q.id, m)));
    }
    let file = File::open(self.folder.join("shaders.bin"))?;
    let device: ID3D12Device2 = self.device.cast()?;
    let next = AtomicUsize::new(0);
    type Made = std::result::Result<ID3D12PipelineState, String>;
    let made: std::sync::Mutex<Vec<(u32, Made)>> = std::sync::Mutex::default();
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get() / 2)
        .max(1);
    let (frame, roots) = (&self.frame, &self.roots);
    let (swapped, kept) = (AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some(p) = frame.pipelines.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let recorded = |i: u32| {
                        let c = frame.codes.get(i as usize)?;
                        let mut bytes = vec![0; c.len as usize];
                        read_at(&file, &mut bytes, c.at).ok()?;
                        Some(bytes)
                    };
                    let root = |id: u32| roots.get(&id).cloned();
                    let taken = std::cell::Cell::new(false);
                    let mut m = super::super::pso::make(&device, &p.parts, root, |i| {
                        let other = shaders.and_then(|dir| {
                            let own = || frame.codes.get(i as usize).map(|c| c.hash[..8].iter().map(|b| format!("{b:02x}")).collect());
                            let hash = title_hash(p, i).map(str::to_owned).or_else(own)?;
                            std::fs::read(dir.join(format!("{hash}.dxil"))).ok()
                        });
                        taken.set(taken.get() || other.is_some());
                        other.or_else(|| recorded(i))
                    });
                    if taken.get() && m.is_err() {
                        // Not for the root signature or the other stage recorded.
                        kept.fetch_add(1, Ordering::Relaxed);
                        m = super::super::pso::make(&device, &p.parts, root, recorded);
                    } else if taken.get() {
                        swapped.fetch_add(1, Ordering::Relaxed);
                    }
                    made.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((p.id, m));
                }
            });
        }
    });
    let mut refused = Vec::new();
    for (id, m) in made.into_inner().unwrap_or_else(|e| e.into_inner()) {
        match m {
            Ok(p) => drop(self.pipelines.insert(id, p)),
            Err(e) => refused.push((id, e)),
        }
    }
    if shaders.is_some() {
        let n = format!(
            "{} of {} pipelines made with shaders of the folder given, {} refused with them (as recorded)",
            swapped.into_inner(),
            self.frame.pipelines.len(),
            kept.into_inner()
        );
        self.note(n);
    }
    if let Some((id, e)) = refused.first() {
        let n = format!(
            "{} pipelines could not be made again, first {}: {e}",
            refused.len(),
            self.pipeline_name(*id)
        );
        self.note(n);
    }
    Ok(())
}

/// A pipeline's name for reports: what the host layer called it and the
/// hashes of its shaders.
pub(super) fn pipeline_name(&self, id: u32) -> String {
    let Some(p) = self.frame.pipelines.iter().find(|p| p.id == id) else {
        return format!("pipeline {id}");
    };
    let code: Vec<String> = self.hashes(p);
    format!(
        "{} (DXIL {})",
        if p.name.is_empty() {
            "unnamed"
        } else {
            &p.name
        },
        code.join(" ")
    )
}

pub(super) fn hashes(&self, p: &wire::Pipeline) -> Vec<String> {
    p.parts
        .iter()
        .filter_map(|part| match part {
            wire::Part::Code { blob, .. } => {
                let c = self.frame.codes.get(*blob as usize)?;
                Some(c.hash[..8].iter().map(|b| format!("{b:02x}")).collect())
            }
            _ => None,
        })
        .collect()
}
}
