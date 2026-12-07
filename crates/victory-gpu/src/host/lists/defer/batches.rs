use super::*;

impl HostList {
/// A device-local unordered-access buffer of at least `size` bytes for
/// clamped indirect arguments, reused across executions and resets of the
/// list. Smaller buffers replaced mid-list stay alive until
/// [`HostList::reset`].
pub(crate) fn indirect_scratch(&self, size: u64) -> Option<ID3D12Resource> {
    let needed = size.max(crate::ahead::SIZE);
    let mut slot = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((buffer, cap)) = &*slot
        && *cap >= needed
    {
        return Some(buffer.clone());
    }
    let prev = slot.as_ref().map_or(0, |(_, cap)| *cap);
    let alloc = uav_pool::uav_bucket_size(prev.saturating_mul(2).max(needed));
    let buffer = uav_pool::take_uav(host()?, alloc)?;
    name(&buffer, || format!("indirect arguments {alloc:#x}"));
    let old = slot.replace((buffer.clone(), alloc));
    drop(slot);
    if let Some((old_buf, old_cap)) = old {
        // It ends the list common, as every scratch buffer does.
        self.indirect_common(&old_buf);
        self.deferred().retired_uavs.push((old_buf, old_cap));
    }
    Some(buffer)
}

/// Where the next batch of clamped records goes: a device-local buffer
/// the list keeps from recording to recording, the batch's place in it
/// and the state the buffer is in. Every batch of a recording has a place
/// of its own: the executions before it may still read theirs.
pub(crate) fn batch_place(&self) -> Option<(ID3D12Resource, u32, D3D12_RESOURCE_STATES)> {
    use crate::indirect::batch::{JOBS, SLOT};
    let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
    let (buffer, i) = ((args.1 / BATCHES) as usize, args.1 % BATCHES);
    if buffer == args.0.len() {
        // One a list that has run gave back ([`HostList::reset`]), else a
        // new one.
        let spare = BATCH_SPARES.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let made = match spare {
            Some(spare) => spare,
            None => {
                let size = uav_pool::BATCH_ARGS_BYTES;
                let made = uav_pool::take_uav(host()?, size)?;
                name(&made, || format!("indirect batches {size:#x}"));
                made
            }
        };
        args.0.push(made);
    }
    args.1 += 1;
    // (Its first batch finds it as the recording before left it:
    // `batches_common`.)
    let state = if i == 0 { D3D12_RESOURCE_STATE_COMMON } else { D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT };
    Some((args.0[buffer].clone(), i * JOBS * SLOT, state))
}

/// Before the list closes: the buffers of `HostList::between` go back to
/// the common state, so repeated submissions and pool reuse find them so.
pub(in crate::host) fn between_common(&self) {
    let between = std::mem::take(&mut self.deferred().between_uavs);
    if between.is_empty() {
        return;
    }
    let barriers: Vec<D3D12_RESOURCE_BARRIER> = between
        .iter()
        .map(|(b, _)| transition(b, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON))
        .collect();
    // SAFETY: an open list and live buffers this recording left in
    // `COPY_SOURCE`.
    unsafe { self.list.ResourceBarrier(&barriers) };
    self.deferred().retired_uavs.extend(between);
}

/// Before the list closes: the scratch buffers of the batched clamps go
/// back to the common state, where the next recording expects them.
pub(in crate::host) fn batches_common(&self) {
    let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
    let used = std::mem::take(&mut args.1).div_ceil(BATCHES) as usize;
    if close_lean() >= 2 {
        return;
    }
    let barriers: Vec<D3D12_RESOURCE_BARRIER> = args.0[..used]
        .iter()
        .map(|b| transition(b, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COMMON))
        .collect();
    if !barriers.is_empty() {
        // SAFETY: an open list and live buffers this recording left in
        // `INDIRECT_ARGUMENT`.
        unsafe { crate::barstat::rb(&self.list, &barriers) };
    }
}

/// Moves `scratch` back to the common state if a clamp left it readable
/// as indirect arguments ([`HostList::indirect_readable`]): where the
/// list's first clamp expects it. Done before the list closes and before
/// a bigger scratch buffer replaces it: one barrier per list (where
/// there was one per indirect execution), and the list ends as it
/// begins however it is submitted.
pub(in crate::host) fn indirect_common(&self, scratch: &ID3D12Resource) {
    {
        let mut deferred = self.deferred();
        if deferred.indirect_readable != scratch.as_raw() as usize {
            return;
        }
        deferred.indirect_readable = 0;
    }
    let barrier = transition(
        scratch,
        D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
        D3D12_RESOURCE_STATE_COMMON,
    );
    // SAFETY: an open list and a live buffer this recording left in
    // `INDIRECT_ARGUMENT`.
    unsafe { crate::barstat::rb(&self.list, &[barrier]) };
}

/// The state the list's indirect scratch buffer `scratch` is in at this
/// point of the recording: indirect arguments if a clamp in this
/// recording left it so ([`HostList::indirect_readable`]), otherwise
/// common: the state a buffer is made in, and the one a recording
/// leaves it in when it closes or replaces it ([`HostList::indirect_common`]).
pub(crate) fn indirect_state(&self, scratch: &ID3D12Resource) -> D3D12_RESOURCE_STATES {
    if self.deferred().indirect_readable == scratch.as_raw() as usize {
        D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
    } else {
        D3D12_RESOURCE_STATE_COMMON
    }
}

/// A clamp recorded in this list left `scratch` readable as indirect
/// arguments. It stays so for every execution that reads it, until the
/// next clamp moves it back to unordered access.
pub(crate) fn indirect_readable(&self, scratch: &ID3D12Resource) {
    self.deferred().indirect_readable = scratch.as_raw() as usize;
}

/// Keeps `object` until the list is reset, after its last execution:
/// what it gives back when dropped is used again only then (the scratch
/// memory of `crate::hwrt`'s structure builds).
pub(crate) fn hold(&self, object: Box<dyn Send>) {
    self.deferred().held.push(object);
}

/// Keeps `object` alive until the list is reset.
pub(crate) fn keep(&self, object: &impl Interface) {
    if let Ok(object) = object.cast::<windows::core::IUnknown>() {
        self.deferred().kept.push(object);
    }
}

#[allow(dead_code)] // DLSS-only path
pub(crate) fn keep_fg_snapshot(&self, snapshot: std::sync::Arc<crate::streamline::FgSnapshot>) {
    self.deferred().fg_snapshots.push(snapshot);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_dlss_capture(&self, pair: crate::capture::dlss::Pair) {
    self.deferred().dlss_capture.push(pair);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_material_probe(&self, probe: crate::capture::material::Probe) {
    self.deferred().material_probes.push(probe);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn gbuffer_captures(&self) -> usize {
    self.deferred().gbuffer_capture.len()
}

#[cfg(feature = "diagnostics")]
pub(crate) fn matches_gbuffer_start(&self, burst: usize, serials: [u64; 2]) -> bool {
    self.deferred().gbuffer_capture.first().is_some_and(|sample| sample.same_group(burst, serials))
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_gbuffer_capture(&self, sample: crate::capture::dlss::GBufferSample) {
    self.deferred().gbuffer_capture.push(sample);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn has_gbuffer_depth(&self) -> bool {
    self.deferred().gbuffer_depth.is_some()
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_gbuffer_depth(&self, sample: crate::capture::dlss::DepthSample) {
    self.deferred().gbuffer_depth = Some(sample);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn first_gbuffer_pre_resolve(&self) -> bool {
    !std::mem::replace(&mut self.deferred().gbuffer_pre_resolve_attempted, true)
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_gbuffer_pre_resolve(&self, sample: crate::capture::dlss::PreResolveSample) {
    self.deferred().gbuffer_pre_resolve = Some(sample);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn keep_gbuffer_cbv(
    &self,
    sample: crate::capture::dlss::CbvSample,
    third_draw: Option<Box<crate::capture::dlss::ThirdDrawSample>>,
) {
    let mut deferred = self.deferred();
    if let Some(third_draw) = third_draw.and_then(|draw| draw.confirmed(&sample)) {
        deferred.gbuffer_third_draw = Some(third_draw);
    }
    deferred.gbuffer_cbv.push(sample);
}

/// Counts only the immediate native ExecuteIndirect calls of the
/// selected pipeline, across this recording of the list.
#[cfg(feature = "diagnostics")]
pub(crate) fn note_gbuffer_native_mesh(&self) -> Option<crate::capture::dlss::ThirdDrawPrefix> {
    use crate::capture::dlss;

    let ordinal = dlss::native_draw_ordinal()?;
    let mut deferred = self.deferred();
    deferred.gbuffer_native_mesh_calls = deferred.gbuffer_native_mesh_calls.saturating_add(1);
    if deferred.gbuffer_native_mesh_calls as usize != ordinal || deferred.gbuffer_early_alias {
        return None;
    }
    let prefix = dlss::third_draw_prefix(&deferred.gbuffer_cbv, ordinal)?;
    if deferred.copies.iter().any(|step| matches!(step, Step::Placed(_))) {
        return None;
    }
    Some(prefix)
}

/// An explicit aliasing barrier can invalidate assumptions made from the
/// ordinary texture state table.
#[cfg(feature = "diagnostics")]
pub(crate) fn note_early_rt_alias(&self) {
    use crate::capture::dlss;
    if dlss::early_rt1_enabled() || dlss::third_draw_enabled() {
        self.deferred().gbuffer_early_alias = true;
    }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn early_rt1_at_close(
    &self,
) -> Option<(crate::capture::dlss::EarlyRt1Mark, std::sync::Arc<crate::resource::HostTexture>)> {
    let mark = {
        let deferred = self.deferred();
        let mark = crate::capture::dlss::early_rt1_mark(&deferred.gbuffer_cbv)?;
        if deferred.gbuffer_early_alias || deferred.gbuffer_pre_resolve.is_some()
            || deferred.copies.iter().any(|step| matches!(step, Step::Placed(_)))
        {
            return None;
        }
        mark
    };
    let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
    let (_, _, texture) = states.values().find(|(_, state, texture)| {
        texture.serial == mark.rt1_serial && *state == D3D12_RESOURCE_STATE_RENDER_TARGET.0 as u32
    })?;
    Some((mark, texture.clone()))
}

/// Runs `work` when the list is submitted, in order with its copies.
/// `work` may write title memory (refreshes after it copy again).
pub(crate) fn defer(&self, work: impl Fn() + Send + 'static) {
    let mut deferred = self.deferred();
    deferred.copies.push(Step::Run(Box::new(work)));
    deferred.title_written();
    drop(deferred);
    self.changed_something();
}

/// As [`HostList::defer`], for work that writes only host memory.
pub(crate) fn defer_host(&self, work: impl Fn() + Send + 'static) {
    self.deferred().copies.push(Step::Host(Box::new(work), (0, 0)));
}

/// As [`HostList::defer_host`], for work that reads `len` bytes of title
/// memory at `from`.
pub(crate) fn defer_host_read(&self, from: usize, len: usize, work: impl Fn() + Send + 'static) {
    self.deferred().copies.push(Step::Host(Box::new(work), (from, from + len)));
}

/// Brings a texture's staging buffer up to date when the list is
/// submitted, keeping it alive until the list is reset.
pub(crate) fn defer_texture(&self, staging: std::sync::Arc<crate::texture::Staging>) {
    self.deferred().copies.push(Step::Texture(staging));
}

/// Runs the list's submission-time steps; refreshes go into `batch`
/// (the title's big buffers, a 174 MB one among them, are read by most
/// lists of a submission, through many ranges). Copies and fills that
/// `taken` names (by their place) are left out: they are done on the
/// card ([`card_steps`]). `n`: the list's place in the submission.
pub(in crate::host) fn run_deferred(&self, batch: &mut Batch, air: &[(usize, usize)], n: usize, taken: impl Fn(usize) -> bool) {
    #[cfg(feature = "diagnostics")]
    use crate::copystat::{C, add};
    // The time and the bytes of the copies and fills, some 13,000 a
    // frame between 20,000 refreshes: summed here and added once.
    let (mut us, mut bytes) = (std::time::Duration::ZERO, 0u64);
    let mut cpu_constants = 0;
    #[cfg(feature = "diagnostics")]
    let (mut copies, mut refreshes, mut refreshed) = (0u64, 0u64, 0u64);
    for (i, step) in self.deferred().copies.iter().enumerate() {
        if let &Step::Copy(dst, src, len) = step {
            if taken(i) {
                batch.flush_copy();
                continue;
            }
            #[cfg(feature = "diagnostics")]
            {
                copies += 1;
            }
            if join_copies() && batch.join_copy((dst, src, len)) {
                bytes += len as u64;
                continue;
            }
            batch.flush_copy();
            batch.fill();
            batch.title_written();
            batch.copy = Some((dst, src, len));
            if !join_copies() {
                batch.flush_copy();
            }
            bytes += len as u64;
            continue;
        }
        batch.flush_copy();
        if matches!(step, Step::Fill(..)) && taken(i) {
            continue;
        }
        let (started, copied) = match step {
            &Step::Copy(_, _, _) => unreachable!(),
            &Step::Fill(dst, src, len, ref to) => {
                cpu_constants += u64::from(matches!(to, Some(card_steps::FillTo::Slot(..))));
                #[cfg(feature = "diagnostics")]
                {
                    copies += 1;
                }
                crate::port::filled(src, len);
                if let Some(f) = batch.forwards.iter().find(|f| f.fill == (n, i))
                    && let Some(from) = batch.kept.iter().find(|k| k.0 == f.copy).and_then(|k| k.1.get(f.at..f.at + len))
                {
                    let started = std::time::Instant::now();
                    // (A kept copy too short for the fill, as an earlier
                    // submission's could be, is not taken: the fill reads
                    // title memory below.)
                    // SAFETY: the fill's upload memory, `len` bytes.
                    unsafe { std::ptr::copy_nonoverlapping(from.as_ptr(), dst as *mut u8, len) };
                    place::STATS[4].fetch_add(1, Ordering::Relaxed);
                    (started, len)
                } else if wide_fills() {
                    batch.fills.push((dst, src, len));
                    bytes += len as u64;
                    continue;
                } else {
                    let started = std::time::Instant::now();
                    copy_mapped(dst as *mut u8, src as *const u8, len, false);
                    (started, len)
                }
            }
            Step::Placed(p) => {
                let started = std::time::Instant::now();
                if crate::heap_marks::on() && crate::descriptor::in_shader_heap(p.dst, p.len) {
                    crate::heap_marks::prep_wrote();
                }
                let free = !touches(air, p.src, p.src + p.len) && !touches(air, p.dst, p.dst + p.len);
                batch.fill();
                if free {
                    batch.title_written();
                }
                let kept = batch.forwards.iter().any(|f| f.copy == (n, i));
                match p.prepare(free, kept) {
                    Some((bytes, true)) => {
                        if kept {
                            batch.kept.push(((n, i), bytes.clone()));
                        }
                        batch.placed.push((p.shadow.clone(), p.dst, bytes));
                    }
                    Some((bytes, false)) if kept => batch.kept.push(((n, i), bytes)),
                    _ => {}
                }
                (started, p.len)
            }
            Step::Refresh(shadow, address, len) => {
                #[cfg(feature = "diagnostics")]
                {
                    refreshes += 1;
                    refreshed += *len as u64;
                }
                batch.add(shadow, *address, *len);
                continue;
            }
            Step::Run(work) | Step::Host(work, _) => {
                batch.fill();
                #[cfg(feature = "diagnostics")]
                let run_started = std::time::Instant::now();
                if matches!(step, Step::Run(_)) {
                    batch.title_written();
                    // (It may write anywhere, a heap's records too.)
                    if crate::heap_marks::on() {
                        crate::heap_marks::prep_wrote();
                    }
                }
                let _step = crate::timeline::span("a step of ours");
                work();
                // It wrote title memory, where is not known here: the
                // submission's one asking ends, later refreshes ask anew.
                if matches!(step, Step::Run(_)) {
                    crate::watch::ask_once_end();
                }
                #[cfg(feature = "diagnostics")]
                {
                    add(C::Runs, 1);
                    add(C::RunUs, run_started.elapsed().as_micros() as u64);
                }
                continue;
            }
            Step::GpuWrite(shadow, address, len) => {
                // The shaders start from the title's data: this copy's
                // pending refresh first. The other copies' wait for
                // the next flush of all (flushing all of them at every
                // range a dispatch writes made thousands of write-watch
                // askings a frame).
                batch.flush_one(shadow);
                #[cfg(feature = "diagnostics")]
                add(C::GpuWrites, 1);
                if batch.note_gpu_write(shadow, *address, *len) {
                    #[cfg(feature = "diagnostics")]
                    let snapshot = std::time::Instant::now();
                    shadow.writing(*address, *len);
                    #[cfg(feature = "diagnostics")]
                    add(C::SnapshotUs, snapshot.elapsed().as_micros() as u64);
                }
                continue;
            }
            Step::Texture(staging) => {
                if batch.texture_due(staging) {
                    batch.due.push(staging.clone());
                    if !wide_textures() {
                        batch.refresh_textures();
                    }
                }
                continue;
            }
            Step::Plane((_, len), fill) => {
                let started = std::time::Instant::now();
                fill();
                PREPARING[2].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
                PREPARING[3].fetch_add(*len as u64, Ordering::Relaxed);
                continue;
            }
        };
        us += started.elapsed();
        bytes += copied as u64;
    }
    PREPARING[0].fetch_add(us.as_micros() as u64, Ordering::Relaxed);
    card_steps::cpu_constants(cpu_constants);
    PREPARING[1].fetch_add(bytes, Ordering::Relaxed);
    crate::cores::log::note(crate::cores::log::COPIES, us.as_micros() as u64);
    SPLIT[7].fetch_add(us.as_nanos() as u64, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    {
        add(C::Copies, copies);
        add(C::CopyBytes, bytes);
        add(C::Refreshes, refreshes);
        add(C::RefreshBytes, refreshed);
    }
}
}
