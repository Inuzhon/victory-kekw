use super::*;

/// After `list` has run: the texels its read-backs copied into host
/// buffers of ours go to the title's memory (`HostList::defer_read_back`).
///
/// A submission that is waited for did this itself. One sent ahead
/// ([`late`]) did not, at any stage: the flights' lists were settled
/// without it, so the title read a buffer nobody wrote, as before read-backs
/// were made (the exposure metering's two small float targets, every frame).
pub(crate) fn read_backs(list: &HostList) {
    #[cfg(feature = "diagnostics")]
    {
        let (dlss, materials, gbuffer, depth, pre_resolve, third_draw) = {
            let mut deferred = list.deferred();
            (
                std::mem::take(&mut deferred.dlss_capture),
                std::mem::take(&mut deferred.material_probes),
                std::mem::take(&mut deferred.gbuffer_capture),
                deferred.gbuffer_depth.take(),
                deferred.gbuffer_pre_resolve.take(),
                deferred.gbuffer_third_draw.take(),
            )
        };
        for pair in dlss {
            crate::capture::dlss::finished(pair);
        }
        for material in materials {
            material.finished();
        }
        crate::capture::dlss::finished_gbuffer(gbuffer);
        if let Some(sample) = depth {
            crate::capture::dlss::finished_gbuffer_depth(sample);
        }
        if let Some(sample) = pre_resolve {
            crate::capture::dlss::finished_gbuffer_pre_resolve(sample);
        }
        if let Some(sample) = third_draw {
            crate::capture::dlss::finished_third_draw(*sample);
        }
    }
    // Textures shaders wrote that the title reads on the CPU
    // ([`crate::texback`]).
    for back in &list.deferred().texture_backs {
        crate::texback::land(back);
    }
    for (buffer, at, shape) in &list.deferred().backs {
        let crate::resource::ReadbackRows { row, rows, depth, pitch, slice_pitch } = *shape;
        let stride = row.next_multiple_of(256);
        let needed = (rows * depth - 1) * stride + row;
        if needed > buffer.capacity() as usize {
            continue;
        }
        let from = buffer.data();
        // SAFETY: a persistently mapped read-back buffer of ours, written by
        // the list that has run; the title's destination holds every row
        // (checked when the copy was recorded).
        unsafe {
            for slice in 0..depth {
                for line in 0..rows {
                    let source = from.add((slice * rows + line) * stride);
                    let destination = (*at as *mut u8).add(slice * slice_pitch + line * pitch);
                    std::ptr::copy_nonoverlapping(source, destination, row);
                }
            }
            // The walls trace: what the title is handed (one row of at
            // most 24 values: its 5x1 and 1x1 float targets).
            if walls_trace() && depth == 1 && rows == 1 && row <= 96 {
                let mut values = [0f32; 24];
                std::ptr::copy_nonoverlapping(from, values.as_mut_ptr().cast::<u8>(), row & !3);
                tracing::info!(
                    frame = crate::frame::current(),
                    to = format_args!("{:#x}", *at),
                    bytes = row,
                    values = ?&values[..row / 4],
                    "walls trace: a read-back lands in title memory"
                );
            }
        }
    }
}

/// After the card ran what declared `back`: what shaders wrote there goes
/// into title memory, and the ranges are done with.
pub(crate) fn hand_back(back: &[Declared]) {
    if crate::shadow::wide_back() {
        // Every range first (the pieces that differ, found on several
        // threads), then the merges, in order, as below.
        let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
        for (shadow, declared) in back {
            if shadow.carded() {
                continue;
            }
            let mut sorted = declared.clone();
            sorted.sort_unstable();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (from, to) in sorted {
                match spans.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => spans.push((from, to)),
                }
            }
            work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
        }
        #[cfg(feature = "diagnostics")]
        let scanning = std::time::Instant::now();
        let found = crate::shadow::find_all(&work);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
        for ((shadow, from, to), found) in work.iter().zip(found) {
            let written = shadow.copy_back_with(*from, to - from, Some(found));
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(*from, to - from, written);
        }
        for (shadow, declared) in back {
            shadow.copy_back_done(declared);
        }
        return;
    }
    for (shadow, declared) in back {
        if shadow.carded() {
            // Done before (`Host::card_back`).
            shadow.copy_back_done(declared);
            continue;
        }
        // Each byte compared once: the world declares dozens of views
        // of its 174 MB heap that overlap almost entirely, and comparing
        // every one whole was gigabytes a frame (0.3-0.5 s) for the few
        // MB shaders wrote. Only ranges that overlap or touch are
        // joined: what lies between two was not given to shaders (the
        // snapshot does not hold it).
        let mut sorted = declared.clone();
        sorted.sort_unstable();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for (from, to) in sorted {
            match spans.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => spans.push((from, to)),
            }
        }
        for (from, to) in spans {
            let written = shadow.copy_back(from, to - from);
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(from, to - from, written);
        }
        shadow.copy_back_done(declared);
    }
}
