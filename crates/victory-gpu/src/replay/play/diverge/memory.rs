use super::*;

impl Player {
/// Says which resources that are not put back before a run are changed
/// by one all the same.
pub fn check_written(&mut self, say: &mut dyn FnMut(String)) -> Result<()> {
    // What is put back, is as it was.
    {
        let ids: Vec<u32> = self.masters.iter().map(|m| m.0).collect();
        let reader = self.reader(&ids)?;
        let start = self.start_states();
        let before = self.hashes_now(&reader, &start)?;
        let mut again = self.hashes_now(&reader, &start)?;
        say(format!(
            "read twice, {} parts differ",
            before.iter().zip(&again).filter(|(a, b)| a != b).count()
        ));
        for i in 0..3 {
            self.run(&Options {
                loops: 1,
                ..Options::default()
            })?;
            let ran = {
                let end: Vec<(u32, Vec<u32>)> =
                    self.end.iter().map(|(k, v)| (*k, v.clone())).collect();
                let mut s = start.clone();
                for (id, v) in end {
                    for (sub, st) in v.iter().enumerate() {
                        let sub = if v.len() == 1 { ALL } else { sub as u32 };
                        s.change(&states::Change {
                            res: id,
                            sub,
                            after: *st,
                            promoted: false,
                            alias: false,
                        });
                    }
                }
                self.hashes_now(&reader, &s)?
            };
            self.restore(true)?;
            again = self.hashes_now(&reader, &start)?;
            let differ: Vec<usize> = (0..before.len())
                .filter(|&i| before[i] != again[i])
                .collect();
            let changed = (0..before.len()).filter(|&i| before[i] != ran[i]).count();
            say(format!(
                "run {i}: {changed} parts changed by the frame, {} not put back as they were",
                differ.len()
            ));
            for &d in differ.iter().take(20) {
                let pieces = before[d]
                    .iter()
                    .zip(&again[d])
                    .filter(|(a, b)| a != b)
                    .count();
                say(format!(
                    "    {} {:?}: {pieces} of {} pieces",
                    self.called(reader.parts[d].id),
                    reader.parts[d].sub.map(|s| s.0),
                    before[d].len()
                ));
            }
        }
    }
    let put_back: HashSet<u32> = self.masters.iter().map(|m| m.0).collect();
    let others: Vec<u32> = self
        .objects
        .keys()
        .copied()
        .filter(|id| !put_back.contains(id))
        .collect();
    let reader = self.reader(&others)?;
    self.restore(true)?;
    let start = self.start_states();
    let before = self.hashes_now(&reader, &start)?;
    let o = Options {
        loops: 1,
        ..Options::default()
    };
    self.run(&o)?;
    self.restore(true)?;
    let after = self.hashes_now(&reader, &start)?;
    let mut n = 0;
    for (i, (a, b)) in before.iter().zip(&after).enumerate() {
        let pieces = a.iter().zip(b).filter(|(a, b)| a != b).count();
        if pieces > 0 {
            n += 1;
            let p = &reader.parts[i];
            let r = &self.frame.resources[self.objects[&p.id].index];
            say(format!(
                "not put back, but changed: {} {:?} idle {} late {}: {pieces} pieces of {}",
                self.called(p.id),
                r.place,
                r.idle,
                r.late,
                a.len()
            ));
        }
    }
    say(format!(
        "{} parts of {} resources looked at, {n} changed",
        reader.parts.len(),
        others.len()
    ));
    Ok(())
}

/// Puts memory back to the start of a unit in `states`, from where the
/// last run left it.
pub(crate) fn put_back(&mut self, states: &States) -> Result<()> {
    let from = self.at.clone();
    self.put_back_from(&from, states)
}

pub(crate) fn put_back_from(&mut self, from: &States, to: &States) -> Result<()> {
    self.copy_masters(from, to, false)?;
    self.at = to.clone();
    Ok(())
}

/// What memory holds after the last run is the start of what follows.
pub(crate) fn commit(&mut self, unit: &Unit, states: &mut States) -> Result<()> {
    *states = self.after(unit, states);
    self.copy_masters(&states.clone(), states, true)?;
    Ok(())
}

/// Copies the masters over the resources (which are in `from` and go to
/// `to`), or the resources into the masters.
pub(crate) fn copy_masters(&mut self, from: &States, to: &States, save: bool) -> Result<()> {
    let known: HashMap<u32, &ID3D12Resource> =
        self.masters.iter().map(|(id, m)| (*id, m)).collect();
    let (mut before, mut after, mut plain) = (Vec::new(), Vec::new(), Vec::new());
    let here = if save { COPY_SOURCE } else { COPY_DEST };
    for id in self.start.keys() {
        let Some(o) = self.objects.get(id) else {
            continue;
        };
        let (a, b) = (
            from.get(*id).unwrap_or(vec![COMMON]),
            to.get(*id).unwrap_or(vec![COMMON]),
        );
        let Some(m) = known.get(id) else {
            gpu::moves(&o.res, &a, &b, &mut plain);
            continue;
        };
        gpu::moves(&o.res, &a, &[here], &mut before);
        gpu::moves(&o.res, &[here], &b, &mut after);
        if save {
            before.push(gpu::transition(m, ALL, COPY_SOURCE, COPY_DEST));
            after.push(gpu::transition(m, ALL, COPY_DEST, COPY_SOURCE));
        }
    }
    let objects = &self.objects;
    self.worker.run(|list| {
        // SAFETY: an open list; live resources of one description.
        unsafe {
            barriers(list, &plain);
            barriers(list, &before);
            for (id, m) in &known {
                if save {
                    list.CopyResource(*m, &objects[id].res);
                } else {
                    list.CopyResource(&objects[id].res, *m);
                }
            }
            barriers(list, &after);
        }
    })?;
    Ok(())
}

/// The masters hold another state than the frame's start now.
pub(crate) fn restore_all(&mut self) -> Result<()> {
    self.note("the player's copies are no longer of the frame's start: load it again".into());
    Ok(())
}

/// A command in words: its pipeline, what its list bound for it, and the
/// barriers since the last command that worked.
pub(crate) fn describe(&self, cmds: &[Cmd], at: usize) -> String {
    let mut pso = NONE;
    let mut binds: BTreeMap<(bool, u32), String> = BTreeMap::new();
    let mut since: Vec<String> = Vec::new();
    let mut targets = String::new();
    for c in &cmds[..at] {
        match c {
            Cmd::Pipeline { pso: p } => pso = *p,
            Cmd::RootSignature { graphics, .. } => binds.retain(|k, _| k.0 != *graphics),
            Cmd::RootView {
                graphics,
                kind,
                param,
                va,
            } => {
                let kind = ["", "cbv", "srv", "uav"]
                    .get(*kind as usize)
                    .copied()
                    .unwrap_or("");
                let text = match va {
                    Va::At { res, offset } => {
                        format!("{kind} {} +{offset:#x}", self.called(*res))
                    }
                    _ => format!("{kind} null"),
                };
                binds.insert((*graphics, *param), text);
            }
            Cmd::Table {
                graphics,
                param,
                heap,
                slot,
            } => {
                binds.insert(
                    (*graphics, *param),
                    format!("table heap {heap} slot {slot}"),
                );
            }
            Cmd::Constants {
                graphics,
                param,
                offset,
                values,
            } => {
                let text = format!("constants +{offset} {values:x?}");
                binds
                    .entry((*graphics, *param))
                    .and_modify(|t| *t = format!("{t}, {text}"))
                    .or_insert(text);
            }
            Cmd::Targets { colors, depth } => {
                let all: Vec<String> = colors
                    .iter()
                    .chain(depth)
                    .map(|s| self.called(s.res))
                    .collect();
                targets = all.join(", ");
            }
            Cmd::Barriers { all } => since.extend(all.iter().map(|b| match b {
                Barrier::Transition {
                    res, before, after, ..
                } => format!("{} {before:#x}->{after:#x}", self.called(*res)),
                Barrier::Uav { res: 0, .. } => "all uav".into(),
                Barrier::Uav { res, .. } => format!("uav {}", self.called(*res)),
                Barrier::Alias { .. } => "alias".into(),
            })),
            _ => {}
        }
        if c.works() {
            since.clear();
        }
    }
    let graphics = !matches!(cmds[at], Cmd::Dispatch { .. });
    let binds: Vec<String> = binds
        .iter()
        .filter(|(k, _)| k.0 == graphics)
        .map(|(k, t)| format!("[{}] {t}", k.1))
        .collect();
    let mut text = format!("{:?}", cmds[at]);
    if cmds[at].runs_shaders() {
        text += &format!(" of {}", self.pipeline_name(pso));
        text += &format!("\n    bound: {}", binds.join("; "));
        if graphics && !targets.is_empty() {
            text += &format!("\n    targets: {targets}");
        }
    }
    text + &format!(
        "\n    barriers since the command before: {}",
        since.join("; ")
    )
}

/// Says which lists (of the list in `s.lists`: which commands) change
/// words of a buffer, and to what.
pub fn watch(
    &mut self,
    s: &Search,
    parts: &[(u32, u64, u64)],
    say: &mut dyn FnMut(String),
) -> Result<()> {
    let mut report = Report::default();
    let submits = self.edited(&s.options, &mut report, &[]);
    self.restore(true)?;
    self.fresh = false;
    let words = |p: &mut Player| -> Result<Vec<Vec<u32>>> {
        parts
            .iter()
            .map(|&(id, at, len)| {
                let bytes = p.slice(id, at, len)?;
                Ok(bytes
                    .chunks_exact(4)
                    .map(|c| u32::from_le_bytes(c.try_into().unwrap_or_default()))
                    .collect())
            })
            .collect()
    };
    let mut was = words(self)?;
    say(format!("at the start: {was:x?}"));
    let mut global = 0u32;
    for (i, lists) in submits.iter().enumerate() {
        for (j, cmds) in lists.iter().enumerate() {
            let here = global;
            global += 1;
            let inside = s.lists.is_some_and(|(a, b)| (a..=b).contains(&here));
            let mut cuts: Vec<usize> = vec![0];
            if inside {
                cuts.extend((0..cmds.len()).filter(|&c| cmds[c].works()).map(|c| c + 1));
            }
            if *cuts.last().unwrap_or(&0) != cmds.len() {
                cuts.push(cmds.len());
            }
            for k in 0..cuts.len() - 1 {
                let unit = Unit {
                    submit: i,
                    cmds,
                    from: cuts[k],
                    to: cuts[k + 1],
                    delta: j == 0 && k == 0,
                };
                self.go(&unit, s.wait_all)?;
                let now = words(self)?;
                if now != was {
                    if inside {
                        let last = (unit.from..unit.to)
                            .rev()
                            .find(|&c| cmds[c].works())
                            .unwrap_or(unit.to - 1);
                        say(format!(
                            "list {here} (submission {i}, its list {j}) command {last}: {}",
                            self.describe(cmds, last)
                        ));
                    } else {
                        say(format!("list {here} (submission {i}, its list {j})"));
                    }
                    for (n, (a, b)) in was.iter().zip(&now).enumerate() {
                        let changed: Vec<String> = a
                            .iter()
                            .zip(b)
                            .enumerate()
                            .filter(|(_, (a, b))| a != b)
                            .take(40)
                            .map(|(w, (a, b))| format!("+{:#x}: {a:x} -> {b:x}", w * 4))
                            .collect();
                        if !changed.is_empty() {
                            say(format!("    part {n}: {}", changed.join(", ")));
                        }
                    }
                    was = now;
                }
            }
            if s.options.only.is_some_and(|(_, b)| here >= b) {
                return Ok(());
            }
        }
    }
    Ok(())
}
}
