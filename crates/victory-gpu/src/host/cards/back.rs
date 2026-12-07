use super::super::*;

impl Host {
/// After a submission ran, for copies in the card's memory: the pieces
/// of the declared ranges that the compare found differing (all of a
/// range it did not compare) are fetched, with one more wait for the
/// card, and what shaders wrote in them goes into title memory.
/// `submitted` is the last value signalled on the fence. `seen` holds
/// the pieces fetched already since the card was last waited for
/// (several submissions settled together name the same ones).
pub(crate) fn card_back(
    &self,
    plan: &CardPlan,
    submitted: &mut u64,
    seen: &mut std::collections::HashSet<(usize, usize, usize)>,
) {
    if plan.ranges.is_empty() {
        return;
    }
    let Some(shared) = CARD_SHARED.get() else {
        return;
    };
    let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(work) = work.as_mut() else {
        return;
    };
    // SAFETY: the mapping of the results, which the compare (it has
    // run) wrote.
    let differs = unsafe { std::slice::from_raw_parts(shared.differs.1 as *const u32, (shared.differs.2 / 4) as usize) };
    // The pieces to fetch: the range, the offsets in its copy, and
    // where the bytes come down.
    let mut pieces: Vec<(usize, usize, usize, u64)> = Vec::new();
    let mut total = 0u64;
    plan.picked_found(differs);
    plan.lazy_found(differs);
    plan.check_gpu_ro(differs);
    for (i, r) in plan.ranges.iter().enumerate().filter(|(_, r)| !r.picked) {
        for p in 0..r.span.pieces {
            if r.compared && !torn::flagged(differs[(r.at + p) as usize]) {
                continue;
            }
            let (lo, hi) = r.shadow.card_piece(&r.span, p);
            if lo < hi && seen.insert((std::sync::Arc::as_ptr(&r.shadow) as usize, lo, hi)) {
                pieces.push((i, lo, hi, total));
                total += (hi - lo) as u64;
            }
        }
        crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
    }
    let mut written = vec![0usize; plan.ranges.len()];
    // Serialized by CARD_WORK and the submission lock; the previous copy
    // fence and CPU merge were waited for before returning.
    self.resize_fetch(&mut work.fetched, &mut work.fetched_large_at, total);
    if !pieces.is_empty() {
        let Some((fetched, data, _)) = &work.fetched else {
            if !crate::fetchmem::on() {
                fail(format_args!("no memory to fetch what shaders wrote to the card's memory ({total} bytes)"));
            }
            // Not fatal: nothing is merged, and
            // the pieces stay as they were in title memory until a later
            // fetch of them.
            crate::fetchmem::skipped("card back", total, pieces.len());
            return;
        };
        let waiting = std::time::Instant::now();
        let (allocator, list) = &work.fetch;
        // SAFETY: the list's last run was waited for; live buffers; the
        // fence and event are ours, under the submission lock.
        let ran = unsafe {
            (|| -> windows::core::Result<()> {
                allocator.Reset()?;
                list.Reset(allocator, None)?;
                for &(i, lo, hi, at) in &pieces {
                    list.CopyBufferRegion(fetched, at, &plan.ranges[i].shadow.buffer, lo as u64, (hi - lo) as u64);
                }
                list.Close()?;
                before_send(&self.queue);
                self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
                self.card_sent();
                *submitted += 1;
                self.queue.Signal(&self.fence, *submitted)?;
                self.fence.SetEventOnCompletion(*submitted, self.event)?;
                let was_working = working(false);
                WaitForSingleObject(self.event, INFINITE);
                stood(waiting);
                working(was_working);
                Ok(())
            })()
        };
        if let Err(e) = ran {
            fail(format_args!("what shaders wrote to the card's memory could not be fetched ({e})"));
        }
        {
            use crate::shadow::CARD_STATS;
            CARD_STATS[3].fetch_add(pieces.len() as u64, Ordering::Relaxed);
            CARD_STATS[4].fetch_add(total, Ordering::Relaxed);
            CARD_STATS[5].fetch_add(1, Ordering::Relaxed);
            CARD_STATS[6].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        if wide_merge() && pieces.len() >= 8 {
            // The pieces are apart from one another (each its own bytes
            // of its copy and of title memory): several at a time.
            let fetched = *data;
            let counts: std::sync::Arc<Vec<std::sync::atomic::AtomicUsize>> =
                std::sync::Arc::new((0..plan.ranges.len()).map(|_| std::sync::atomic::AtomicUsize::new(0)).collect());
            let each = pieces.len().div_ceil(8);
            let jobs: Vec<Box<dyn FnOnce() + Send>> = pieces
                .chunks(each)
                .map(|chunk| {
                    let chunk: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, u64)> =
                        chunk.iter().map(|&(i, lo, hi, at)| (plan.ranges[i].shadow.clone(), i, lo, hi, at)).collect();
                    let counts = counts.clone();
                    Box::new(move || {
                        let mut title = Vec::new();
                        for (shadow, i, lo, hi, at) in chunk {
                            // SAFETY: the mapping of the fetched bytes;
                            // the copy into it has run, and the caller
                            // waits for this job.
                            let gpu = unsafe { std::slice::from_raw_parts((fetched + at as usize) as *const u8, hi - lo) };
                            let merged = shadow.card_merge(lo, gpu, &mut title);
                            shadow.walls_merged(gpu.len(), merged);
                            counts[i].fetch_add(merged, Ordering::Relaxed);
                        }
                    }) as Box<dyn FnOnce() + Send>
                })
                .collect();
            crate::shadow::wide_run(jobs);
            for (written, count) in written.iter_mut().zip(counts.iter()) {
                *written += count.load(Ordering::Relaxed);
            }
        } else {
            let mut title = Vec::new();
            for &(i, lo, hi, at) in &pieces {
                // SAFETY: the mapping of the fetched bytes, `total` of
                // them; the copy into it has run.
                let gpu = unsafe { std::slice::from_raw_parts((*data + at as usize) as *const u8, hi - lo) };
                let merged = plan.ranges[i].shadow.card_merge(lo, gpu, &mut title);
                plan.ranges[i].shadow.walls_merged(gpu.len(), merged);
                written[i] += merged;
            }
        }
    }
    for (r, written) in plan.ranges.iter().zip(written) {
        COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
        let (from, to) = r.declared;
        #[cfg(feature = "diagnostics")]
        crate::copystat::compared(from, to - from, written);
        let _ = (from, to);
    }
}
}
