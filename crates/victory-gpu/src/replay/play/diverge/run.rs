use super::*;

impl Player {
/// Looks for what makes identical runs differ; `say` gets the findings
/// as they are made.
pub fn diverge(&mut self, s: &Search, say: &mut dyn FnMut(String)) -> Result<()> {
    let mut report = Report::default();
    let clamps = if s.options.skip_clamps {
        self.clamp_results(&mut report)?
    } else {
        Vec::new()
    };
    let submits = self.edited(&s.options, &mut report, &clamps);
    self.restore(true)?;
    self.fresh = false;
    let ids: Vec<u32> = self.masters.iter().map(|m| m.0).collect();
    let reader = self.reader(&ids)?;
    let mb: u64 = reader.parts.iter().map(|p| p.len).sum::<u64>() >> 20;
    say(format!(
        "{} resources the frame writes ({mb} MB in {} parts) compared after each list, {} runs of each",
        self.masters.len(),
        reader.parts.len(),
        s.runs
    ));
    let mut states = self.start_states();
    let mut global = 0u32;
    for (i, lists) in submits.iter().enumerate() {
        for (j, cmds) in lists.iter().enumerate() {
            let here = global;
            global += 1;
            let delta = j == 0;
            let wanted = s.lists.is_none_or(|(a, b)| (a..=b).contains(&here));
            let mut from = 0;
            let mut roots = 0;
            loop {
                let unit = Unit {
                    submit: i,
                    cmds,
                    from,
                    to: cmds.len(),
                    delta: delta && from == 0,
                };
                let looks = wanted && cmds[from..].iter().any(Cmd::works);
                let runs = if looks { s.runs } else { 1 };
                let pieces = self.trials(&reader, &unit, &states, runs, s.wait_all)?;
                if pieces.is_empty() || roots >= s.roots {
                    self.commit(&unit, &mut states)?;
                    break;
                }
                roots += 1;
                // The shortest start of the rest that differs.
                let works: Vec<usize> =
                    (from..cmds.len()).filter(|&c| cmds[c].works()).collect();
                let (mut lo, mut hi) = (0, works.len() - 1);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    let cut = Unit {
                        to: works[mid] + 1,
                        ..unit
                    };
                    self.put_back(&states)?;
                    if self
                        .trials(&reader, &cut, &states, s.runs, s.wait_all)?
                        .is_empty()
                    {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                let at = works[lo];
                let cut = Unit { to: at + 1, ..unit };
                self.put_back(&states)?;
                let pieces = self.trials(&reader, &cut, &states, s.runs.max(6), s.wait_all)?;
                say(format!(
                    "list {here} (submission {i}, its list {j}), command {at} of {}: {}",
                    cmds.len(),
                    self.describe(cmds, at)
                ));
                self.put_back(&states)?;
                for line in self.compare(&reader, &cut, &states, &pieces, s.wait_all)? {
                    say(format!("    {line}"));
                }
                self.commit(&cut, &mut states)?;
                from = at + 1;
                if from >= cmds.len() {
                    break;
                }
            }
        }
        states.decay();
        if s.lists.is_some_and(|(_, b)| global > b) {
            break;
        }
        if i % 5 == 4 {
            say(format!("submission {i} done"));
        }
    }
    self.restore_all()?;
    Ok(())
}

/// Looks for where the picture's variants are decided: at each list (or,
/// of one list, each `step` commands in `commands`) the rest of the frame
/// is run several times from the same memory. Where the runs' pictures
/// agree from a point on but not from the one before, what lies between
/// decides.
pub fn diverge_picture(
    &mut self,
    s: &Search,
    commands: Option<(u32, u32)>,
    step: usize,
    say: &mut dyn FnMut(String),
) -> Result<()> {
    let mut report = Report::default();
    let submits = self.edited(&s.options, &mut report, &[]);
    let flat: Vec<(usize, usize, &Vec<Cmd>)> = submits
        .iter()
        .enumerate()
        .flat_map(|(i, lists)| lists.iter().enumerate().map(move |(j, c)| (i, j, c)))
        .collect();
    self.restore(true)?;
    self.fresh = false;
    let mut states = self.start_states();
    for (here, &(i, j, cmds)) in flat.iter().enumerate() {
        let inside = s.lists.is_some_and(|(a, b)| a == b && a as usize == here);
        let looks = s
            .lists
            .is_none_or(|(a, b)| (a as usize..=b as usize).contains(&here));
        let works: Vec<usize> = (0..cmds.len()).filter(|&c| cmds[c].works()).collect();
        // Where the list is cut.
        let mut cuts: Vec<usize> = vec![0];
        if inside {
            let (a, b) = commands.unwrap_or((0, u32::MAX));
            let some = works
                .iter()
                .map(|&c| c + 1)
                .filter(|c| (a as usize..=b as usize).contains(c));
            cuts.extend(some.step_by(step.max(1)));
        }
        for (k, &from) in cuts.iter().enumerate() {
            if looks && !works.is_empty() {
                let mut pictures: Vec<(f64, String, Vec<u8>)> = Vec::new();
                for run in 0..s.runs {
                    if run > 0 {
                        self.put_back(&states)?;
                    }
                    let mut now = states.clone();
                    let first = Unit {
                        submit: i,
                        cmds,
                        from,
                        to: cmds.len(),
                        delta: j == 0 && from == 0,
                    };
                    self.go(&first, s.wait_all)?;
                    now = self.after(&first, &now);
                    for (n, &(i, j, cmds)) in flat.iter().enumerate().skip(here + 1) {
                        if flat[n - 1].0 != i {
                            now.decay();
                        }
                        let unit = Unit {
                            submit: i,
                            cmds,
                            from: 0,
                            to: cmds.len(),
                            delta: j == 0,
                        };
                        self.go(&unit, s.wait_all)?;
                        now = self.after(&unit, &now);
                    }
                    self.at = now;
                    if let Some((db, _, hash, rgb)) = self.picture_now()? {
                        pictures.push((db, hash, rgb));
                    }
                }
                self.put_back(&states)?;
                let least = pictures
                    .iter()
                    .enumerate()
                    .flat_map(|(a, x)| pictures[a + 1..].iter().map(|y| gpu::psnr(&x.2, &y.2)))
                    .fold(f64::INFINITY, f64::min);
                let kinds: HashSet<&String> = pictures.iter().map(|p| &p.1).collect();
                let db: Vec<String> = pictures.iter().map(|p| format!("{:.1}", p.0)).collect();
                say(format!(
                    "from list {here} (submission {i}, its list {j}), command {from}: {} pictures of {}, the least alike {least:.1} dB; against the recorded: {}",
                    kinds.len(),
                    pictures.len(),
                    db.join(" ")
                ));
            }
            // On to the next cut.
            let to = cuts.get(k + 1).copied().unwrap_or(cmds.len());
            let unit = Unit {
                submit: i,
                cmds,
                from,
                to,
                delta: j == 0 && from == 0,
            };
            self.go(&unit, s.wait_all)?;
            self.commit(&unit, &mut states)?;
            self.at = states.clone();
            if inside && looks {
                let last = (from..to).rev().find(|&c| cmds[c].works());
                if let Some(c) = last {
                    say(format!("  command {c}: {}", self.describe(cmds, c)));
                }
            }
        }
        if flat.get(here + 1).is_none_or(|n| n.0 != i) {
            states.decay();
            self.at = states.clone();
        }
        if s.lists.is_some_and(|(_, b)| here >= b as usize) {
            break;
        }
    }
    Ok(())
}

/// The states of textures at the frame's start.
pub(crate) fn start_states(&self) -> States {
    let mut states = States::default();
    for (id, all) in &self.start {
        let Some(o) = self.objects.get(id) else {
            continue;
        };
        let flags = self.frame.resources[o.index].desc.flags;
        let decays = flags & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS.0 != 0;
        states.add(*id, o.subs, all[0], decays);
        for (i, s) in all.iter().enumerate().filter(|_| all.len() > 1) {
            states.change(&states::Change {
                res: *id,
                sub: i as u32,
                after: *s,
                promoted: false,
                alias: false,
            });
        }
    }
    states
}

pub(crate) fn after(&self, unit: &Unit, states: &States) -> States {
    let mut after = states.clone();
    let mut all = Vec::new();
    for c in &unit.cmds[unit.from..unit.to] {
        states::changes(c, &mut all);
    }
    all.iter().for_each(|c| after.change(c));
    after
}

pub(crate) fn reader(&self, ids: &[u32]) -> Result<Reader> {
    const BLOCK: u64 = 512 << 20;
    let mut parts = Vec::new();
    let mut sizes: Vec<u64> = vec![0];
    for id in ids {
        let o = &self.objects[id];
        let r = &self.frame.resources[o.index];
        let back = matches!(&r.place, Place::Committed { props, .. } if gpu::seen(props) == Seen::ReadBack);
        if r.desc.samples[0] > 1 || back {
            continue;
        }
        let is_buffer = r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0;
        let desc = gpu::to_desc(&r.desc);
        for sub in 0..o.subs {
            let (sub, len) = if is_buffer {
                (None, r.desc.width)
            } else {
                let (f, total) = gpu::footprints(&self.device, &desc, sub, 1);
                (Some((sub, f[0])), total)
            };
            let last = sizes.len() - 1;
            let at = sizes[last].next_multiple_of(512);
            let (block, at) = if at + len > BLOCK && at > 0 {
                sizes.push(0);
                (last + 1, 0)
            } else {
                (last, at)
            };
            sizes[block] = at + len;
            parts.push(Part {
                id: *id,
                sub,
                block,
                at,
                len,
            });
        }
    }
    let mut blocks = Vec::new();
    for size in sizes {
        let (b, data) = gpu::buffer(
            &self.device,
            D3D12_HEAP_TYPE_READBACK,
            size,
            D3D12_RESOURCE_FLAG_NONE,
        )?;
        blocks.push((b, data as usize));
    }
    Ok(Reader { blocks, parts })
}

/// Runs the unit once; resources are as at its start.
pub(crate) fn go(&mut self, unit: &Unit, wait: bool) -> Result<()> {
    let mut lists = Vec::new();
    if unit.delta
        && let Some(parts) = self.delta_parts.get(unit.submit).filter(|p| !p.is_empty())
        && let Some(from) = &self.deltas
    {
        let l = self.plain_list()?;
        for (d, at) in parts {
            if let Some(o) = self.objects.get(&d.res) {
                // SAFETY: an open list; live buffers.
                unsafe { l.1.CopyBufferRegion(&o.res, d.at, from, *at, d.len) };
            }
        }
        // SAFETY: as above.
        unsafe { l.1.Close()? };
        lists.push(l);
    }
    let l = self.plain_list()?;
    // What the commands before have set, without what they do.
    let before: Vec<Cmd> = unit.cmds[..unit.from]
        .iter()
        .filter(|c| {
            !c.works()
                && !c.is_barrier()
                && !matches!(c, Cmd::BeginQuery { .. } | Cmd::EndQuery { .. })
        })
        .cloned()
        .collect();
    self.translate(&l.1, &before, unit.submit, None, false);
    self.translate(
        &l.1,
        &unit.cmds[unit.from..unit.to],
        unit.submit,
        None,
        wait,
    );
    // SAFETY: an open list.
    unsafe { l.1.Close()? };
    lists.push(l);
    for l in &lists {
        // SAFETY: a closed list; waited for before it goes.
        unsafe { self.worker.queue.ExecuteCommandLists(&[Some(l.1.cast()?)]) };
        self.worker.idle().context("the card was lost")?;
    }
    Ok(())
}

/// Hashes of all parts' pieces, as memory is now (in `states`).
pub(crate) fn hashes_now(&mut self, reader: &Reader, states: &States) -> Result<Vec<Vec<u64>>> {
    let objects = &self.objects;
    for block in 0..reader.blocks.len() {
        let parts: Vec<&Part> = reader.parts.iter().filter(|p| p.block == block).collect();
        let (mut before, mut after) = (Vec::new(), Vec::new());
        let mut seen = HashSet::new();
        for p in parts.iter().filter(|p| p.sub.is_some()) {
            if seen.insert(p.id) {
                let state = states.get(p.id).unwrap_or(vec![COMMON]);
                let to: Vec<u32> = state
                    .iter()
                    .map(|&s| if s & COPY_SOURCE != 0 { s } else { COPY_SOURCE })
                    .collect();
                gpu::moves(&objects[&p.id].res, &state, &to, &mut before);
                gpu::moves(&objects[&p.id].res, &to, &state, &mut after);
            }
        }
        let to = &reader.blocks[block].0;
        self.worker.run(|list| {
            // SAFETY: an open list; live resources.
            unsafe {
                barriers(list, &before);
                for p in &parts {
                    let res = &objects[&p.id].res;
                    match p.sub {
                        None => list.CopyBufferRegion(to, p.at, res, 0, p.len),
                        Some((sub, mut f)) => {
                            f.Offset = p.at;
                            list.CopyTextureRegion(
                                &gpu::placed_location(to, f),
                                0,
                                0,
                                0,
                                &gpu::sub_location(res, sub),
                                None,
                            );
                        }
                    }
                }
                barriers(list, &after);
            }
        })?;
    }
    let next = AtomicUsize::new(0);
    let out: std::sync::Mutex<Vec<Vec<u64>>> =
        std::sync::Mutex::new(vec![Vec::new(); reader.parts.len()]);
    std::thread::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(|| {
                while let Some((i, p)) = {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    reader.parts.get(i).map(|p| (i, p))
                } {
                    let all: Vec<u64> = reader
                        .bytes(p)
                        .chunks(PIECE)
                        .map(|c| {
                            let h = blake3::hash(c);
                            u64::from_le_bytes(h.as_bytes()[..8].try_into().unwrap_or_default())
                        })
                        .collect();
                    out.lock().unwrap_or_else(|e| e.into_inner())[i] = all;
                }
            });
        }
    });
    Ok(out.into_inner().unwrap_or_else(|e| e.into_inner()))
}

/// Runs the unit `runs` times (memory is as at its start, and is put
/// back between runs) and compares. Memory is as the last run left it.
pub(crate) fn trials(
    &mut self,
    reader: &Reader,
    unit: &Unit,
    states: &States,
    runs: u32,
    wait: bool,
) -> Result<Pieces> {
    let after = self.after(unit, states);
    let mut first: Option<Vec<Vec<u64>>> = None;
    let mut pieces = std::collections::BTreeSet::new();
    for run in 0..runs {
        if run > 0 {
            self.put_back_from(&after, states)?;
        }
        self.go(unit, wait)?;
        if runs == 1 {
            break;
        }
        let now = self.hashes_now(reader, &after)?;
        match &first {
            None => first = Some(now),
            Some(first) => {
                for (p, (a, b)) in first.iter().zip(&now).enumerate() {
                    pieces.extend(
                        a.iter()
                            .zip(b)
                            .enumerate()
                            .filter(|(_, (a, b))| a != b)
                            .map(|(i, _)| (p, i)),
                    );
                }
            }
        }
    }
    self.at = after;
    Ok(pieces.into_iter().collect())
}
}
