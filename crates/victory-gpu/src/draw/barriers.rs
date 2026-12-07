use super::*;

impl State {
/// Whether anything that writes was recorded in `list` since our last
/// full wait, without counting one (`list::uav_fold`).
pub(crate) fn wrote_since_wait(&mut self, list: &HostList) -> bool {
    if list.first_use(Self::QUIET_USE) {
        self.quiet = false;
    }
    !self.quiet
}

/// A full wait of the title's was kept (`list::uav_fold`).
pub(crate) fn waited(&mut self) {
    self.quiet = true;
}

/// A buffer was copied to: what was clamped of it ahead is clamped anew.
pub(crate) fn copied(&mut self) {
    self.quiet = false;
    if crate::barstat::on() {
        self.bar.other_work();
    }
    self.window = None;
    self.batch = None;
}

/// The title waits for earlier work (a barrier or a pipeline sync).
pub(crate) fn synced(&mut self) {
    self.targets_synced = false;
    self.last_depth_state = 0;
    if self.batch.as_ref().is_some_and(|b| b.wrote && (batches() != 3 || b.anywhere)) {
        self.batch = None;
    }
}

/// A title synchronization invalidates the batch. Only a global host
/// UAV barrier also orders unknown producers of a mesh argument buffer.
pub(crate) fn title_barrier(&mut self, orders_buffers: bool) {
    self.synced();
    self.mesh_arguments_ordered |= orders_buffers;
}

pub(super) fn mesh_arguments_need_barrier(&mut self) -> bool {
    !std::mem::replace(&mut self.mesh_arguments_ordered, true)
}

/// Where the clamped record of `kind` at `arguments` (`len` bytes) of the copy `args`
/// is, from the open batch or a new one ([`batches`]): the scratch
/// buffer, the offset, the step between records there (a slot), and
/// whether the pass of a new batch was recorded for it. `None` if it
/// cannot be clamped in one.
pub(super) fn batched(
    &mut self,
    list: &HostList,
    args: &std::sync::Arc<crate::shadow::Shadow>,
    (arguments, len): (u64, u64),
    kind: u32,
) -> Option<(ID3D12Resource, u64, u32, bool)> {
    const SLOT: u32 = crate::indirect::batch::SLOT;
    const BATCH_USE: usize = usize::MAX - 0x78;
    const DISPATCH: u32 = 2;
    // Another host list, or this one after its reset ([`windows`]).
    if list.first_use(BATCH_USE) {
        self.batch = None;
    }
    // A draw after dispatches waits for them.
    if kind != DISPATCH {
        self.synced();
    }
    if batches() == 3 && self.batch.is_some() && list.batch_written(arguments, len) {
        self.batch = None;
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BatchArgsWritten, 1);
    }
    let (id, offset) = (args.id(), args.offset(arguments));
    if let Some(b) = &mut self.batch
        && let Some(at) = b.table.place(id, offset, kind)
    {
        return Some((b.scratch.clone(), at, SLOT, false));
    }
    self.batch = None;
    // What is held back runs before the new batch's pass.
    unsettle_indirect(list);
    let wait = self.wait_needed(list);
    let (mut table, scratch) = crate::indirect::open_batch(list, (id, &args.buffer), &argument_copies(args), wait)?;
    self.host_pipeline = 0;
    self.host_roots[1] = 0;
    let at = table.place(id, offset, kind)?;
    self.batch = Some(Batch { table, scratch: scratch.clone(), wrote: false, anywhere: false });
    if batches() == 3 {
        list.batch_opened();
    }
    Some((scratch, at, SLOT, true))
}

/// Indirect execution of a one-argument signature of `kind` (PC
/// numbering: 0 draw, 1 indexed draw, 2 dispatch, 10 mesh dispatch) with
/// records `stride` bytes apart at title address `arguments`, and the
/// record count at `count` if the title gives one: the GPU reads them
/// from the buffer's host copy, where earlier dispatches may have
/// written them. False if it cannot run on the host.
pub(crate) fn execute_indirect(
    &mut self,
    list: &HostList,
    (kind, stride, max): (u32, u32, u32),
    arguments: u64,
    count: Option<u64>,
) -> bool {
    #[cfg(feature = "diagnostics")]
    let mut mark = crate::copystat::stage_mark();
    // Skip before the argument clamp can mutate the indirect buffer.
    #[cfg(feature = "diagnostics")]
    if crate::pipeline::is_skipped(self.pipeline as This) {
        crate::pipeline::note_drop(self.pipeline as This);
        return false;
    }
    if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
        return false;
    }
    const DRAW: u32 = 0;
    const INDEXED: u32 = 1;
    const DISPATCH: u32 = 2;
    const MESH: u32 = 10;
    #[cfg(feature = "diagnostics")]
    let why = |what: &str| crate::pipeline::note_why(format!("indirect kind {kind}: {what}"));
    #[cfg(not(feature = "diagnostics"))]
    let why = |_: &str| {};
    let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
        #[cfg(feature = "diagnostics")]
        crate::pipeline::note_drop(self.pipeline as This);
        return false;
    };
    if kind == DISPATCH && self.sky_miss_left_out(list, p) {
        once!("reflections' miss program left out for opaque and transparent surfaces (VICTORY_RAYMISS_KEEP=1 runs it)");
        return false;
    }
    // Indirect rectangles (the title's tiled lighting, 256
    // indirect draws a frame, makes their corners from the vertex
    // number) are completed by the pipeline's geometry stage: the
    // arguments stay the title's, three vertices a rectangle. They
    // cannot be expanded on the CPU, which does not know their count.
    // shortcut: in a pipeline without that stage, a rectangle with no
    // per-vertex inputs is drawn as its first triangle (three vertices,
    // half of it), and one with vertex buffers is not drawn.
    let made_rects = !p.rects
        && kind == DRAW
        && self.topology == RECTANGLES
        && !p.inputs.iter().any(|e| !e.per_instance);
    if made_rects {
        once!("indirect rectangles without vertex inputs drawn as their first triangle");
    }
    let matches_kind = match kind {
        DRAW | INDEXED => {
            (self.topology != RECTANGLES || made_rects || p.rects) && !p.compute && !p.mesh
        }
        MESH => !p.compute && p.mesh,
        DISPATCH => p.compute,
        _ => false,
    };
    if !matches_kind {
        why(&format!(
            "pipeline mismatch (compute {}, mesh {}, topology {})",
            p.compute, p.mesh, self.topology
        ));
        return false;
    }
    // The copies and clamp passes below are recorded past no mesh
    // pipeline (`crate::mesh_rest`; an execution's own one is bound
    // again by its bind).
    list.leave_mesh();
    let len = u64::from(stride) * u64::from(max.max(1));
    let Some(args) = crate::shadow::find_any(arguments, len) else {
        why("arguments outside title buffers");
        return false;
    };
    let counter = match count {
        Some(at) => match crate::shadow::find_any(at, 4) {
            Some(s) => Some((s, at)),
            None => {
                why("count outside title buffers");
                return false;
            }
        },
        None => None,
    };
    #[cfg(feature = "diagnostics")]
    crate::copystat::stage("ei.lookup", &mut mark);
    let Some(signature) = matches!(kind, DRAW | INDEXED | DISPATCH | MESH)
        .then(|| host_signature(kind, stride))
        .flatten()
    else {
        why("no host signature");
        return false;
    };
    if kind == MESH && (mesh_test() == 1 || !mesh_kept(self.pipeline)) {
        why("mesh draws are switched off (VICTORY_MESH_TEST=skip)");
        return false;
    }
    if kind == MESH && max == 1 && counter.is_none() && len >= 12
        && args.offset(arguments).is_multiple_of(4)
        && let Some((roots, _)) = &p.launch
    {
        // The record is consumed now. Issue any earlier coalesced draw
        // before changing bindings or recording this one.
        unsettle_indirect(list);
        // A draw after a dispatch also ends that dispatch's cached
        // argument batch, just as the ordinary batched draw does.
        self.synced();
        self.window = None;
        args.refresh(list, arguments, len);
        if !self.prepare_for(list, false, true) {
            why("prepare failed");
            return false;
        }
        list.keep(&args.buffer);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| self.op_text(format!("indirect mesh launched at {arguments:#x}"), false));
        self.mesh_scissor(list, true);
        if self.mesh_arguments_need_barrier() {
            // SAFETY: this open graphics list has flushed held work;
            // the barrier orders all earlier shader writes to arguments.
            unsafe { list.list.ResourceBarrier(&[crate::indirect::uav_barrier()]) };
        }
        let ran = crate::launch::record(list, *roots, crate::launch::Launch::Record(args.gpu(arguments)));
        self.mesh_scissor(list, false);
        if ran {
            #[cfg(feature = "diagnostics")]
            list.ran_indirect(p.pso.as_raw() as usize, &p.name, kind, max, &self.user);
            self.drew(Some(p), Some(list));
            DRAWN.fetch_add(1, Ordering::Relaxed);
        } else {
            why("no mesh launch budget");
        }
        return ran;
    }
    // One record without a count: clamped in a batch (`batches`).
    let batch = if batches() > 0 && max == 1 && count.is_none() {
        args.refresh(list, arguments, len);
        self.batched(list, &args, (arguments, len), kind)
    } else {
        None
    };
    if batch.is_some() {
        self.window = None;
    }
    // A window of records clamped in one pass (`windows`): for single
    // records without a count buffer, drawn by shaders that store to no
    // buffer. Anything else ends the window: it uses the scratch buffer
    // or may write the arguments.
    const WINDOW_USE: usize = usize::MAX - 0x77;
    let offset = args.offset(arguments);
    let windowed = windows()
        && kind != DISPATCH
        && max == 1
        && count.is_none()
        && !p.stages.iter().any(|stage| stage.translated().stores);
    // Another host list (a new one after a cut, or this one after its
    // reset) has another scratch buffer, or this one's with old bytes.
    if !windowed || list.first_use(WINDOW_USE) {
        self.window = None;
    }
    let same = |w: &Window| w.copy == args.id() && w.kind == kind && w.stride == stride;
    let hit = self
        .window
        .as_ref()
        .filter(|w| same(w) && offset >= w.base)
        .filter(|w| (offset - w.base) % u64::from(w.step) == 0 && (offset - w.base) / u64::from(w.step) < u64::from(w.records))
        .map(|w| (w.scratch.clone(), offset - w.base, w.step, false));
    // The scratch buffer, the record's offset there, the step to the
    // next record there, and whether a clamp pass was recorded for it.
    let (bounded, at, step, clamped) = match batch.or(hit) {
        Some(hit) => hit,
        None => {
            // A record a short step after the last window's last one
            // (the same step as that window's, if it had one): the
            // title walks the buffer, so the ones that step apart
            // after it are clamped with it.
            let (step, records) = match &self.window {
                Some(w) if windowed && same(w) => {
                    let last = w.base + u64::from(w.records - 1) * u64::from(w.step);
                    let step = offset.saturating_sub(last);
                    let walks = step >= u64::from(stride)
                        && step <= 256
                        && step % 4 == 0
                        && (w.records == 1 || step == u64::from(w.step));
                    if walks {
                        let fit = (args.left(arguments) / step).min(WINDOW_MOST) as u32;
                        (step as u32, (if w.records == 1 { 16 } else { w.records * 2 }).min(fit).max(1))
                    } else {
                        (stride, max)
                    }
                }
                _ => (stride, max),
            };
            args.refresh(list, arguments, len.max(u64::from(step) * u64::from(records)));
            if let Some((s, at)) = &counter {
                s.refresh(list, *at, 4);
            }
            // Bounded first: the clamp binds a compute pipeline of its
            // own and copies clamped active records into a scratch
            // buffer at offset 0. What is held back runs before it.
            unsettle_indirect(list);
            let count_arg = counter.as_ref().map(|(s, at)| (&s.buffer, s.offset(*at)));
            // More than the record asked for: a window clamped ahead,
            // whose unfilled slots must not spend the list's budget.
            let wait = self.wait_needed(list);
            let bounded = if windowed && records > 1 {
                crate::indirect::bound_ahead(list, (&args.buffer, offset), (kind, step, records), wait)
            } else {
                crate::indirect::bound(list, (&args.buffer, offset), count_arg, (kind, step, records), wait)
            };
            let Some(bounded) = bounded else {
                self.window = None;
                self.quiet = false;
                why("not bounded (no clamp, or arguments not 4-byte aligned)");
                return false;
            };
            self.host_pipeline = 0;
            self.host_roots[1] = 0;
            self.window = windowed.then(|| Window {
                copy: args.id(),
                kind,
                stride,
                step,
                base: offset,
                records,
                scratch: bounded.clone(),
            });
            (bounded, 0, step, true)
        }
    };
    // Joined to the run before it, or weighed for the frame line
    // (`crate::indirect::merge`).
    use crate::indirect::merge;
    let call = merge::Call {
        calls: list.title_calls(),
        rebinds: self.rebinds(),
        kind,
        pipeline: p.pso.as_raw() as usize,
        single: max == 1 && count.is_none(),
        alone: crate::pipeline::is_builder(self.pipeline as This) || kind == MESH && mesh_test() == 2,
        clamped,
        epoch: list.epoch(),
        buffer: bounded.as_raw() as usize,
        at,
        step,
    };
    let joining = merge::on();
    let verdict;
    let joined = {
        let mut run = list.indirect_run();
        verdict = merge::verdict(run.as_ref().map(|(r, _)| r), &call);
        // One record more for the execution held back, recorded with a
        // signature of the run's step; this one's binding would be the
        // same as the run's.
        let joined = verdict == merge::Verdict::Joins
            && joining
            && match run.as_mut() {
                Some((r, Some(held))) => match host_signature(kind, r.step) {
                    Some(signature) => {
                        if held.signature.as_raw() != signature.as_raw() {
                            held.signature = ID3D12CommandSignature::clone(signature);
                        }
                        r.join(&call, call.epoch);
                        true
                    }
                    None => false,
                },
                _ => false,
            };
        if !joined {
            // What is held back runs before this binding; a binding
            // that fails halfway leaves the list as no run's.
            list.record_held(&mut run);
            if let Some((r, _)) = run.as_mut() {
                r.settled = false;
            }
        }
        joined
    };
    merge::count(verdict, joined);
    #[cfg(feature = "diagnostics")]
    crate::copystat::stage("ei.window_bound", &mut mark);
    #[cfg(feature = "diagnostics")]
    let (mut native_mesh_indirect, mut third_draw) = (false, None);
    if !joined {
        let ran = match kind {
            DRAW | INDEXED => self.prepare(list, kind == INDEXED),
            MESH => self.prepare_for(list, false, true),
            DISPATCH => {
                let bound = self.bind(list, p, true);
                if bound {
                    note_defrag(p, None);
                }
                bound
            }
            _ => false,
        };
        if !ran {
            why("prepare failed");
            return false;
        }
        if kind == MESH && let Some((_, plain)) = &p.launch {
            // A counted or multi-record call uses the normal mesh PSO.
            // Both PSOs share the root signature already bound above.
            unsafe { list.list.SetPipelineState(plain) };
            self.host_pipeline = plain.as_raw() as usize;
            list.keep(plain);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("ei.prepare_bind", &mut mark);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| {
            self.op_text(format!("indirect kind {kind} max {max} at {arguments:#x}"), kind == DISPATCH)
        });
        let epoch = list.epoch();
        if joining && call.single && !call.alone {
            // Held back for the next ones to join.
            *list.indirect_run() = Some((
                merge::Run::of(&call, epoch),
                Some(merge::Held {
                    signature: ID3D12CommandSignature::clone(signature),
                    buffer: bounded.clone(),
                }),
            ));
            list.hold_indirect();
        } else {
            if kind == MESH {
                self.mesh_scissor(list, true);
            }
            let counter = counter.as_ref().map(|(s, address)| (&s.buffer, s.offset(*address)));
            #[cfg(feature = "diagnostics")]
            let probe = {
                use crate::capture::dlss;
                if kind == MESH && dlss::third_draw_enabled() && dlss::cbv_mesh_pipeline(p) {
                    list.note_gbuffer_native_mesh().and_then(|prefix| {
                        let (targets, views) = self.early_rtv_bindings()?;
                        if crate::resource::is_aliased(*self.targets.first()? as This)
                            || views[0].is_some_and(|view| !Self::rtv_uses_subresource_zero(view))
                        {
                            return None;
                        }
                        // SAFETY: both objects are live D3D12 buffers used by the call below.
                        let gpu_va = unsafe { bounded.GetGPUVirtualAddress() }.checked_add(at)?;
                        let counter_va = match counter {
                            Some((buffer, offset)) => {
                                Some((unsafe { buffer.GetGPUVirtualAddress() }.checked_add(offset)?, offset))
                            }
                            None => None,
                        };
                        let args = dlss::ThirdDrawArguments {
                            max_count: max, stride, scratch_step: step, offset: at, gpu_va, counter: counter_va,
                            guest: arguments, guest_count: count, clamped,
                            view_heap_id: self.host_view_heap_id,
                        };
                        dlss::copy_before_third_draw(list, prefix, targets, views.map(|v| v.map(|d| d.Format.0)), args)
                    })
                } else {
                    None
                }
            };
            #[cfg(feature = "diagnostics")]
            let depth_always = probe.as_ref().filter(|sample| sample.is_third())
                .and(p.early_skin_depth_always.as_ref()).and_then(|variant| {
                // This call can use the plain PSO of a launch pipeline.
                // A different bound PSO (such as a masked one) is not eligible.
                let original = p.launch.as_ref().map_or(&p.pso, |(_, plain)| plain);
                (self.host_pipeline == original.as_raw() as usize).then_some((original, variant))
            });
            #[cfg(feature = "diagnostics")]
            if let Some((_, variant)) = depth_always {
                list.keep(variant);
                // SAFETY: this open list already has the variant's root signature bound.
                unsafe { list.list.SetPipelineState(variant) };
            }
            // SAFETY: an open list with everything set; the scratch buffer and
            // host copies are kept alive by the list, and the signature is cached.
            unsafe {
                list.list.ExecuteIndirect(
                    signature,
                    max,
                    &bounded,
                    at,
                    counter.map(|(buffer, _)| buffer),
                    counter.map_or(0, |(_, offset)| offset),
                )
            };
            #[cfg(feature = "diagnostics")]
            {
                if let Some((original, _)) = depth_always {
                    // SAFETY: the original PSO remains live. Restore it before
                    // recording anything else, so State's tracking stays valid.
                    unsafe { list.list.SetPipelineState(original) };
                }
                native_mesh_indirect = kind == MESH;
                third_draw = probe.and_then(|probe| {
                    let batch_scratch = self.batch.as_ref().is_some_and(|batch| batch.scratch.as_raw() == bounded.as_raw());
                    probe.copy_after(list, depth_always.is_some(), &bounded, batch_scratch)
                });
            }
            if kind == MESH {
                self.mesh_scissor(list, false);
            }
            let mut run = list.indirect_run();
            match run.as_mut() {
                Some((r, _)) if verdict == merge::Verdict::Joins => r.join(&call, epoch),
                _ => *run = Some((merge::Run::of(&call, epoch), None)),
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    list.ran_indirect(p.pso.as_raw() as usize, &p.name, kind, max, &self.user);
    if kind == DISPATCH {
        if crate::barstat::on() {
            let access = self.barstat_access(p, true).map(|mut a| {
                a.range(arguments, u64::from(stride) * u64::from(max.max(1)), false);
                if let Some(c) = count {
                    a.range(c, 4, false);
                }
                a
            });
            self.bar.dispatch(access, true);
        }
        self.buffers_written();
    } else {
        #[cfg(feature = "diagnostics")]
        self.note_gbuffer_draw(Some(p), Some(list), native_mesh_indirect, third_draw);
        self.draw_bookkeeping(Some(p));
    }
    // The stand-in for reflections after the program that gives rays
    // that found nothing the sky (`crate::ambient`, `Role::Miss`): the
    // execution held back is recorded first. (Not after one joined to
    // the run before: the tables noted are another program's.)
    if kind == DISPATCH
        && !joined
        && let Some(role @ crate::ambient::Role::Miss) = p.stages.first().and_then(|s| s.shader.ambient)
        && crate::ambient::on(role)
    {
        unsettle_indirect(list);
        if self.ambient(list, p, role) {
            self.host_pipeline = 0;
            self.host_roots[1] = 0;
        }
    }
    self.finish_depth_writes(list);
    // The scratch buffer stays readable as arguments: the next draw of
    // the window reads it with no barrier, and the next clamp moves it
    // back (`crate::indirect`).
    if kind == DISPATCH {
        DISPATCHED.fetch_add(1, Ordering::Relaxed);
        p.trace_recorded();
    } else {
        DRAWN.fetch_add(1, Ordering::Relaxed);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::stage("ei.after", &mut mark);
    true
}
}
