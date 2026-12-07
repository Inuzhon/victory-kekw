use super::*;

impl State {
pub(super) fn roots_ref(&self, compute: bool) -> &Vec<Root> {
    if compute {
        &self.compute
    } else {
        &self.graphics
    }
}

pub(super) fn table_entry(
    &self,
    list: &HostList,
    u: &UsedResource,
    compute: bool,
    flusher: &mut Option<crate::descriptor::host::QueueFlusher<'static>>,
) {
    let Some(Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
        return;
    };
    let handle = table + u64::from(u.table_offset_dwords) * 4;
    let Some(heap) = self.heap_of(handle) else {
        return;
    };
    let (Some(host), Some(index)) = (heap.host(), heap.index(handle)) else {
        return;
    };
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::TableEntries, 1);
    // The same entry brought up to date in this list for the same
    // reader, with nothing changed in the list since: done already.
    let key: Option<SameEntry> = (table_same() && u.kind != ResourceType::Uav).then(|| {
        // SAFETY: a descriptor slot in title memory.
        let record = unsafe { (handle as *const [u64; 4]).read_unaligned() };
        (handle, std::ptr::from_ref(heap) as usize, u.kind, record, TESTED_DEPTH.get().0)
    });
    if let Some(key) = &key {
        let epoch = list.epoch();
        let known = SAME_ENTRIES.with_borrow_mut(|(at, seen)| {
            if *at != epoch {
                *at = epoch;
                seen.clear();
            }
            seen.iter().find(|(k, _)| k == key).map(|&(_, depth)| depth)
        });
        if let Some(depth) = known {
            if depth {
                TESTED_DEPTH.set((key.4, true));
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TableEntriesSame, 1);
            return;
        }
    }
    let depth_before = TESTED_DEPTH.get();
    if key.is_some() {
        TESTED_DEPTH.set((depth_before.0, false));
    }
    if !flusher.as_ref().is_some_and(|f| f.same_host(host)) {
        *flusher = Some(crate::descriptor::host::QueueFlusher::new(host));
    }
    let batch = flusher.as_mut().expect("flusher initialized");
    if let Some((mut view, mut already_tabled)) = batch.mirror_tabled(index, handle) {
        // A slot made on a window a longer one took the place of is made
        // again on the longer one here, as the pass over the heap does
        // for the slots it looks at (`crate::shadow::grow`): the pass
        // leaves a draw's table to the draw, and the slot would show the
        // shorter window until the title wrote it again, while root
        // views, vertex buffers and the slots made since use the longer
        // one. What shaders write through the one is in the other only
        // after the copy back and a refresh: a frame late.
        if host.shows_taken_over(index) {
            host.make_again(index);
            match batch.mirror_tabled(index, handle) {
                Some((again, tabled)) => {
                    view = again;
                    already_tabled = tabled;
                }
                None => return,
            }
            crate::shadow::GROWN[2].fetch_add(1, Ordering::Relaxed);
        }
        readable(list, u.kind, &view);
        // Up to date by this draw: not the texture pass's to make.
        if !already_tabled {
            if crate::descriptor::host::is_texture_view(&view) {
                host.texture_slot_tabled(index, true);
            } else {
                host.slot_tabled(index);
            }
        }
        if let Some(key) = key {
            let depth = TESTED_DEPTH.get().1;
            TESTED_DEPTH.set((depth_before.0, depth_before.1 || depth));
            // (The epoch as it is now: what this entry changed itself it
            // need not do again.)
            let epoch = list.epoch();
            SAME_ENTRIES.with_borrow_mut(|(at, seen)| {
                if *at != epoch {
                    *at = epoch;
                    seen.clear();
                }
                if seen.len() < 256 {
                    seen.push((key, depth));
                }
            });
        }
    } else if key.is_some() {
        TESTED_DEPTH.set(depth_before);
    }
}

/// The descriptors a shader reads through tables. Tables holding a
/// constant buffer are made afresh for the draw in dynamic slots, with
/// the constant data copied to upload memory when the list is
/// submitted: the host wants constant buffers 256-byte aligned, the
/// console only 16. Returns those tables' new byte offsets by root
/// parameter; the other tables' slots are made from the title's.
///
/// Within a list, the same table holding the same descriptors is made
/// once: its constant data is copied at submission either way, and the
/// big tables the world binds would otherwise take hundreds of slots per
/// draw, wrapping the dynamic slots onto lists not yet submitted.
pub(crate) fn tables(
    &mut self,
    list: &HostList,
    plan: &TablePlan,
    compute: bool,
) -> Few<(u8, u32), 16> {
    #[cfg(feature = "diagnostics")]
    let mut mark = crate::copystat::stage_mark();
    let mut fresh = [0u64; 4];
    let selected_slot = |mask: &[u64; 4], slot: u8| mask[usize::from(slot / 64)] & (1u64 << (slot % 64)) != 0;
    for group in &plan.groups {
        let slot = group.slot;
        let needs_snapshot = group.has_cbv
            || match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::Table(table)) => self.heap_of(table).is_some_and(|heap| {
                    heap.host()
                        .is_some_and(|host| group.needs_snapshot(heap, host.count(), table))
                }),
                _ => false,
            };
        if needs_snapshot {
            fresh[usize::from(slot / 64)] |= 1u64 << (slot % 64);
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::stage("tables.check", &mut mark);
    {
        let mut flusher: Option<crate::descriptor::host::QueueFlusher<'static>> = None;
        for &(g, e) in &plan.direct {
            let group = &plan.groups[g];
            if !selected_slot(&fresh, group.slot) {
                self.table_entry(list, &group.entries[e], compute, &mut flusher);
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::stage("tables.direct", &mut mark);
    let mut made = Few::default();
    for group in &plan.groups {
        let slot = group.slot;
        if !selected_slot(&fresh, slot) {
            continue;
        }
        let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
            continue;
        };
        let entries = &group.entries;
        let Some(heap) = self.heap_of(table) else {
            continue;
        };
        if heap.samplers() || (table - heap.start) % 32 != 0 {
            continue;
        }
        let Some(host) = heap.host() else {
            continue;
        };
        let mut selected: Few<u32, 16> = Few::default();
        for index in &group.indexed {
            let constant = self.user_value(
                compute,
                index.constant_slot,
                RootType::Constants,
                index.constant_dword,
            );
            // The shader adds i32 byte offsets and shifts by 5.
            selected.push(index.byte_offset.wrapping_add(constant << index.shift) / 32);
        }
        if selected.len() > 1 {
            selected.sort_unstable();
            selected.dedup();
        }
        let n = (group.max_dword / 8).max(selected.last().copied().unwrap_or(0)) + 1;
        let last = table.checked_add(u64::from(n - 1) * 32);
        if n > crate::descriptor::host::DYNAMIC
            || last.and_then(|handle| heap.index(handle)).is_none()
        {
            once!(slot, n, "fresh descriptor table exceeds the available span");
            continue;
        }
        // The table and what its entries hold (record words).
        let key = {
            let mut h = RecordHash::default();
            for k in 0..n {
                let at = table + u64::from(k) * 32;
                // SAFETY: a descriptor slot in title memory.
                h.add(unsafe { (at as *const [u32; 3]).read_unaligned() });
            }
            (table, n, h.0)
        };
        // Who reads of it, and as what, as far as [`readable`] goes by it.
        let reader = ReadyReader {
            plan: std::ptr::from_ref(plan) as usize,
            tested_depth: TESTED_DEPTH.get().0,
            direct_len: plan.direct.len() as u32,
            stores: STORES.get(),
            depth: false,
        };
        let heap_key = (std::ptr::from_ref(heap) as usize, key);
        if shared_tables()
            && !self.fresh_tables.contains_key(&key)
            && let Some(first) = SharedTables::find(heap_key, host.id())
        {
            // Another list made it this frame, with no constant views in
            // it: its slots are used as they are, brought up to date for
            // this list's draw below.
            self.shared.push((heap_key.0, host.id(), first));
            self.fresh_tables.insert(key, FreshTable { first, epoch: 0, ready: Vec::new() });
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("tables.key", &mut mark);
        if let Some(known) = self.fresh_tables.get_mut(&key) {
            let first = known.first;
            // This reader had it brought up to date, and nothing in the
            // list changed since: nothing to do again.
            let once = ready_once() && selected.is_empty() && !group.has_uav;
            if once && let Some(depth) = known.find_ready(list.epoch(), &reader) {
                if depth {
                    TESTED_DEPTH.set((reader.tested_depth, true));
                }
                #[cfg(feature = "diagnostics")]
                crate::copystat::stage("tables.hit", &mut mark);
                made.push((slot, first * 32));
                continue;
            }
            let depth_before = TESTED_DEPTH.get();
            TESTED_DEPTH.set((depth_before.0, false));
            for u in entries.iter().filter(|u| u.kind != ResourceType::Cbv) {
                let handle = table + u64::from(u.table_offset_dwords) * 4;
                if let Some(view) = crate::descriptor::view(handle) {
                    readable(list, u.kind, &view);
                }
            }
            for &k in selected.iter() {
                if group.entry(k).is_some() {
                    continue;
                }
                let handle = table + u64::from(k) * 32;
                if let Some(view) = crate::descriptor::view(handle)
                    && let Some(kind) = view_kind(&view)
                {
                    readable(list, kind, &view);
                }
            }
            let depth = TESTED_DEPTH.get().1;
            TESTED_DEPTH.set((depth_before.0, depth_before.1 || depth));
            if once && let Some(known) = self.fresh_tables.get_mut(&key) {
                // (The epoch as it is now: what this changed itself it
                // need not do again.)
                known.note_ready(list.epoch(), reader, depth);
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("tables.hit", &mut mark);
            made.push((slot, first * 32));
            continue;
        }
        let Some(first) = host.dynamic(n).or_else(|| unparked_room(heap_key.0, host, n)).or_else(|| {
            crate::host::settle_for_fence();
            host.dynamic(n)
        }) else {
            // No room, but another list made a table of the same
            // records this frame at another table: the draw reads that
            // run, and this table's title slots are marked a table's as
            // a made one's are.
            if shared_tables()
                && same_tables()
                && let Some(first) = SharedTables::find_same(heap_key.0, host.id(), n, key.2)
            {
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::FreshSameUsed, 1);
                    crate::copystat::add(crate::copystat::C::FreshSameUsedSlots, u64::from(n));
                }
                self.shared.push((heap_key.0, host.id(), first));
                self.fresh_tables.insert(key, FreshTable { first, epoch: 0, ready: Vec::new() });
                for u in entries.iter().filter(|u| u.kind != ResourceType::Cbv) {
                    let handle = table + u64::from(u.table_offset_dwords) * 4;
                    if let Some(view) = crate::descriptor::view(handle) {
                        readable(list, u.kind, &view);
                    }
                }
                for &k in selected.iter() {
                    if group.entry(k).is_some() {
                        continue;
                    }
                    let handle = table + u64::from(k) * 32;
                    if let Some(view) = crate::descriptor::view(handle)
                        && let Some(kind) = view_kind(&view)
                    {
                        readable(list, kind, &view);
                    }
                }
                if let Some(title) = heap.index(table).filter(|first| first + n <= host.count()) {
                    for k in 0..n {
                        let read = group.entry(k).is_some() || selected.binary_search(&k).is_ok();
                        if n <= 64 || group.entry(k).is_some() {
                            host.slot_tabled(title + k);
                        }
                        let at = table + u64::from(k) * 32;
                        if let Some(view) = crate::descriptor::view(at)
                            && crate::descriptor::host::is_texture_view(&view)
                        {
                            host.texture_slot_tabled(title + k, read);
                            if read {
                                host.mirror_after(list, title + k, at);
                            }
                        }
                    }
                }
                made.push((slot, first * 32));
                continue;
            }
            // The draw must not run with the title's own offsets
            // (slots never made for it); `bind` drops it.
            made.push((slot, u32::MAX));
            continue;
        };
        self.fresh_tables.insert(key, FreshTable { first, epoch: 0, ready: Vec::new() });
        // A constant view's bytes are this list's (copied at its
        // submission), so a table holding one is not shared.
        let mut constants = false;
        // The title's own slots of this table: what the draw reads of
        // them it brings up to date here, in the dynamic slots.
        let title_first = heap.index(table).filter(|first| first + n <= host.count());
        // They are such a table's, whatever they hold. (Of a big one,
        // which may lie over slots shaders pick by index, only the ones
        // the shader names.)
        if let Some(title) = title_first {
            for k in (0..n).filter(|&k| n <= 64 || group.entry(k).is_some()) {
                host.slot_tabled(title + k);
            }
        }
        let list_views = crate::descriptor::host::list_views();
        if self.recording == 0 {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            self.recording = NEXT.fetch_add(1, Ordering::Relaxed);
        }
        let recording = self.recording;
        // The whole range: a shader may index past the entries its
        // used-resource list names (descriptor arrays).
        for k in 0..n {
            let index = first + k;
            // A view this list has made before: its descriptor copied,
            // and nothing more if nothing changed in the list since.
            if list_views
                && let Some(words) = crate::descriptor::record_at(table + u64::from(k) * 32)
                && let Some(mut listed) = host.make_listed(recording, words, index)
            {
                let kind = group
                    .entry(k)
                    .map(|u| u.kind)
                    .or_else(|| selected.binary_search(&k).ok().and(listed.kind));
                let was = (listed.ready, listed.tabled);
                if let Some(kind) = kind {
                    let tested = TESTED_DEPTH.get();
                    if kind == ResourceType::Srv && listed.ready.0 == list.epoch() && listed.ready.1 == tested.0 {
                        if listed.ready.2 {
                            TESTED_DEPTH.set((tested.0, true));
                        }
                    } else if let Some(view) = crate::descriptor::host::listed_view(recording, words) {
                        let _ = crate::residency::take_staging_deferred();
                        TESTED_DEPTH.set((tested.0, false));
                        readable(list, kind, &view);
                        let depth = TESTED_DEPTH.get().1;
                        TESTED_DEPTH.set((tested.0, tested.1 || depth));
                        if kind == ResourceType::Srv && !crate::residency::take_staging_deferred() {
                            listed.ready = (list.epoch(), tested.0, depth);
                        }
                    }
                }
                // (Told once per record and recording; with
                // `VICTORY_TABLED_REREAD=1` also of a slot the queue
                // holds again since: written after its first read.)
                if let Some(title) = title_first
                    && listed.texture
                    && (listed.tabled != Some((title + k, kind.is_some()))
                        || (crate::descriptor::host::tabled_reread()
                            && kind.is_some()
                            && host.texture_slot_queued(title + k)))
                {
                    listed.tabled = Some((title + k, kind.is_some()));
                    host.texture_slot_tabled(title + k, kind.is_some());
                    if kind.is_some() {
                        host.mirror_after(list, title + k, table + u64::from(k) * 32);
                    }
                }
                if was != (listed.ready, listed.tabled) {
                    crate::descriptor::host::note_listed(recording, words, listed);
                }
                continue;
            }
            let used = group.entry(k);
            match crate::descriptor::view(table + u64::from(k) * 32) {
                Some(View::Constant(address, size)) => {
                    constants = true;
                    // Renderer port 5: title memory in place is the
                    // card's to read where it is; nothing is copied.
                    if crate::port_cbv::in_place_on() {
                        match crate::shadow::find(address, u64::from(size)).filter(|s| s.in_place()) {
                            Some(shadow) => {
                                if host.constant_raw_at(index, &shadow.buffer, shadow.gpu(address), size) {
                                    crate::port_cbv::in_place(size);
                                    continue;
                                }
                                crate::port_cbv::copied(false);
                            }
                            None => crate::port_cbv::copied(true),
                        }
                    }
                    if let Some((buffer, gpu)) = list.place_constant(address as usize, size as usize) {
                        host.constant_at(index, &buffer, gpu, size);
                        continue;
                    }
                    let slot = (std::ptr::from_ref(heap) as usize, index);
                    let Some((buffer, gpu)) = list.constants_held(address as *const u8, u64::from(size), slot) else {
                        host.make_null(index);
                        continue;
                    };
                    host.constant_at(index, &buffer, gpu, size);
                }
                Some(view) => {
                    host.make_at(index, &view);
                    let kind = used.map(|u| u.kind).or_else(|| {
                        selected.binary_search(&k).ok().and_then(|_| view_kind(&view))
                    });
                    if let Some(kind) = kind {
                        readable(list, kind, &view);
                    }
                    // The title's slot is a table's: out of the queue
                    // of textures picked by index if the draw read it
                    // (its texture is up to date now), and made in
                    // place as the texture pass would have made it,
                    // for a shader that picks it by index all the same.
                    if let Some(title) = title_first
                        && crate::descriptor::host::is_texture_view(&view)
                    {
                        host.texture_slot_tabled(title + k, kind.is_some());
                        if kind.is_some() {
                            host.mirror_after(list, title + k, table + u64::from(k) * 32);
                        }
                    }
                }
                None => {
                    host.make_null(index);
                    if used.is_some() {
                        once!(slot, "a table entry without a view");
                    }
                }
            }
        }
        if shared_tables() && !constants {
            SharedTables::add(heap_key, host.id(), first, n);
            self.shared.push((heap_key.0, host.id(), first));
        } else {
            self.dynamic.push((heap_key.0, host.id(), first, n));
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("tables.new", &mut mark);
        made.push((slot, first * 32));
    }
    made
}

/// The first draws, at debug level: what they bind and read
/// (diagnostics builds).
#[cfg(feature = "diagnostics")]
pub(super) fn trace(&self, kind: &str, count: u32, first: u32) {
    static TRACED: AtomicU64 = AtomicU64::new(0);
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let listed = crate::capture::listed(crate::queue::presented() + 1);
    let logged = listed || TRACED.fetch_add(1, Ordering::Relaxed) < 64;
    let targets: Vec<String> = self
        .targets
        .iter()
        .filter_map(|&t| crate::resource::host_made(t as This))
        .map(|t| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            format!("{}x{} f{}", d.Width, d.Height, d.Format.0)
        })
        .collect();
    let v = self.vertex[0];
    let line = format!(
        "{kind} {count} from {first} topology {} pipeline {:#x} targets {targets:?} vb {:#x}+{} stride {} reads {:?}",
        self.topology,
        self.pipeline,
        v.address,
        v.size,
        v.stride,
        self.reads(false)
    );
    if logged {
        tracing::debug!("draw {line}");
    }
    let mut frame = FRAME.lock().unwrap_or_else(|e| e.into_inner());
    if frame.len() < 256 {
        frame.push(line);
    }
}

/// What a draw's shaders read, one line per used resource (diagnostics
/// builds).
#[cfg(feature = "diagnostics")]
pub(super) fn reads(&self, compute: bool) -> Vec<String> {
    let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
        return vec!["no host pipeline".into()];
    };
    let mut out = Vec::new();
    for stage in &p.stages {
        let t = stage.translated();
        for u in &t.used {
            let what = match (u.root, self.roots_ref(compute).get(usize::from(u.slot))) {
                (RootType::Table, Some(Root::Table(table))) => {
                    let handle = table + u64::from(u.table_offset_dwords) * 4;
                    describe(crate::descriptor::view(handle).as_ref())
                }
                (root, _) => format!("{root:?}"),
            };
            out.push(format!(
                "{} {:?} s{}+{}: {what}",
                stage.shader.hash, u.kind, u.slot, u.table_offset_dwords
            ));
        }
    }
    out
}

pub(super) fn record_framegen_camera(&self, list: &HostList) {
    if !crate::streamline::fsr::ml_active() {
        return;
    }
    let Some(pipeline) = crate::pipeline::host_pipeline(self.pipeline as This) else { return };
    // The fullscreen velocity pass verified in Marvisak/VIctory PR #2751.
    if !pipeline.stages.iter().any(|stage| stage.shader.hash == "4adcfeaa24ae6450")
        || !pipeline.stages.iter().any(|stage| stage.shader.hash == "9ab96b7a002d6ac8")
    {
        return;
    }
    let Some(Root::Table(table)) = self.roots_ref(false).get(1) else { return };
    let Some(handle) = table.checked_add(8 * 4) else { return };
    let Some(View::Constant(address, size)) = crate::descriptor::view(handle) else { return };
    let Some(viewport) = self.viewports.first() else { return };
    crate::streamline::fsr::camera::record(list, address, size, [viewport.Width, viewport.Height]);
}
}
