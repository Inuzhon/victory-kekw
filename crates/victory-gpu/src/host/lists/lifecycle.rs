use super::super::*;

impl HostList {
/// The list as `ID3D12GraphicsCommandList7`, asked when it was made: the
/// enhanced barriers of `VICTORY_NARROW_BARRIERS` and of the placed copies
/// would otherwise ask the host for the interface on every call.
pub(crate) fn list7(&self) -> Option<&ID3D12GraphicsCommandList7> {
    self.list7.as_ref()
}

/// The timestamp heap and its read-back buffer (diagnostics, timing on).
#[cfg(feature = "diagnostics")]
pub(in crate::host) fn stamps(&self) -> Option<&(ID3D12QueryHeap, ID3D12Resource)> {
    if !timing() && !gpu_times() {
        return None;
    }
    self.stamps
        .get_or_init(|| {
            let device = &host()?.device;
            let mut heap: Option<ID3D12QueryHeap> = None;
            let mut back: Option<ID3D12Resource> = None;
            let readback = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: u64::from(STAMPS) * 8,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            // SAFETY: plain object creation.
            unsafe {
                device
                    .CreateQueryHeap(
                        &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: STAMPS, NodeMask: 0 },
                        &mut heap,
                    )
                    .ok()?;
                device
                    .CreateCommittedResource(
                        &readback,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut back,
                    )
                    .ok()?;
            }
            Some((heap?, back?))
        })
        .as_ref()
}

/// The noted commands that took longest on the GPU, longest first, as
/// (milliseconds, text) (diagnostics, timing on, after the list ran).
#[cfg(feature = "diagnostics")]
pub(in crate::host) fn slowest(&self, frequency: u64, n: usize) -> Vec<(f64, String)> {
    let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
    let (Some((_, back)), count) = (self.stamps(), notes.len().min(STAMPS as usize - 1)) else {
        return Vec::new();
    };
    let mut data = std::ptr::null_mut();
    let range = D3D12_RANGE { Begin: 0, End: (count + 1) * 8 };
    // SAFETY: a read-back buffer the finished list resolved into.
    let stamps: Vec<u64> = unsafe {
        if back.Map(0, Some(&range), Some(&mut data)).is_err() {
            return Vec::new();
        }
        let s = std::slice::from_raw_parts(data.cast::<u64>(), count + 1).to_vec();
        back.Unmap(0, None);
        s
    };
    let mut times: Vec<(f64, String)> = (0..count)
        .map(|i| {
            let ticks = stamps[i + 1].saturating_sub(stamps[i]);
            (ticks as f64 * 1e3 / frequency.max(1) as f64, notes[i].0.chars().take(300).collect())
        })
        .collect();
    times.sort_by(|a, b| b.0.total_cmp(&a.0));
    times.truncate(n);
    times
}

/// Every noted command's time on the card to the sums by pipeline, once
/// the list's last submission ran (`VICTORY_GPU_TIMES`). Of a list sent
/// twice since its reset only the last run counts, and a list closed
/// and never sent counts nothing: its first and last stamps are zeroed
/// once read.
#[cfg(feature = "diagnostics")]
pub(in crate::host) fn times_taken(&self) {
    let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
    let count = notes.len().min(STAMPS as usize - 1);
    let (Some((_, back)), Some(host), 1..) = (self.stamps(), host(), count) else {
        return;
    };
    let mut data = std::ptr::null_mut();
    let range = D3D12_RANGE { Begin: 0, End: (count + 1) * 8 };
    // SAFETY: a read-back buffer the finished list resolved into; the
    // card writes it again only after the next close.
    let stamps: Vec<u64> = unsafe {
        if back.Map(0, Some(&range), Some(&mut data)).is_err() {
            return;
        }
        let mapped = std::slice::from_raw_parts_mut(data.cast::<u64>(), count + 1);
        let stamps = mapped.to_vec();
        (mapped[0], mapped[count]) = (0, 0);
        back.Unmap(0, Some(&range));
        stamps
    };
    if stamps[0] == 0 || stamps[count] == 0 {
        return;
    }
    // SAFETY: a plain query.
    let frequency = unsafe { host.queue.GetTimestampFrequency() }.unwrap_or(1).max(1);
    for (i, (op, _)) in notes.iter().take(count).enumerate() {
        let ticks = stamps[i + 1].saturating_sub(stamps[i]);
        crate::copystat::command_took(op, ticks as f64 * 1e3 / frequency as f64);
    }
}

pub(crate) fn close(&self) {
    let _closing = crate::timeline::span("closing a host list");
    self.left_open[0].store(0, Ordering::Release);
    self.flush_indirect();
    self.leave_mesh();
    #[cfg(feature = "diagnostics")]
    crate::capture::dlss::copy_early_rt1_at_close(self);
    if crate::query::enabled() {
        self.queries.lock().unwrap_or_else(|e| e.into_inner()).close(&self.list);
    }
    self.twins_to_depth(false);
    self.textures_back();
    let scratch = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some((scratch, _)) = scratch {
        if close_lean() >= 2 {
            self.deferred().indirect_readable = 0;
        } else {
            self.indirect_common(&scratch);
        }
    }
    self.batches_common();
    self.between_common();
    self.card_budget_out();
    if !coming_at_submit() {
        self.take_coming();
    }
    crate::cardmeter::end(&self.list, crate::cardmeter::Span::from_raw(self.pipeline_meter.swap(u32::MAX, Ordering::Relaxed)));
    crate::cardmeter::end_named(
        &self.list,
        crate::cardmeter::Span::from_raw(self.meter.swap(u32::MAX, Ordering::Relaxed)),
        &self.pipelines.lock().unwrap_or_else(|e| e.into_inner()),
    );
    #[cfg(feature = "diagnostics")]
    if let Some((heap, back)) = self.stamps() {
        let count = (self.notes.lock().unwrap_or_else(|e| e.into_inner()).len() as u32).min(STAMPS - 1);
        // SAFETY: an open list, our heap and read-back buffer.
        unsafe {
            self.list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, count);
            self.list.ResolveQueryData(heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, count + 1, back, 0);
        }
    }
    // SAFETY: our list.
    if let Err(e) = unsafe { self.list.Close() } {
        fail(format_args!(
            "a host command list did not close ({e}): a command recorded into it was invalid"
        ));
    }
}

/// `work` finds, on a thread of ours, refreshes that belong at this
/// place among the list's steps; they are there when the list is closed.
pub(crate) fn refreshes_coming(&self, work: impl FnOnce() -> Vec<aside::Refresh> + Send + 'static) {
    self.take_coming();
    let at = self.deferred().copies.len();
    let coming = aside::begin(work);
    *self.coming.lock().unwrap_or_else(|e| e.into_inner()) = Some((at, coming));
}

/// The refreshes that were still to come are put among the steps: at the
/// list's close, or when it is submitted with `VICTORY_COMING_AT_SUBMIT=1`.
pub(in crate::host) fn take_coming(&self) {
    let Some((at, coming)) = self.coming.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    let found = coming.wait();
    let mut deferred = self.deferred();
    let at = at.min(deferred.copies.len());
    deferred
        .copies
        .splice(at..at, found.into_iter().map(|(shadow, from, to)| Step::Refresh(shadow, from as usize, (to - from) as usize)));
}

/// A new host list for one of the title's lists (`crate::list::detach`),
/// open and empty as it was made or reset: left so, for the title's next
/// call on its list, a reset, which then has nothing to undo
/// ([`fresh_open`]); or closed now, as before.
///
/// Each of the title's lists got a new host list at every submission,
/// closed at once on the submitting thread (an empty list's close, some
/// 5 us in the driver, 200 a frame) and reset again by the title's reset
/// (allocator and list) after the reset that made it ready for reuse.
pub(crate) fn leave_open(&self) {
    if !fresh_open() {
        self.close();
        return;
    }
    // (The marks first: a reset that sees the list left open sees them.)
    self.left_open[1].store(self.epoch() + 1, Ordering::Relaxed);
    self.left_open[0].store(self.title_calls() + 1, Ordering::Release);
    FRESH_OPEN[0].fetch_add(1, Ordering::Relaxed);
}

/// A host list taken from one of the title's lists to run
/// (`crate::list::detach`): closed first if it was left open
/// ([`HostList::leave_open`]), as it is when the title submits its list
/// again without a reset.
pub(crate) fn close_if_left_open(&self) {
    if self.left_open[0].load(Ordering::Acquire) != 0 {
        FRESH_OPEN[2].fetch_add(1, Ordering::Relaxed);
        self.close();
    }
}

/// Whether the list is as [`HostList::leave_open`] left it: nothing was
/// recorded into it since, as far as its title calls and its epoch say.
/// It is no longer marked so; one left open that something was recorded
/// into is closed here, for the reset that follows.
pub(in crate::host) fn still_left_open(&self) -> bool {
    let calls = self.left_open[0].swap(0, Ordering::AcqRel);
    let epoch = self.left_open[1].swap(0, Ordering::Relaxed);
    if calls == 0 {
        return false;
    }
    if calls == self.title_calls() + 1 && epoch == self.epoch() + 1 {
        return true;
    }
    FRESH_OPEN[2].fetch_add(1, Ordering::Relaxed);
    // SAFETY: our list, open; what went into it goes with the reset.
    let _ = unsafe { self.list.Close() };
    false
}

/// Its submission has landed: the card read its scratch chunks for the last time, so
/// the next lists may take them now ([`spare_what_fits`]) rather than at its reset,
/// after the bury lag (16 or 64 submissions, [`bury_lag`]; a list held its chunks all
/// that time, 130 MB for 42 landed lists in the memory bench at only 8 lists a frame).
/// Only with shared chunks ([`scratch_pool`]); `VICTORY_SCRATCH_AT_LANDING=0`: at the
/// reset, as before.
pub(crate) fn release_scratch(&self) {
    if !scratch_pool() || !scratch_at_landing() {
        return;
    }
    let mut scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
    (scratch.current, scratch.used) = (0, 0);
    let chunks = std::mem::take(&mut scratch.chunks);
    scratch.chunks = spare_what_fits(chunks);
}

/// Its prelude to [`PRELUDES`] (or gone, past [`PRELUDES_KEPT`]). Only
/// after the list's last submission finished.
pub(crate) fn give_prelude(&self) {
    if !prelude_pool() {
        return;
    }
    let Some(prelude) = self.prelude.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    let mut kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner());
    if kept.len() < PRELUDES_KEPT {
        kept.push(prelude);
    } else {
        drop(kept);
        drop(prelude);
        PRELUDES_ALIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Returns this list's read-back buffers straight to the pool. Call only
/// after every submission of the list has finished on the card (or if the
/// list was never submitted).
pub(crate) fn recycle_read_backs(&self) {
    let (backs, texture_backs) = {
        let mut deferred = self.deferred();
        (
            std::mem::take(&mut deferred.backs),
            std::mem::take(&mut deferred.texture_backs),
        )
    };
    for (buffer, _, _) in backs {
        buffer.recycle();
    }
    for back in texture_backs {
        back.recycle();
    }
}

/// Only after the list's last submission finished (every one is waited
/// for).
pub(crate) fn reset(&self) {
    // Before the epoch moves on below.
    let left_open = self.still_left_open();
    self.changed_something();
    self.holding.store(false, Ordering::Relaxed);
    self.has_placed.store(false, Ordering::Relaxed);
    self.mesh_bound.store(false, Ordering::Relaxed);
    *self.indirect_run.lock().unwrap_or_else(|e| e.into_inner()) = None;
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    let _resetting = crate::timeline::span("resetting a host list");
    self._alive.used();
    crate::streamline::discard_pending(self.take_upscale());
    self.hudless.store(0, Ordering::Relaxed);
    // A list closed and never submitted: the pass may still be writing
    // its descriptors.
    if let Some((_, coming)) = self.coming.lock().unwrap_or_else(|e| e.into_inner()).take() {
        coming.wait();
    }
    self.recycle_read_backs();
    self.deferred().clear();
    self.batch_args.lock().unwrap_or_else(|e| e.into_inner()).1 = 0;
    if crate::query::enabled() {
        *self.queries.lock().unwrap_or_else(|e| e.into_inner()) = crate::query::Recording::default();
    }
    self.states.lock().unwrap_or_else(|e| e.into_inner()).clear();
    self.twins.lock().unwrap_or_else(|e| e.into_inner()).clear();
    self.alias_tracker.lock().unwrap_or_else(|e| e.into_inner()).clear();
    self.has_prelude_uploads.store(false, Ordering::Relaxed);
    self.has_twins.store(false, Ordering::Relaxed);
    self.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clear();
    #[cfg(feature = "diagnostics")]
    self.indirects.lock().unwrap_or_else(|e| e.into_inner()).clear();
    #[cfg(feature = "diagnostics")]
    if gpu_times() && !timing() {
        self.times_taken();
    }
    #[cfg(feature = "diagnostics")]
    self.notes.lock().unwrap_or_else(|e| e.into_inner()).clear();
    for scratch in [&self.scratch, &self.shared_scratch] {
        let (chunks, shared) = {
            let mut s = scratch.lock().unwrap_or_else(|e| e.into_inner());
            (s.current, s.used) = (0, 0);
            // Every submission of the list has run: nothing reads its
            // scratch memory any more, and the next list to ask takes it.
            let chunks = if scratch_pool() {
                std::mem::take(&mut s.chunks)
            } else {
                Vec::new()
            };
            (chunks, s.shared)
        };
        give_chunks_to(chunks, shared);
    }
    // Nor reads the scratch buffers of its batched clamps, which its
    // last recording left in the common state (`batches_common`): the
    // next list to batch takes them. A list kept its own for good, those
    // of its busiest recording: with some 1,500 lists alive that was
    // 12,719 buffers, 3.2 GB of the card by the system's count (256 KiB
    // each), in eight minutes of play on a 16 GB card (2026-11-27,
    // `VICTORY_INDIRECT_BATCH=1`), past its budget and 200 ms a frame on
    // the card from there. (Letting a list's own go after 128 recordings
    // without use still had the card 1.5 GB over its budget for a minute
    // where every list was busy in turn.)
    {
        let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
        args.1 = 0;
        let mut given = std::mem::take(&mut args.0);
        drop(args);
        let mut spares = BATCH_SPARES.lock().unwrap_or_else(|e| e.into_inner());
        let room = BATCH_SPARES_KEPT.saturating_sub(spares.len());
        let gone = given.split_off(room.min(given.len()));
        spares.append(&mut given);
        drop(spares);
        gone.into_iter().for_each(retire_resource);
    }
    // Nor runs its prelude: the next submission to need one takes it.
    self.give_prelude();
    // Open and empty since it was made or last reset: the allocator holds
    // nothing, the list nothing recorded (`HostList::leave_open`).
    if left_open {
        FRESH_OPEN[1].fetch_add(1, Ordering::Relaxed);
    } else {
        // (`VICTORY_ALLOCATOR_TRIM=1`: an old allocator is taken anew
        // here, where it holds nothing that runs; memory stack by
        // skornuta, skornuta/victory-memory-stack 57fb136, GPL-3.0.)
        let mut allocator = self.allocator.lock().unwrap_or_else(|e| e.into_inner());
        let (allocator, made) = &mut *allocator;
        let fresh = allocator_refresh(allocator, made, &ALLOCATOR_TRIMS[0]);
        // SAFETY: the list is not executing; a fresh allocator is new
        // and empty.
        if !fresh && let Err(e) = unsafe { allocator.Reset() } {
            fail(format_args!("{}", reset_error("allocator", &e)));
        }
        // SAFETY: the list is not executing and its allocator is ready.
        if let Err(e) = unsafe { self.list.Reset(&*allocator, None) } {
            fail(format_args!("{}", reset_error("list", &e)));
        }
    }
    // The list is open and empty. One left open was begun when it was reset
    // before (the commands of that reset are still in it); any other has
    // lost the timestamp it was begun with.
    if !left_open || self.meter.load(Ordering::Relaxed) == u32::MAX {
        self.meter
            .store(crate::cardmeter::begin(&self.list, crate::cardmeter::Kind::Lists).raw(), Ordering::Relaxed);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::ResetNs, started.elapsed().as_nanos() as u64);
}

/// Something changed in this list that bringing a draw's textures and
/// buffers up to date depends on: a texture's state, a twin, what was
/// refreshed.
pub(crate) fn changed_something(&self) {
    self.epoch.store(next_epoch(), Ordering::Relaxed);
}

/// See [`HostList::changed_something`].
pub(crate) fn epoch(&self) -> u64 {
    self.epoch.load(Ordering::Relaxed)
}

/// A title call that may record into the list (all but indirect
/// executions and calls that only change what the next draw or dispatch
/// binds, `crate::list`): the indirect execution held back, if one is,
/// is recorded first ([`crate::indirect::merge`]).
pub(crate) fn title_call(&self) {
    self.title_call_keeping_mesh();
    self.leave_mesh();
}

/// As [`HostList::title_call`], for a call that records no work of its
/// own past a bound mesh pipeline (a mesh dispatch, state that goes
/// straight onto the list): the mesh pipeline stays bound.
pub(crate) fn title_call_keeping_mesh(&self) {
    self.title_calls.fetch_add(1, Ordering::Relaxed);
    self.flush_indirect();
}

/// A mesh pipeline was just bound on the list.
pub(crate) fn mesh_bound(&self) {
    crate::mesh_rest::note_mesh_bind();
    if crate::mesh_rest::mode() != crate::mesh_rest::Mode::Off {
        self.mesh_bound.store(true, Ordering::Relaxed);
    }
}

/// If a mesh pipeline is bound, the rest pipeline in its place
/// ([`crate::mesh_rest`]): before anything else is recorded. An indirect
/// execution held back is recorded first, with the pipeline it was
/// bound with, and the list's run is no longer one the next execution
/// joins without binding again ([`crate::indirect::merge`]).
pub(crate) fn leave_mesh(&self) {
    if !self.mesh_bound.swap(false, Ordering::Relaxed) {
        return;
    }
    self.flush_indirect();
    if let Some((run, _)) = self.indirect_run().as_mut() {
        run.settled = false;
    }
    if crate::mesh_rest::record(&self.list) {
        self.rests.fetch_add(1, Ordering::Relaxed);
    }
}

/// The times the rest pipeline took a mesh pipeline's place in the list.
pub(crate) fn rests(&self) -> u64 {
    self.rests.load(Ordering::Relaxed)
}

/// The title calls recorded into the list so far.
pub(crate) fn title_calls(&self) -> u64 {
    self.title_calls.load(Ordering::Relaxed)
}

/// Records the indirect execution held back, if one is: before
/// anything else is recorded into the list.
pub(crate) fn flush_indirect(&self) {
    if self.holding.load(Ordering::Relaxed) {
        self.record_held(&mut self.indirect_run());
    }
}

/// As [`HostList::flush_indirect`], with the list's run in hand.
pub(crate) fn record_held(
    &self,
    run: &mut Option<(crate::indirect::merge::Run, Option<crate::indirect::merge::Held>)>,
) {
    if let Some((run, held)) = run.as_mut()
        && let Some(held) = held.take()
    {
        self.holding.store(false, Ordering::Relaxed);
        held.record(&self.list, run);
    }
}

/// The list's run of indirect executions ([`crate::indirect::merge`]).
pub(crate) fn indirect_run(
    &self,
) -> std::sync::MutexGuard<'_, Option<(crate::indirect::merge::Run, Option<crate::indirect::merge::Held>)>> {
    self.indirect_run.lock().unwrap_or_else(|e| e.into_inner())
}

/// The list's run holds its execution back from here on.
pub(crate) fn hold_indirect(&self) {
    self.holding.store(true, Ordering::Relaxed);
}

/// Whether any deferred steps or texture state transitions have been
/// recorded into this list since creation or its last [`HostList::reset`].
pub(crate) fn has_recorded_work(&self) -> bool {
    !self.deferred().copies.is_empty()
        || !self.states.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}
}
