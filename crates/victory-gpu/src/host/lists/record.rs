use super::super::*;

impl HostList {
/// Moves a title texture's host copy to `wanted` (a host state) in this
/// list: the host texture and the state it leaves, if that is a change.
/// The list's first use of a texture records nothing: its prelude brings
/// the texture there at submission.
pub(crate) fn transition(
    &self,
    resource: crate::object::This,
    wanted: u32,
) -> Option<(&'static ID3D12Resource, u32)> {
    let copy = crate::resource::host_copy(resource)?;
    // SAFETY: as in `crate::resource::host_resource`; the list's states
    // hold the copy from here on.
    let texture: &'static ID3D12Resource = unsafe { &*std::ptr::from_ref(&copy.texture) };
    let aliased = copy.aliased_rt.is_some().then(|| copy.clone());
    let wanted = legal_for(copy.flags(), wanted);
    let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
    let out = match states.entry(std::sync::Arc::as_ptr(&copy) as usize) {
        std::collections::hash_map::Entry::Vacant(v) => {
            v.insert((wanted, wanted, copy));
            self.changed_something();
            None
        }
        std::collections::hash_map::Entry::Occupied(mut o) => {
            let before = std::mem::replace(&mut o.get_mut().1, wanted);
            if before != wanted {
                self.changed_something();
            }
            (before != wanted).then_some((texture, before))
        }
    };
    drop(states);
    // Track physical-page ownership for aliased transient RTs so an
    // intra-list aliasing barrier is emitted only when a write takes over
    // pages previously touched by a different aliased resource in this list.
    if let Some(copy) = aliased
        && let Some(ref fp) = copy.aliased_rt
        && self
            .alias_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_touch(copy.serial, &copy, fp, wanted)
    {
        let barrier = crate::alias_rt::aliasing_barrier(texture);
        // SAFETY: open command list and live aliased reserved texture.
        unsafe { self.list.ResourceBarrier(&[barrier]) };
    }
    out
}

/// Moves host texture `copy` to `wanted` (a host state) in this list,
/// as [`HostList::transition`] does a title resource's host copy, and
/// records the barrier: for textures that are not a title resource's
/// host copy (colour twins) and for the copies between the two.
pub(in crate::host) fn settle(&self, copy: &std::sync::Arc<crate::resource::HostTexture>, wanted: u32) {
    let wanted = legal_for(copy.flags(), wanted);
    self.changed_something();
    let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
    let before = match states.entry(std::sync::Arc::as_ptr(copy) as usize) {
        std::collections::hash_map::Entry::Vacant(v) => {
            v.insert((wanted, wanted, copy.clone()));
            None
        }
        std::collections::hash_map::Entry::Occupied(mut o) => {
            let before = std::mem::replace(&mut o.get_mut().1, wanted);
            (before != wanted).then_some(before)
        }
    };
    drop(states);
    if let Some(before) = before {
        let barrier = transition(
            &copy.texture,
            D3D12_RESOURCE_STATES(before as i32),
            D3D12_RESOURCE_STATES(wanted as i32),
        );
        // SAFETY: an open list and a live texture.
        unsafe { crate::barstat::rb(&self.list, &[barrier]) };
    }
}

/// A use of title texture `resource` about to be recorded, if it is a
/// depth texture with a colour twin (false if it is not): of the twin
/// (`colour`: unordered access) or of the depth texture (depth target,
/// clear, shader read, copy, resolve), writing it or only reading. The
/// side used is first brought up to date: by a copy recorded here if
/// this list wrote the other side since, by the list's prelude if the
/// list uses the side as it finds it. The twin is left in the
/// unordered access state; the caller moves the depth texture to the
/// state its use needs, as for any texture. A twin still ahead when the
/// list closes is copied then (`twins_to_depth`).
/// shortcut: every depth target bound for a draw counts as written
/// (also when the draw only tests), and every unordered access view a
/// shader names as written; views a shader picks from the heap by a
/// computed index are not seen here at all.
pub(crate) fn twin_use(
    &self,
    resource: crate::object::This,
    colour: bool,
    write: bool,
) -> bool {
    const UNORDERED_ACCESS: u32 = 0x8;
    // Asked for every texture a draw reads: most have no twin. For non-UAV
    // depth draws, skip lazy twin allocation if no UAV has ever needed one.
    if !colour && !crate::resource::has_twin(resource) {
        return false;
    }
    let Some(twin) = crate::resource::twin(resource) else {
        return false;
    };
    let Some(depth) = crate::resource::host_copy(resource) else {
        return false;
    };
    let side = usize::from(colour);
    self.has_twins.store(true, Ordering::Relaxed);
    let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
    let u = twins
        .entry(std::sync::Arc::as_ptr(&twin) as usize)
        .or_insert_with(|| TwinUse {
            depth: depth.clone(),
            twin: twin.clone(),
            needs: [false; 2],
            behind: [None; 2],
            writing: false,
            late: false,
        });
    let was = (u.needs, u.behind, u.writing);
    let copy = match u.behind[side] {
        Some(behind) => behind,
        None => {
            u.needs[side] = true;
            false
        }
    };
    u.behind[side] = Some(false);
    match (write, colour) {
        // Shaders write the twin when the draw or dispatch runs: what
        // the same one reads of the depth texture is prepared before
        // (`twins_written`).
        (true, true) => u.writing = true,
        (true, false) => u.behind[1] = Some(true),
        (false, _) => {}
    }
    if was != (u.needs, u.behind, u.writing) || copy || colour {
        self.changed_something();
    }
    // shortcut: the depth plane's twin is not drawn into the plane
    // here: the pass sets a pipeline and a target of ours, which a list
    // still recording the title's commands cannot take. This use sees
    // the plane as it was; the pass runs when the list closes
    // (`twins_to_depth`). Counted.
    if copy && !colour && twin.plane.is_some() {
        u.late = true;
        crate::resource::PLANES[2].fetch_add(1, Ordering::Relaxed);
    }
    drop(twins);
    if copy {
        self.twin_copy(&depth, &twin, colour);
    } else if colour {
        self.settle(&twin.colour, UNORDERED_ACCESS);
    }
    // The depth plane's twin is written through unordered access too.
    if colour && let Some(plane) = &twin.plane {
        self.settle(plane, UNORDERED_ACCESS);
    }
    true
}

/// Updates the depth plane and returns its twin to unordered access.
pub(in crate::host) fn pass_plane(
    &self,
    depth: &std::sync::Arc<crate::resource::HostTexture>,
    twin: &crate::resource::Twin,
) {
    const UNORDERED_ACCESS: u32 = 0x8;
    const DEPTH_WRITE: u32 = 0x10;
    const PIXEL_SHADER_RESOURCE: u32 = 0x80;
    let Some(plane) = &twin.plane else { return };
    self.settle(depth, DEPTH_WRITE);
    self.settle(plane, PIXEL_SHADER_RESOURCE);
    record_plane_pass(&self.list, &depth.texture, &plane.texture, &twin.plane_views);
    self.settle(plane, UNORDERED_ACCESS);
}

/// Records the copy of a depth texture into its colour twin (`colour`)
/// or of the twin into the depth texture, with the moves to the copy
/// states. The twin is left in the unordered access state.
pub(in crate::host) fn twin_copy(
    &self,
    depth: &std::sync::Arc<crate::resource::HostTexture>,
    twin: &crate::resource::Twin,
    colour: bool,
) {
    const UNORDERED_ACCESS: u32 = 0x8;
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    let (from, to) = if colour {
        (depth, &twin.colour)
    } else {
        (&twin.colour, depth)
    };
    self.settle(from, COPY_SOURCE);
    self.settle(to, COPY_DEST);
    record_twin_copy(&self.list, &depth.texture, twin, colour);
    self.settle(&twin.colour, UNORDERED_ACCESS);
}

/// Publishes dirty twins to their depth textures for same-list or later reads.
/// Closing a list also covers readers that index descriptors dynamically.
pub(in crate::host) fn twins_to_depth(&self, depth_planes_only: bool) {
    const SHADER_RESOURCE: u32 = 0x40 | 0x80;
    let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
    let written: Vec<_> = twins
        .values_mut()
        .filter(|u| (!depth_planes_only || u.twin.plane.is_some()) && (u.behind[0] == Some(true) || u.late))
        .map(|u| {
            // Not copied again if the list copied since the last write
            // and only the depth plane's pass is left.
            let copy = u.behind[0] == Some(true);
            u.behind[0] = Some(false);
            u.late = false;
            (u.depth.clone(), u.twin.clone(), copy)
        })
        .collect();
    drop(twins);
    for (depth, twin, copy) in &written {
        if *copy {
            self.twin_copy(depth, twin, false);
        }
        self.pass_plane(depth, twin);
        self.settle(depth, SHADER_RESOURCE);
    }
}

/// A draw or dispatch being prepared writes title texture `resource`
/// through unordered access: if it is of a kind copied back
/// ([`crate::texback`]), the list copies it when it closes.
pub(crate) fn texture_written(&self, resource: crate::object::This) {
    if !crate::texback::wanted(resource) {
        return;
    }
    let mut deferred = self.deferred();
    // A target whose ticket went stale (the title reused or remapped the
    // memory it tiles into) must be re-registered, or the read-back
    // would be dropped as one of memory the texture no longer holds.
    let existing = deferred
        .back_wanted
        .iter_mut()
        .find(|target| target.owner() == resource as usize);
    match existing {
        Some(entry) if !entry.fresh() => {
            if let Some(target) = crate::texback::Target::new(resource) {
                *entry = target;
            }
        }
        None => deferred.back_wanted.extend(crate::texback::Target::new(resource)),
        Some(_) => {}
    }
}

/// Before the list closes: the textures its shaders wrote that are copied
/// back go into read-back buffers ([`crate::texback::record`]).
pub(in crate::host) fn textures_back(&self) {
    const COPY_SOURCE: u32 = 0x800;
    let wanted = std::mem::take(&mut self.deferred().back_wanted);
    for target in wanted {
        // After deduplication, skip copies the CPU tiler cannot land.
        if !target.fresh() || !target.can_land() {
            continue;
        }
        self.settle(&target.copy, COPY_SOURCE);
        if let Some(back) = crate::texback::record(&self.list, target) {
            self.deferred().texture_backs.push(back);
        }
    }
}

/// Publish depth-plane changes before a later command in this list reads them.
/// Returns true when the depth pass changed the list's bindings.
pub(crate) fn twins_written(&self) -> bool {
    if !self.has_twins.load(Ordering::Relaxed) {
        return false;
    }
    let mut depth_planes = false;
    {
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        for u in twins.values_mut().filter(|u| u.writing) {
            u.writing = false;
            u.behind[0] = Some(true);
            depth_planes |= u.twin.plane.is_some();
            self.changed_something();
        }
    }
    if depth_planes {
        self.flush_indirect();
        if let Some((run, _)) = self.indirect_run().as_mut() {
            run.settled = false;
        }
        self.twins_to_depth(true);
    }
    depth_planes
}

/// For tests: whether the list's read-back wants a *fresh* target for
/// `resource` — one whose ticket has not gone stale. A stale target is
/// one the title's memory reuse invalidated, which the list must
/// re-register on the next write of `resource`.
#[cfg(test)]
pub(crate) fn back_wanted_fresh(&self, resource: crate::object::This) -> bool {
    self.deferred()
        .back_wanted
        .iter()
        .any(|t| t.owner() == resource as usize && t.fresh())
}

/// For tests: how many texture read-backs the list recorded at its close.
#[cfg(test)]
pub(crate) fn texture_back_count(&self) -> usize {
    self.deferred().texture_backs.len()
}

/// At submission: computes the barriers, twin copies, prelude uploads and
/// GPU detiles this list needs ahead of it, updating each texture's real
/// state and each depth twin's behind bits in submission order. Returns
/// `None` when no prelude list is needed; otherwise
/// [`HostList::record_prelude`] records the returned plan into this list's
/// prelude command list.
pub(in crate::host) fn prepare_prelude(&self, uploads: Vec<(crate::texture::PreludeUpload, bool)>, submission: u64) -> Option<PreludePlan> {
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    let host_state = |state: u32| D3D12_RESOURCE_STATES(state as i32);
    let detiles = self.deferred().detiles.clone();
    let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
    let twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
    let aliased_prelude = {
        let tracker = self.alias_tracker.lock().unwrap_or_else(|e| e.into_inner());
        crate::alias_rt::resolve_prelude(&tracker)
    };
    if twins.is_empty() && uploads.is_empty() && states.is_empty() && detiles.is_empty() && aliased_prelude.is_empty() {
        return None;
    }
    // The copies (depth texture, twin, whether into the twin); the
    // sides are then as this list leaves them.
    let mut syncs = Vec::new();
    for u in twins.values() {
        let real = u.twin.behind.load(Ordering::Relaxed);
        let mut behind = [real & 1 != 0, real & 2 != 0];
        for side in [0, 1] {
            if u.needs[side] && behind[side] {
                syncs.push((u.depth.clone(), u.twin.clone(), side == 1));
                behind = [false; 2];
            }
        }
        let left = [0, 1].map(|side| u.behind[side].unwrap_or(behind[side]));
        let left = u32::from(left[0]) | (u32::from(left[1]) << 1);
        u.twin.behind.store(left, Ordering::Relaxed);
    }
    drop(twins);
    // A copy runs with its textures in the copy states: each moves
    // there from its real state, and from there to the state the list
    // starts with (back to its real state if the list does not use it).
    let mut to_copy = Vec::new();
    let mut barriers = Vec::new();
    let mut aliasing = Vec::new();
    if syncs.is_empty() && uploads.is_empty() {
        barriers.extend(states.values().filter_map(|(first, last, copy)| {
            let real = copy.state.swap(*last, Ordering::Relaxed);
            (real != *first)
                .then(|| transition(&copy.texture, host_state(real), host_state(*first)))
        }));
    } else {
        let mut copying: ByCopy<u32> = ByCopy::default();
        for (depth, twin, colour) in &syncs {
            let (from, to) = if *colour {
                (depth, &twin.colour)
            } else {
                (&twin.colour, depth)
            };
            for (texture, state) in [(from, COPY_SOURCE), (to, COPY_DEST)] {
                let key = std::sync::Arc::as_ptr(texture) as usize;
                let real = texture.state.load(Ordering::Relaxed);
                copying.insert(key, state);
                if real != state {
                    to_copy.push(transition(
                        &texture.texture,
                        host_state(real),
                        host_state(state),
                    ));
                    if !states.contains_key(&key) {
                        barriers.push(transition(
                            &texture.texture,
                            host_state(state),
                            host_state(real),
                        ));
                    }
                }
            }
        }
        // The uploads decided at submission: each host copy to the copy
        // destination state, and from there to the state the list starts
        // with (back to its real state if the list does not use it).
        for (upload, first_upload) in &uploads {
            let copy = &upload.copy;
            let key = std::sync::Arc::as_ptr(copy) as usize;
            // A texture cut from a block may lie where another did: what the
            // card holds of that one is done with before the first upload
            // into this one.
            if *first_upload && crate::pool::is_pooled(&copy.texture) {
                aliasing.push(D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                            pResourceBefore: std::mem::ManuallyDrop::new(None),
                            // SAFETY: a borrowed pointer the barrier never releases.
                            pResourceAfter: unsafe { std::mem::transmute_copy(&copy.texture) },
                        }),
                    },
                });
            }
            let real = copying.get(&key).copied().unwrap_or_else(|| copy.state.load(Ordering::Relaxed));
            if real != COPY_DEST {
                to_copy.push(transition(&copy.texture, host_state(real), host_state(COPY_DEST)));
                if !states.contains_key(&key) {
                    barriers.push(transition(&copy.texture, host_state(COPY_DEST), host_state(real)));
                }
            }
            copying.insert(key, COPY_DEST);
        }
        barriers.extend(states.iter().filter_map(|(key, (first, last, copy))| {
            let real = copy.state.swap(*last, Ordering::Relaxed);
            let real = copying.get(key).copied().unwrap_or(real);
            (real != *first)
                .then(|| transition(&copy.texture, host_state(real), host_state(*first)))
        }));
    }
    for copy in &aliased_prelude {
        aliasing.push(crate::alias_rt::aliasing_barrier(&copy.texture));
    }
    if barriers.is_empty() && syncs.is_empty() && uploads.is_empty() && detiles.is_empty() && aliasing.is_empty() {
        return None;
    }
    Some(PreludePlan {
        syncs,
        aliasing,
        to_copy,
        barriers,
        uploads,
        detiles,
        _aliased: aliased_prelude,
        submission,
    })
}

/// Records `plan` (from [`HostList::prepare_prelude`]) into this list's
/// prelude command allocator and list.
pub(in crate::host) fn record_prelude(&self, plan: &PreludePlan) -> Option<ID3D12CommandList> {
    let mut held = self.prelude.lock().unwrap_or_else(|e| e.into_inner());
    if held.is_none() {
        let kept = if prelude_pool() { PRELUDES.lock().unwrap_or_else(|e| e.into_inner()).pop() } else { None };
        *held = kept.or_else(|| host().and_then(|h| h.make_prelude()).map(|p| (p, now_ms())));
    }
    let Some(((allocator, list), made)) = held.as_mut() else {
        fail(format_args!("no host list for a state prelude"));
    };
    // (`VICTORY_ALLOCATOR_TRIM=1`: an old allocator is taken anew here,
    // before the prelude records again; memory stack by skornuta,
    // skornuta/victory-memory-stack 57fb136, GPL-3.0.)
    let fresh = allocator_refresh(allocator, made, &ALLOCATOR_TRIMS[1]);
    let (allocator, list) = (&*allocator, &*list);
    // SAFETY: the prelude is not executing (every submission is waited
    // for); the textures are live. A fresh allocator is new and empty.
    let recorded = unsafe {
        (if fresh { Ok(()) } else { allocator.Reset() }).and_then(|()| {
            list.Reset(allocator, None)?;
            if !plan.aliasing.is_empty() {
                crate::barstat::rb(list, &plan.aliasing);
            }
            if !plan.to_copy.is_empty() {
                crate::barstat::rb(list, &plan.to_copy);
            }
            for (depth, twin, colour) in &plan.syncs {
                record_twin_copy(list, &depth.texture, twin, *colour);
            }
            // Buffers only: detile before any prelude texture copy reads them.
            for (upload, _) in &plan.uploads {
                upload.staging().record_detile(list, plan.submission);
            }
            for (upload, _) in &plan.uploads {
                upload.record(list);
            }
            if !plan.barriers.is_empty() {
                crate::barstat::rb(list, &plan.barriers);
            }
            // Buffers only: the textures' states above are not touched.
            for staging in &plan.detiles {
                staging.record_detile(list, plan.submission);
            }
            list.Close()
        })
    };
    if let Err(e) = recorded {
        fail(format_args!("a host state prelude did not record ({e})"));
    }
    list.cast().ok()
}

/// Notes what the command about to be recorded does, as a marker
/// command whose text the list keeps (diagnostics, with device-removed
/// data on): the report pairs the breadcrumbs' marker commands with the
/// texts in order and names the commands a fault stopped among.
#[cfg(feature = "diagnostics")]
pub(crate) fn note_op(&self, what: impl FnOnce() -> String) {
    self.note(what, None);
}

/// As [`HostList::note_op`], for a copy that reads the host GPU range
/// `(address, bytes)`: the report places the faulting address in it.
#[cfg(feature = "diagnostics")]
pub(crate) fn note_read(&self, what: impl FnOnce() -> String, range: (u64, u64)) {
    self.note(what, Some(range));
}

#[cfg(feature = "diagnostics")]
pub(in crate::host) fn note(&self, what: impl FnOnce() -> String, range: Option<(u64, u64)>) {
    // A timing run stamps and keeps the texts without the markers, so
    // the sums by pipeline need no device-removed data.
    let dred = dred_on();
    if !dred && !timing() && !gpu_times() {
        crate::capture::op(std::ptr::from_ref(self) as usize, what);
        return;
    }
    {
        let started = std::time::Instant::now();
        let at = self.notes.lock().unwrap_or_else(|e| e.into_inner()).len() as u32;
        if let Some((heap, _)) = self.stamps() && at < STAMPS - 1 {
            // SAFETY: an open list and our query heap.
            unsafe { self.list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, at) };
        }
        let what = what();
        crate::capture::op(std::ptr::from_ref(self) as usize, || what.clone());
        if dred {
            let text: Vec<u16> = what.encode_utf16().chain([0]).collect();
            const UNICODE: u32 = 0;
            // SAFETY: an open list; the marker is copied when recorded.
            unsafe {
                self.list.SetMarker(UNICODE, Some(text.as_ptr().cast()), 2 * text.len() as u32)
            };
        }
        self.notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((what, range));
        crate::copystat::add(crate::copystat::C::NoteNs, started.elapsed().as_nanos() as u64);
    }
}

/// Whether nothing recorded since the list was opened does any work:
/// no draw or dispatch (the first keeps its pipeline), no copy, clear,
/// upload or resolve (they defer a step or move a texture's state), no
/// bottom-of-pipe write. State set on the list does not count.
pub(crate) fn untouched(&self) -> bool {
    {
        let deferred = self.deferred();
        if !(deferred.copies.is_empty()
            && deferred.uploads.is_empty()
            && deferred.kept.is_empty()
            && deferred.textures.is_empty()
            && deferred.writes.is_empty()
            && deferred.backs.is_empty()
            && deferred.texture_backs.is_empty())
        {
            return false;
        }
    }
    self.states.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
        && self.twins.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

/// Notes an indirect execution, while device-removed data is kept
/// ([`indirects`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn ran_indirect(&self, pipeline: usize, name: &str, kind: u32, count: u32, user: &[u32]) {
    if dred_on() || dred_light() {
        self.indirects.lock().unwrap_or_else(|e| e.into_inner()).note(pipeline, name, kind, count, user);
    }
}

/// Notes a pipeline the list binds.
pub(crate) fn used_pipeline(&self, name: &str) {
    {
        let mut pipelines = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
        if !pipelines.contains(name) {
            pipelines.insert(name.to_owned());
        }
    }
    if crate::cardmeter::pipelines() {
        // The pipeline before it ends here on the card's clock.
        crate::cardmeter::end(&self.list, crate::cardmeter::Span::from_raw(self.pipeline_meter.swap(u32::MAX, Ordering::Relaxed)));
        self.pipeline_meter.store(crate::cardmeter::begin_named(&self.list, name).raw(), Ordering::Relaxed);
    }
}

/// The list binds a pipeline: it and its root signature are kept until
/// the list is reset, and its name noted, the first time only (a kept
/// object's address names no other).
pub(crate) fn bind_pipeline(&self, name: &str, pso: &ID3D12PipelineState, root: &ID3D12RootSignature) {
    {
        let mut deferred = self.deferred();
        if !deferred.bound.insert(pso.as_raw() as usize) {
            return;
        }
        deferred.kept.push(pso.clone().into());
        if deferred.bound.insert(root.as_raw() as usize) {
            deferred.kept.push(root.clone().into());
        }
    }
    self.used_pipeline(name);
}

#[cfg(test)]
pub(crate) fn kept_len(&self) -> usize {
    self.deferred().kept.len()
}

/// State of a texture already seen by this list, without using the
/// state left by another recorded or submitted list.
#[cfg(feature = "diagnostics")]
pub(crate) fn recorded_texture_state(&self, texture: &std::sync::Arc<crate::resource::HostTexture>) -> Option<u32> {
    let key = std::sync::Arc::as_ptr(texture) as usize;
    self.states.lock().unwrap_or_else(|e| e.into_inner()).get(&key).map(|(_, current, _)| *current)
}

/// Whether this is the first time since the reset that the list asks
/// about `key` (a texture to bring up to date).
pub(crate) fn first_use(&self, key: usize) -> bool {
    self.deferred().textures.insert(key)
}

/// Whether `key` was asked about ([`HostList::first_use`]) since the
/// reset.
pub(crate) fn used(&self, key: usize) -> bool {
    self.deferred().textures.contains(&key)
}

/// Record the velocity-pass camera in this list's command order.
pub(crate) fn record_framegen_camera(
    &self,
    record: impl FnOnce(&mut crate::streamline::fsr::camera::Recording),
) {
    record(&mut self.deferred().framegen_camera);
}

/// The list recorded upscaling `id` (`crate::streamline`).
#[allow(dead_code)] // called by the DLSS path, which this build may not include
pub(crate) fn mark_upscale(&self, id: u64) {
    if crate::streamline::fsr::ml_active() {
        self.record_framegen_camera(|camera| camera.mark_upscale());
    }
    crate::streamline::discard_pending(self.upscale.swap(id, Ordering::Relaxed));
}

/// The upscaling the list recorded, taken (0 for none).
pub(crate) fn take_upscale(&self) -> u64 {
    self.upscale.swap(0, Ordering::Relaxed)
}

/// The list recorded copy `id` of the colour without the interface
/// (`crate::streamline`, frame generation).
pub(crate) fn mark_hudless(&self, id: u64) {
    self.hudless.store(id, Ordering::Relaxed);
}

/// The copy the list recorded (0 for none).
pub(crate) fn hudless(&self) -> u64 {
    self.hudless.load(Ordering::Relaxed)
}

/// As [`HostList::hudless`], taken.
pub(crate) fn take_hudless(&self) -> u64 {
    self.hudless.swap(0, Ordering::Relaxed)
}

/// The list's copies of a title texture read what the card detiles
/// from its staging buffer (`crate::gpudetile`): the list's prelude
/// records the detiling at submission.
pub(crate) fn detile_first(&self, staging: std::sync::Arc<crate::texture::Staging>) {
    self.deferred().detiles.push(staging);
}

/// [`HostList::defer_texture`] of a texture whose upload the list's
/// prelude records if the check finds it due
/// (`crate::texture::prelude_uploads`; [`HostList::prelude_uploads`]).
pub(crate) fn defer_prelude_upload(&self, upload: crate::texture::PreludeUpload) {
    let mut deferred = self.deferred();
    deferred.copies.push(Step::Texture(upload.staging()));
    deferred.prelude_uploads.push(upload);
    self.has_prelude_uploads.store(true, Ordering::Relaxed);
}

/// At submission, after the list's steps: the textures whose upload its
/// prelude records, each with whether it is the first upload into its
/// host copy. Their staging buffers are refreshed first (those the
/// submission's steps left pending). Ported from
/// Belobug/VIctory-Belobug-AMD 5d6bd84.
pub(in crate::host) fn prelude_uploads(&self, batch: &mut Batch) -> Vec<(crate::texture::PreludeUpload, bool)> {
    if !self.has_prelude_uploads.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let waiting = self.deferred().prelude_uploads.clone();
    if waiting.is_empty() {
        return Vec::new();
    }
    batch.refresh_textures();
    waiting
        .into_iter()
        .filter_map(|upload| upload.finish_refresh().map(|first| (upload, first)))
        .collect()
}

/// A copy source owned exclusively by this list until reset after its
/// last execution. A different list can prepare its movie plane concurrently.
pub(crate) fn plane_upload(
    &self,
    size: u64,
    read: (usize, usize),
    fill: impl Fn(usize) + Send + 'static,
) -> Option<ID3D12Resource> {
    let (chunk, size) = take_chunk(host()?, size, false)?;
    // Hold frame generation off for the presents that show this movie
    // plane; generated frames interpolate the still letterbox edges.
    // Ordinary one-byte UI textures can match Bink's exact `R8_UNORM`
    // luma shape too, so only an open Bink movie may turn this upload into
    // a movie sign; the dedicated upload buffer stays as it was.
    crate::streamline::note_plane_upload();
    let source = chunk.buffer.clone();
    let destination = chunk.data;
    let mut deferred = self.deferred();
    deferred.plane_uploads.push((chunk, size));
    deferred.copies.push(Step::Plane(read, Box::new(move || fill(destination))));
    Some(source)
}
}
