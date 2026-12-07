use super::super::*;
use super::*;
use super::fills::mapped;

impl Host {
/// With flights in the air: if what keeps `runs` from being prepared
/// now is reads of title memory that can all be done on the card
/// ([`stage`]), the list that does them. `None` if nothing is in the
/// way or the old wait is due. Under the submission lock. With `later`
/// the slots it fills are not written here but kept in it
/// ([`Taken::slots`]).
pub(crate) fn card_steps(&self, runs: &[&HostList], later: bool) -> Option<Taken> {
    if stage() == 0 || !relay_exact() {
        return None;
    }
    let (written, copies) = {
        let line = line();
        if line.blocking().is_empty() {
            return None;
        }
        (line.blocking().clone(), copies(&line))
    };
    let blocked = blocked_by(&written, runs, false).is_some();
    let mut forwards = Vec::new();
    let seen = copied_reads(&copies, runs, forward_on().then_some(&mut forwards));
    if let Some(seen) = seen {
        COPIED[usize::from(seen.host)].fetch_add(1, Ordering::Relaxed);
    }
    if !blocked && seen.is_none() && forwards.is_empty() {
        return None;
    }
    let taken = match seen {
        Some(seen) => Err(seen.why()),
        None => self.take_steps(&written, runs, forwards, later),
    };
    match taken {
        Ok(taken) => taken,
        Err(why) => {
            DONE[3].fetch_add(1, Ordering::Relaxed);
            count_refusal(why);
            #[cfg(feature = "diagnostics")]
            refused(seen.map_or(why, |seen| seen.named()));
            let _ = why;
            None
        }
    }
}

pub(crate) fn take_steps(&self, written: &[(usize, usize)], runs: &[&HostList], forwards: Vec<Forward>, later: bool) -> Result<Option<Taken>, &'static str> {
    let mut spent = crate::timeline::span("steps on the card: chosen");
    let (mut does, steps) = does_of(written, runs);
    let serve = placed_fills();
    let by_source = !serve && placed_reads() && read_behind_placed(&mut does, written) > 0;
    if by_source && placed_read_on_cpu(&does, written) {
        return Err(PLACED_READER);
    }
    let mut served = Vec::new();
    let chosen = plan_with(&does, stage(), placed_order() || by_source || serve, serve, &mut None, &mut served)?;
    // Every fill of the submission, taken or not: one done on the CPU is
    // done now too, not after the wait ([`late`]).
    let mut learned = Vec::new();
    if super::late::on() {
        learned = (0..does.len())
            .filter(|&i| matches!(does[i], Does::Fill { src, len, .. } if super::late::written(src, src + len)))
            .collect();
    }
    // ([`put_off`]: unless one is read on the card, or reads what a flight
    // writes.)
    if !learned.is_empty()
        && (!put_off::on()
            || learned.iter().any(|&i| {
                matches!(does[i], Does::Fill { asked: true, .. }) || chosen.iter().any(|&(c, _)| c == i)
            }))
    {
        super::late::COUNTS[2].fetch_add(1, Ordering::Relaxed);
        if super::late::forget() > 0 {
            for d in &does {
                if let Does::Fill { src, len, .. } = *d
                    && super::late::written(src, src + len)
                {
                    super::late::hold(src, len);
                }
            }
        }
        return Err(WRITTEN_LATE);
    }
    if chosen.is_empty() && served.is_empty() && forwards.is_empty() {
        return Ok(None);
    }
    // The fills given a copy at its place's bytes: the slot, and where in
    // that copy's host copy on the card they are. Checked before anything
    // is recorded or written.
    let shown = show_placed(written, runs, &does, &steps, &served)?;
    spent.next("steps on the card: what holds their bytes");
    let mut writers = {
        let line = line();
        let mut all = writers(&line.line);
        all.extend(line.landing.iter().map(|w| Writer {
            shadow: w.shadow.clone(),
            ..*w
        }));
        all
    };
    let mut ops: Vec<Op> = Vec::with_capacity(chosen.len());
    // The places read (host copy, address, bytes, level), by their number
    // in `read_at`: where in the buffer between their bytes are is laid
    // out once all are known ([`lay_out`]), and `Op::at` holds the number
    // until then.
    let mut places: HashMap<(usize, usize, usize, u32), usize> = HashMap::default();
    let mut read_at: Vec<Place> = Vec::new();
    // The host copy each of `read_at` reads.
    let mut read_from: Vec<Arc<Shadow>> = Vec::new();
    // Some 2,800 fills a frame, of a few hundred places: what holds each
    // is looked for once, as long as no copy is added to the writers.
    let mut held: HashMap<(usize, usize), Arc<Shadow>> = HashMap::default();
    let mode = direct_constants();
    let writes = mode.map(|_| writes_during(runs));
    let mut eligible = 0;
    let mut room = HashMap::default();
    #[cfg(feature = "diagnostics")]
    let mut selected_cbv_slots = Vec::new();
    for &(i, level) in &chosen {
        let Some(((src, _), (dst, _))) = reads_writes(&does[i]) else {
            continue;
        };
        let (Does::Copy { len, .. } | Does::Fill { len, .. }) = does[i] else {
            continue;
        };
        if len == 0 {
            return Err("nothing to read");
        }
        let from = match held.get(&(src, len)) {
            Some(from) => from.clone(),
            None => {
                let from = holder(&writers, src, src + len)?;
                held.insert((src, len), from.clone());
                from
            }
        };
        #[cfg(feature = "diagnostics")]
        let mut selected_cbv = None;
        let to = match does[i] {
            Does::Copy { .. } => {
                let to = holder(&writers, dst, dst + len)?;
                if elsewhere(&does, Arc::as_ptr(&to) as usize, dst, dst + len) {
                    return Err("another host copy of what it writes is read");
                }
                if !mapped(dst, dst + len, &mut room) {
                    return Err("not all of what it writes is mapped");
                }
                // What the steps behind it read of it is in that host
                // copy, or nowhere.
                writers.push(Writer {
                    shadow: Some(to.clone()),
                    from: dst,
                    to: dst + len,
                    copy: true,
                });
                held.clear();
                To::Copy(to, dst)
            }
            _ => match with_fill(runs, steps[i], |_deferred, _guest_src, _guest_len, to| {
                #[cfg(feature = "diagnostics")]
                if let FillTo::Slot(_, slot) = to
                    && _deferred.gbuffer_cbv.iter().any(|sample| sample.overlaps(_guest_src, _guest_len))
                {
                    selected_cbv = Some(crate::capture::dlss::SelectedCbvSlot {
                        list_address: steps[i].0,
                        step: steps[i].1,
                        slot: *slot,
                        guest_src: _guest_src,
                        len: _guest_len,
                        gpu_src: src,
                    });
                }
                to.clone()
            }) {
                Some(FillTo::Slot(heap, index)) => To::Slot(heap, index),
                Some(FillTo::Buffer(buffer, offset)) => To::Buffer(buffer, offset),
                None => continue,
            },
        };
        let can_bind = matches!(to, To::Slot(..)) && from.carded() && writes.as_ref().is_some_and(|writes| {
            stable_constant(from.gpu(src as u64), src, len, from.left(src as u64), writes)
        });
        eligible += u64::from(can_bind);
        // Off-line slot writing keeps one place for the sender thread
        // and cannot name the source buffer: those slots take the copy.
        let direct = mode == Some(true) && can_bind && !later;
        let number = if direct {
            0
        } else {
            let place = (Arc::as_ptr(&from) as usize, src, len, level);
            match places.get(&place) {
                Some(&number) => number,
                None => {
                    if !mapped(src, src + len, &mut room) {
                        return Err("not all of what it reads is mapped");
                    }
                    let number = read_at.len();
                    read_at.push(Place { from: place.0, src, len, level, slot: false, at: 0 });
                    read_from.push(from.clone());
                    places.insert(place, number);
                    number
                }
            }
        };
        if !direct {
            // A constant buffer view must be on 256 bytes in the buffer.
            read_at[number].slot |= matches!(to, To::Slot(..));
            #[cfg(feature = "diagnostics")]
            if let Some(selected) = selected_cbv {
                selected_cbv_slots.push(selected);
            }
        }
        ops.push(Op {
            from: (from, src),
            len,
            direct,
            at: number as u64,
            level,
            to,
        });
    }
    let read_spans = lay_out(&mut read_at, join_gap());
    let end = read_spans.iter().map(|s| s.at + s.len as u64).max().unwrap_or(0);
    if end > BETWEEN {
        return Err("too much at once");
    }
    for op in &mut ops {
        if !op.direct {
            op.at = read_at[op.at as usize].at;
        }
    }
    // Copies of earlier flights brought into another host copy
    // ([`forward_on`]): their places in the buffer between, after the
    // reads (on 256 bytes, as the reads' own places are laid out).
    let mut end = end.next_multiple_of(256);
    let mut forwarded = Vec::with_capacity(forwards.len());
    for f in &forwards {
        let len = (f.end - f.at) as u64;
        if end + len > BETWEEN {
            return Err("too much at once");
        }
        forwarded.push(end);
        end = (end + len).next_multiple_of(256);
    }
    spent.next("steps on the card: the list");
    let Some(own) = self.own_list() else {
        return Err("no host list or buffer for it");
    };
    // First every refresh, then the writes: the bytes compared with are
    // the title's. (One step for each host copy, over all that is read of
    // it: a flush brings a copy up to date from the first range asked for
    // to the last, whatever the steps.)
    let mut spans: ByCopy<(Arc<Shadow>, usize, usize)> = ByCopy::default();
    for op in &ops {
        let to = match &op.to {
            To::Copy(to, dst) => Some((to, *dst)),
            _ => None,
        };
        for (shadow, at) in std::iter::once((&op.from.0, op.from.1)).chain(to) {
            let span = spans.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| (shadow.clone(), at, at + op.len));
            (span.1, span.2) = (span.1.min(at), span.2.max(at + op.len));
        }
    }
    for (shadow, from, to) in spans.into_values() {
        shadow.refresh(&own.list, from as u64, (to - from) as u64);
    }
    let mut copied = Vec::new();
    for op in &ops {
        if let To::Copy(to, dst) = &op.to {
            to.gpu_writes(&own.list, *dst as u64, op.len as u64);
            copied.push((to.clone(), *dst, *dst + op.len));
        }
    }
    #[cfg(feature = "diagnostics")]
    own.list.note_op(|| {
        format!(
            "{} copies of title memory done on the card and {} brought into other host copies, {end} bytes (VICTORY_CARD_STEPS)",
            ops.len(),
            forwards.len()
        )
    });
    // (No level when every taken fill is shown a copy at its place and
    // nothing is brought into another host copy: our list then goes to
    // the card empty.)
    let levels = match ops.iter().map(|op| op.level).max() {
        Some(level) => level + 1,
        None => u32::from(!forwards.is_empty()),
    };
    // Collect buffers touched only by later levels so level 0 emits one
    // deduplicated resource-scoped UAV barrier batch covering all levels.
    let mut later_uav: Vec<&ID3D12Resource> = Vec::new();
    if levels > 1 {
        for s in read_spans.iter().filter(|s| s.level > 0) {
            later_uav.push(&read_from[s.first].buffer);
        }
        for op in ops.iter().filter(|op| op.level > 0) {
            match &op.to {
                To::Copy(to, _) => later_uav.push(&to.buffer),
                To::Buffer(buffer, _) => later_uav.push(buffer),
                To::Slot(..) => {}
            }
        }
    }
    for level in 0..levels {
        // One copy for each span of places of this level.
        let mut reads: Vec<(&ID3D12Resource, u64, u64, u64)> = read_spans
            .iter()
            .filter(|s| s.level == level)
            .map(|s| {
                let from = &read_from[s.first];
                (&from.buffer, from.offset(s.src as u64), s.at, s.len as u64)
            })
            .collect();
        let mut writes = Vec::new();
        // Those first: what the submission's copies write over them
        // comes after.
        for (f, &at) in forwards.iter().zip(&forwarded).filter(|_| level == 0) {
            let len = (f.end - f.at) as u64;
            reads.push((&f.from.buffer, f.from.offset(f.at as u64), at, len));
            writes.push((&f.to.buffer, f.to.offset(f.at as u64), at, len));
        }
        for op in ops.iter().filter(|op| op.level == level) {
            let len = op.len as u64;
            match &op.to {
                To::Copy(to, dst) => writes.push((&to.buffer, to.offset(*dst as u64), op.at, len)),
                To::Buffer(buffer, offset) => writes.push((buffer, *offset, op.at, len)),
                To::Slot(..) => {}
            }
        }
        let first_uav = (level == 0).then_some(later_uav.as_slice());
        record(first_uav, &own.list.list, &own.between, &reads, &writes);
    }
    // What the fills read, read back ([`late`]): each place once, and
    // where its bytes are in the buffer between.
    let mut sent: Vec<(usize, usize, u64)> = Vec::new();
    if let Some(back) = own.back.as_ref().filter(|_| super::late::on() && end > 0) {
        // (The buffer between is readable as constants and as a copy
        // source after the last level.)
        // SAFETY: an open list; both buffers live and `BETWEEN` long.
        unsafe { own.list.list.CopyBufferRegion(back, 0, &own.between, 0, end) };
        let mut seen: HashMap<(usize, usize), ()> = HashMap::default();
        for op in ops.iter().filter(|op| !matches!(op.to, To::Copy(..))) {
            if seen.insert((op.from.1, op.len), ()).is_none() {
                sent.push((op.from.1, op.len, op.at));
            }
        }
    }
    own.list.close();
    // SAFETY: a live buffer.
    let gpu = unsafe { own.between.GetGPUVirtualAddress() };
    spent.next("steps on the card: the slots");
    let parts = if ops.len() < 256 { 1 } else { 8 };
    // With `later` (`VICTORY_OFF_LINE`): kept for the thread that sends
    // the submission ([`Slots::write`]); else written here, as always.
    let slots = if later {
        Some(Slots {
            ops: ops
                .iter()
                .filter(|op| !op.direct)
                .filter_map(|op| match op.to {
                    To::Slot(heap, index) => Some((heap, index, gpu + op.at, op.len as u32)),
                    _ => None,
                })
                .collect(),
            between: own.between.clone(),
            parts,
        })
    } else {
        // (11,000 slots a frame in a street, two descriptors each: on
        // several threads, a slot always on the same one, in the steps'
        // order.)
        crate::land::each_under(parts, &|part| {
            crate::descriptor::constant_slots_batch(
                &own.between,
                gpu,
                ops.iter().filter(|op| !op.direct).filter_map(|op| match op.to {
                    To::Slot(heap, index) if index as usize / 4 % parts == part => {
                        Some((heap, index, gpu + op.at, op.len as u32))
                    }
                    _ => None,
                }),
            );
        });
        // Their source stays live for the submission's draws: bound at
        // the draw instead of copied into the buffer between.
        for op in ops.iter().filter(|op| op.direct) {
            if let To::Slot(heap, index) = op.to {
                crate::descriptor::constant_slot(
                    heap,
                    index,
                    &op.from.0.buffer,
                    op.from.0.gpu(op.from.1 as u64),
                    op.len as u32,
                );
            }
        }
        None
    };
    // The fills shown a copy at its place are written here in both
    // cases: they are not among `ops`, so no slot is written twice.
    for s in &shown {
        crate::descriptor::constant_slot(s.heap, s.index, &s.shadow.buffer, s.gpu, s.len);
    }
    let copies = ops.iter().filter(|op| matches!(op.to, To::Copy(..))).count();
    let slot_ops = ops.iter().filter(|op| matches!(op.to, To::Slot(..))).count();
    let direct = ops.iter().filter(|op| op.direct).count();
    CONSTANTS[0].fetch_add(eligible, Ordering::Relaxed);
    CONSTANTS[1].fetch_add(direct as u64, Ordering::Relaxed);
    CONSTANTS[2].fetch_add((slot_ops - direct) as u64, Ordering::Relaxed);
    // Only keys left over from the shared scratch allocation correspond
    // to actual copy commands eliminated for every user of that source.
    CONSTANTS[4].fetch_add(places.len() as u64, Ordering::Relaxed);
    DONE[0].fetch_add((ops.len() - copies - direct) as u64, Ordering::Relaxed);
    DONE[1].fetch_add(copies as u64, Ordering::Relaxed);
    DONE[2].fetch_add(ops.iter().filter(|op| !op.direct).map(|op| op.len as u64).sum(), Ordering::Relaxed);
    SERVED.fetch_add(shown.len() as u64, Ordering::Relaxed);
    READS.fetch_add(read_spans.len() as u64, Ordering::Relaxed);
    COPIED[2].fetch_add(forwards.len() as u64, Ordering::Relaxed);
    COPIED[3].fetch_add(forwards.iter().map(|f| (f.end - f.at) as u64).sum(), Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    noted(&ops);
    spent.end();
    let put_off: std::collections::HashSet<(usize, usize), std::hash::BuildHasherDefault<AddressHash>> =
        learned.iter().map(|&i| steps[i]).collect();
    let steps: std::collections::HashSet<(usize, usize), std::hash::BuildHasherDefault<AddressHash>> =
        chosen.iter().map(|&(i, _)| steps[i]).chain(served.iter().map(|&(i, _)| steps[i])).collect();
    // The fills left to the CPU: done when the submission is prepared,
    // now, into upload memory that holds them until its lists are reset.
    let mut cpu = Vec::new();
    let mut later = Vec::new();
    if super::late::on() {
        for list in runs {
            let at = std::ptr::from_ref::<HostList>(list) as usize;
            for (i, step) in list.deferred().copies.iter().enumerate() {
                if let &Step::Fill(dst, src, len, _) = step
                    && !steps.contains(&(at, i))
                {
                    cpu.push((dst, src, len));
                    if put_off.contains(&(at, i)) {
                        later.push((dst, src, len));
                    }
                }
            }
        }
    }
    let mut steps = steps;
    steps.extend(put_off);
    Ok(Some(Taken {
        own,
        steps,
        copied,
        _forwards: forwards,
        sent,
        cpu,
        put_off: later,
        slots,
        #[cfg(feature = "diagnostics")]
        selected_cbv_slots,
    }))
}

/// A list of ours open for recording, and its buffer.
pub(crate) fn own_list(&self) -> Option<Own> {
    let pooled = POOL.lock().unwrap_or_else(|e| e.into_inner()).pop();
    if let Some(own) = pooled {
        own.list.reset();
        return Some(own);
    }
    let between = self.uav_buffer(BETWEEN)?;
    name(&between, || "copies of title memory on the card".into());
    let list = self.new_list().ok()?;
    let back = if super::late::on() { self.read_back_buffer(BETWEEN) } else { None };
    Some(Own { list, between, back })
}
}
