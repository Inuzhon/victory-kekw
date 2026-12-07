use super::*;

impl Player {
/// Each draw of one list whose pipeline's name has `text` in it, run
/// alone (with what prepares its arguments) from the memory at the list's
/// start, `runs` times: how many different contents its targets get.
pub fn diverge_draws(
    &mut self,
    s: &Search,
    text: &str,
    say: &mut dyn FnMut(String),
) -> Result<()> {
    let mut report = Report::default();
    let submits = self.edited(&s.options, &mut report, &[]);
    let flat: Vec<(usize, usize, &Vec<Cmd>)> = submits
        .iter()
        .enumerate()
        .flat_map(|(i, lists)| lists.iter().enumerate().map(move |(j, c)| (i, j, c)))
        .collect();
    let wanted = s.lists.map_or(0, |l| l.0 as usize);
    self.restore(true)?;
    self.fresh = false;
    let mut states = self.start_states();
    for (here, &(i, j, cmds)) in flat.iter().enumerate() {
        if here < wanted {
            let unit = Unit {
                submit: i,
                cmds,
                from: 0,
                to: cmds.len(),
                delta: j == 0,
            };
            self.go(&unit, s.wait_all)?;
            self.commit(&unit, &mut states)?;
            if flat.get(here + 1).is_none_or(|n| n.0 != i) {
                states.decay();
            }
            self.at = states.clone();
            continue;
        }
        let mut last = 0;
        let mut pso = NONE;
        let mut targets: Vec<u32> = Vec::new();
        for (c, cmd) in cmds.iter().enumerate() {
            match cmd {
                Cmd::Pipeline { pso: p } => pso = *p,
                Cmd::Targets { colors, depth } => {
                    targets = colors
                        .iter()
                        .chain(depth)
                        .map(|s| s.res)
                        .filter(|r| *r != NONE)
                        .collect()
                }
                _ => {}
            }
            if !matches!(
                cmd,
                Cmd::Indirect { .. }
                    | Cmd::Draw { .. }
                    | Cmd::DrawIndexed { .. }
                    | Cmd::DispatchMesh { .. }
            ) {
                continue;
            }
            let from = std::mem::replace(&mut last, c + 1);
            if !self.pipeline_name(pso).contains(text) {
                continue;
            }
            targets.sort_unstable();
            targets.dedup();
            let reader = self.reader(&targets)?;
            let unit = Unit {
                submit: i,
                cmds,
                from,
                to: c + 1,
                delta: false,
            };
            // Barriers before it in the list are made up for: textures
            // are in the states the list has them in here.
            let mut before = states.clone();
            let mut all = Vec::new();
            cmds[..from]
                .iter()
                .for_each(|c| states::changes(c, &mut all));
            all.iter().for_each(|c| before.change(c));
            let after = self.after(&unit, &before);
            let mut kinds: HashMap<Vec<Vec<u64>>, u32> = HashMap::new();
            for _ in 0..s.runs {
                let at = self.at.clone();
                self.copy_masters(&at, &before, false)?;
                self.at = before.clone();
                self.go(&unit, s.wait_all)?;
                self.at = after.clone();
                *kinds.entry(self.hashes_now(&reader, &after)?).or_default() += 1;
            }
            let at = self.at.clone();
            self.copy_masters(&at, &before, false)?;
            self.at = before.clone();
            if kinds.len() > 1 || std::env::var_os("VICTORY_REPLAY_PEEK").is_some() {
                self.peek(cmds, c, i, say)?;
            }
            let mut counts: Vec<u32> = kinds.values().copied().collect();
            counts.sort_unstable();
            say(format!(
                "command {c} (from {from}) {:?} of {}: {} outcomes {counts:?}",
                cmd,
                self.pipeline_name(pso),
                counts.len()
            ));
        }
        break;
    }
    Ok(())
}

/// `len` bytes of a buffer from `at`.
pub(crate) fn slice(&mut self, id: u32, at: u64, len: u64) -> Result<Vec<u8>> {
    let Some(o) = self.objects.get(&id) else {
        return Ok(Vec::new());
    };
    let len = len.min(self.frame.resources[o.index].desc.width.saturating_sub(at));
    if len == 0 {
        return Ok(Vec::new());
    }
    let res = o.res.clone();
    let (back, data) = gpu::buffer(
        &self.device,
        D3D12_HEAP_TYPE_READBACK,
        len,
        D3D12_RESOURCE_FLAG_NONE,
    )?;
    self.worker.run(|list| {
        // SAFETY: an open list; live buffers.
        unsafe { list.CopyBufferRegion(&back, 0, &res, at, len) };
    })?;
    // SAFETY: the mapping; the copy into it has run.
    Ok(unsafe { std::slice::from_raw_parts(data, len as usize) }.to_vec())
}

/// The words of a buffer view (raw or typed, of words).
pub(crate) fn view_words(&mut self, s: &Slot, first: u64, n: u64) -> Result<Vec<u32>> {
    let at = u64::from_le_bytes([
        s.desc[16], s.desc[17], s.desc[18], s.desc[19], s.desc[20], s.desc[21], s.desc[22],
        s.desc[23],
    ]);
    let count = u64::from(u32::from_le_bytes([
        s.desc[24], s.desc[25], s.desc[26], s.desc[27],
    ]));
    let n = n.min(count.saturating_sub(first));
    let bytes = self.slice(s.res, (at + first) * 4, n * 4)?;
    Ok(bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap_or_default()))
        .collect())
}

/// What a mesh draw of the title's (with its usual constants) reads.
pub(crate) fn peek(
    &mut self,
    cmds: &[Cmd],
    at: usize,
    submit: usize,
    say: &mut dyn FnMut(String),
) -> Result<()> {
    let mut v = [0u32; 16];
    let mut heap = NONE;
    for c in &cmds[..at] {
        match c {
            Cmd::Constants {
                graphics: true,
                param: 0,
                offset,
                values,
            } => {
                for (k, x) in values.iter().enumerate() {
                    if let Some(at) = v.get_mut(*offset as usize + k) {
                        *at = *x;
                    }
                }
            }
            Cmd::Heaps { heaps } => heap = heaps.first().copied().unwrap_or(NONE),
            _ => {}
        }
    }
    say(format!("    constants {v:x?}"));
    let slot = |p: &Player, byte: u32| p.slot_at(heap, byte >> 5, submit);
    for (name, byte, n) in [
        ("y+0", v[9], 64u64),
        ("y+32 (matrices)", v[9] + 32, 64),
        ("y+64", v[9] + 64, 32),
        ("y+96 (instances)", v[9] + 96, 64),
        ("y+128 (meshlets)", v[9] + 128, 64),
        ("y+192 (visible)", v[9] + 192, 64),
        ("x+1600", v[8] + 1600, 0),
        ("x+2752", v[8] + 2752, 0),
        ("x+2848", v[8] + 2848, 0),
    ] {
        let s = slot(self, byte);
        let words = if s.kind == slot::SRV {
            self.view_words(&s, 0, n)?
        } else {
            Vec::new()
        };
        say(format!(
            "    {name}: slot {} {}: {words:x?}",
            byte >> 5,
            self.slot_text(&s)
        ));
    }
    // The list of visible meshlets, as the mesh shader finds it.
    let lists = slot(self, v[8] + 2752);
    let word = self.view_words(&lists, u64::from((v[13] & 0x07ff_ffff) & 0x07ff_ffff), 4)?;
    let typed = slot(self, v[8] + 1600);
    let index = self.view_words(&typed, 510, 1)?;
    say(format!(
        "    list words {word:x?} (count {}, first {}), typed view slot {index:x?}",
        word.first().map_or(0, |w| w >> 15),
        word.first().map_or(0, |w| w & 0x7fff)
    ));
    if let (Some(w), Some(i)) = (word.first(), index.first()) {
        let s = self.slot_at(heap, i & 0x07ff_ffff, submit);
        say(format!("    typed view: {}", self.slot_text(&s)));
        if s.kind == slot::SRV && s.res != NONE {
            let list =
                self.view_words(&s, u64::from(w & 0x7fff) * 16, u64::from(w >> 15) + 16)?;
            say(format!("    visible meshlets: {list:x?}"));
        }
    }
    Ok(())
}

/// What the heap slots hold that a draw's constants name, as the title's
/// shaders find them: byte offsets in the view heap among its first
/// constants, a descriptor of 32 bytes each.
pub fn slots(&self, list: u32, command: usize, say: &mut dyn FnMut(String)) -> Result<()> {
    let mut here = 0;
    for (i, s) in self.frame.submits.iter().enumerate() {
        for &l in s.lists.iter().filter(|&&l| l != MISSING) {
            if here == list {
                let cmds = &self.commands[l as usize];
                say(self.describe(cmds, command));
                let mut values = [[0u32; 16]; 3];
                let mut heap = NONE;
                for c in &cmds[..command] {
                    match c {
                        Cmd::Constants {
                            param,
                            offset,
                            values: v,
                            ..
                        } => {
                            for (k, x) in v.iter().enumerate() {
                                if let Some(all) = values.get_mut(*param as usize)
                                    && let Some(at) = all.get_mut(*offset as usize + k)
                                {
                                    *at = *x;
                                }
                            }
                        }
                        Cmd::Heaps { heaps } => heap = heaps.first().copied().unwrap_or(NONE),
                        _ => {}
                    }
                }
                say(format!("heap {heap}, constants {values:x?}"));
                let mut bases: Vec<u32> = values
                    .iter()
                    .flatten()
                    .map(|v| v >> 5)
                    .filter(|v| *v > 64)
                    .collect();
                bases.dedup();
                for base in bases {
                    for k in 0..12 {
                        let s = self.slot_at(heap, base + k, i);
                        if s.kind != slot::EMPTY {
                            say(format!("  slot {base}+{k}: {}", self.slot_text(&s)));
                        } else {
                            say(format!("  slot {base}+{k}: never written"));
                        }
                    }
                }
            }
            here += 1;
        }
    }
    Ok(())
}

/// A heap slot as it was for a submission.
pub(crate) fn slot_at(&self, heap: u32, at: u32, submit: usize) -> Slot {
    let late = self.frame.submits[..=submit].iter().rev().find_map(|s| {
        s.views
            .iter()
            .rev()
            .find(|(h, i, _)| *h == heap && *i == at)
            .map(|v| v.2)
    });
    late.unwrap_or_else(|| {
        let runs = self
            .frame
            .descriptor_heaps
            .iter()
            .find(|h| h.id == heap)
            .map(|h| &h.runs);
        runs.and_then(|runs| {
            let k = runs.partition_point(|r| r.0 <= at).checked_sub(1)?;
            let (first, n, s) = &runs[k];
            (at - first < *n).then_some(*s)
        })
        .unwrap_or(Slot::EMPTY)
    })
}

pub(crate) fn slot_text(&self, s: &Slot) -> String {
    let word = |i: usize| {
        u32::from_le_bytes([
            s.desc[i * 4],
            s.desc[i * 4 + 1],
            s.desc[i * 4 + 2],
            s.desc[i * 4 + 3],
        ])
    };
    let kind = ["empty", "cbv", "srv", "uav", "sampler", "rtv", "dsv"]
        .get(s.kind as usize)
        .copied()
        .unwrap_or("?");
    let res = if s.res == NONE {
        "null".into()
    } else {
        self.called(s.res)
    };
    match s.kind {
        slot::CBV => format!("cbv {res} +{:#x} size {:#x}", s.address(), word(2)),
        _ => format!(
            "{kind} format {} dimension {} first {} count {} stride {} flags {}: {res}",
            word(0),
            word(1),
            word(if s.kind == slot::SRV { 4 } else { 2 }),
            word(if s.kind == slot::SRV { 6 } else { 4 }),
            word(if s.kind == slot::SRV { 7 } else { 5 }),
            word(8),
        ),
    }
}

pub(crate) fn called(&self, id: u32) -> String {
    let Some(o) = self.objects.get(&id) else {
        return format!("resource {id} (not there)");
    };
    let r = &self.frame.resources[o.index];
    let d = &r.desc;
    if d.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 {
        let kind = match &r.place {
            Place::Committed { props, .. } => format!("{:?}", gpu::seen(props)),
            _ => "placed".into(),
        };
        format!("#{id} '{}' buffer {:#x} {kind}", r.name, d.width)
    } else {
        format!(
            "#{id} '{}' {}x{}x{} m{} f{}",
            r.name, d.width, d.height, d.depth, d.mips, d.format
        )
    }
}

/// Runs the unit until two runs differ, and says how.
pub(crate) fn compare(
    &mut self,
    reader: &Reader,
    unit: &Unit,
    states: &States,
    pieces: &Pieces,
    wait: bool,
) -> Result<Vec<String>> {
    let after = self.after(unit, states);
    let parts: std::collections::BTreeSet<usize> = pieces.iter().map(|p| p.0).collect();
    let mut seen: Vec<(Vec<Vec<u64>>, Vec<Vec<u8>>)> = Vec::new();
    for run in 0..8 {
        if run > 0 {
            self.put_back_from(&after, states)?;
        }
        self.go(unit, wait)?;
        let hashes = self.hashes_now(reader, &after)?;
        if seen.iter().any(|(h, _)| *h == hashes) {
            continue;
        }
        let data = parts
            .iter()
            .map(|&p| reader.bytes(&reader.parts[p]).to_vec())
            .collect();
        seen.push((hashes, data));
        if seen.len() == 2 {
            break;
        }
    }
    let mut out = Vec::new();
    // The arguments it ran with.
    if let Some(Cmd::Indirect { args, at, .. }) = unit.cmds.get(unit.to - 1)
        && let Some((p, part)) = reader.parts.iter().enumerate().find(|(_, p)| p.id == *args)
    {
        let bytes = &reader.bytes(part)[*at as usize..];
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .take(8)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap_or_default()))
            .collect();
        let each: HashSet<&Vec<u64>> = seen.iter().map(|s| &s.0[p]).collect();
        out.push(format!(
            "arguments {words:x?} (the same in all runs: {})",
            each.len() == 1
        ));
    }
    self.at = after;
    let [(_, a), (_, b)] = &seen[..] else {
        out.push("it did not differ when looked at again".into());
        return Ok(out);
    };
    // And without the command.
    let before = Unit {
        to: unit.to - 1,
        ..*unit
    };
    self.put_back(states)?;
    self.go(&before, wait)?;
    self.at = self.after(&before, states);
    let now = self.at.clone();
    self.hashes_now(reader, &now)?;
    let without: Vec<Vec<u8>> = parts
        .iter()
        .map(|&p| reader.bytes(&reader.parts[p]).to_vec())
        .collect();
    let to = self.folder.join("diverge");
    let _ = std::fs::create_dir_all(&to);
    for (k, &p) in parts.iter().enumerate().take(12) {
        let part = &reader.parts[p];
        // Both contents, to look at.
        let sub = part.sub.map_or(0, |s| s.0);
        let _ = std::fs::write(to.join(format!("{}-{sub}-0.bin", part.id)), &without[k]);
        let changed = |v: &[u8]| {
            v.chunks_exact(4)
                .zip(without[k].chunks_exact(4))
                .filter(|(x, y)| x != y)
                .count()
        };
        out.push(format!(
            "it changes {} dwords in one run, {} in another",
            changed(&a[k]),
            changed(&b[k])
        ));
        let _ = std::fs::write(to.join(format!("{}-{sub}-a.bin", part.id)), &a[k]);
        let _ = std::fs::write(to.join(format!("{}-{sub}-b.bin", part.id)), &b[k]);
        let words = |v: &[u8]| -> Vec<u32> {
            v.chunks_exact(4)
                .map(|c| u32::from_le_bytes(c.try_into().unwrap_or_default()))
                .collect()
        };
        let (x, y) = (words(&a[k]), words(&b[k]));
        let differ: Vec<usize> = (0..x.len().min(y.len()))
            .filter(|&i| x[i] != y[i])
            .collect();
        if differ.is_empty() {
            continue;
        }
        // The same words in another order: an order, not a value.
        let sorted = |v: &[u32]| {
            let mut s: Vec<u32> = differ.iter().map(|&i| v[i]).collect();
            s.sort_unstable();
            s
        };
        let order = if sorted(&x) == sorted(&y) {
            " (the same values in another order)"
        } else {
            ""
        };
        let sub = part.sub.map_or(String::new(), |(s, f)| {
            format!(" subresource {s} pitch {}", f.Footprint.RowPitch)
        });
        let sample: Vec<String> = differ
            .iter()
            .take(8)
            .map(|&i| format!("+{:#x}: {:08x} {:08x}", i * 4, x[i], y[i]))
            .collect();
        out.push(format!(
            "writes {}{sub}: {} of {} dwords differ, {:#x}..{:#x}{order}: {}",
            self.called(part.id),
            differ.len(),
            x.len(),
            differ[0] * 4,
            differ[differ.len() - 1] * 4 + 4,
            sample.join(", ")
        ));
    }
    if parts.len() > 12 {
        out.push(format!("and {} more parts", parts.len() - 12));
    }
    Ok(out)
}
}
