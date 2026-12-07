use super::*;

mod heap;

impl State {
/// The queue's side of the card accounting line
/// (`crate::resource::card_accounting`, which says what the line
/// holds): the slots that are due, by what their texture has on the
/// card. Off unless `VICTORY_CARD_ACCOUNTING=1`; then at the first pass
/// that finds the card without room, and every five seconds after it.
/// Nothing is made, uploaded or counted as used here. For 18,000 due
/// slots: 18,000 looks at a title slot and at the texture it views, a
/// lock each, some milliseconds of the thread that records the frame.
pub(super) fn card_accounting(
    heap: &crate::descriptor::Heap,
    host: &crate::descriptor::host::HostHeap,
    frame: u64,
    room: bool,
) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ACCOUNTING").is_some_and(|v| v == "1")) {
        return;
    }
    // When the next line is due (0: none yet, the card has had room).
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms().max(1);
    let next = NEXT.load(Ordering::Relaxed);
    // (With levels on demand the card may never be without room: the
    // lines then start with the first texture made that way.)
    let by_level = crate::tiles::STATS[4].load(Ordering::Relaxed) > 0;
    let due_now = if next == 0 { !room || by_level } else { now >= next };
    if !due_now || NEXT.compare_exchange(next, now + 5000, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    // Due slots; of them uploaded before; of them viewing nothing the
    // title fills; and the textures (each once) whose host copy is
    // alive, with their bytes on the card.
    let mut due = [0u64; 5];
    // Textures (each once) that never had a host copy, and ones whose
    // host copy was let go: where their memory is, and its bytes.
    let (mut never, mut gone) = (Vec::new(), Vec::new());
    let mut seen = std::collections::BTreeSet::new();
    for (index, uploaded) in host.texture_slots_all_due(frame) {
        due[0] += 1;
        due[1] += u64::from(uploaded);
        let state = match heap.handle(index).and_then(crate::descriptor::view) {
            Some(View::Placed(false, resource, desc)) if resource[0] != 1 => {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                match crate::resource::placed_known(address, &resource) {
                    Some(texture) => crate::resource::copy_state(texture),
                    // No title texture was made for it: the pass never
                    // got as far as making one.
                    None => Some((0, crate::resource::placed_bytes(&resource).unwrap_or(0), address)),
                }
            }
            Some(View::Shader(object, _)) if crate::resource::title_fills(object as This) => {
                crate::resource::copy_state(object as This)
            }
            _ => None,
        };
        let Some((state, bytes, memory)) = state else {
            due[2] += 1;
            continue;
        };
        if !seen.insert(memory) {
            continue;
        }
        match state {
            2 => {
                due[3] += 1;
                due[4] += bytes;
            }
            1 => gone.push((memory, bytes)),
            _ => never.push((memory, bytes)),
        }
    }
    crate::resource::card_accounting(room, due, never, gone);
}


/// For the frame listing, after a dropped dispatch's line: its group
/// counts and the compute root arguments it was recorded with (root
/// constants as hex dwords, root views with the title buffer they
/// point into). A program that does not translate has no bindings to
/// list; these say which memory it would have read and written (the
/// ray-tracing structure builder passes its buffers this way).
#[cfg(feature = "diagnostics")]
pub(super) fn list_dropped_roots(&self, groups: [u32; 3]) {
    crate::capture::op(0, || {
        use std::fmt::Write;
        let [x, y, z] = groups;
        let mut text = format!("  its roots ({x}x{y}x{z}):");
        for (slot, root) in self.compute.iter().enumerate() {
            match root {
                Root::None => {}
                Root::Table(a) => {
                    let _ = write!(text, " {slot}=table {a:#x}");
                }
                Root::Constants(v) => {
                    let _ = write!(text, " {slot}=constants {:x?}", &v[..v.len().min(48)]);
                }
                Root::View(a) => {
                    let _ = write!(text, " {slot}=view {a:#x}");
                    match crate::shadow::extent(*a) {
                        Some((start, len)) => {
                            let _ = write!(text, " in buffer {start:#x}+{len:#x}");
                        }
                        None => text.push_str(" in no buffer"),
                    }
                }
            }
        }
        text
    });
}

/// Runs a dispatch on the host.
pub(crate) fn dispatch(&mut self, list: &HostList, x: u32, y: u32, z: u32, flags: u32) {
    // It may write the arguments a window holds clamped.
    self.window = None;
    #[cfg(feature = "diagnostics")]
    if crate::pipeline::is_skipped(self.pipeline as This) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        crate::pipeline::note_drop(self.pipeline as This);
        return;
    }
    // The ray-tracing structure builder's stages run all or none.
    if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            crate::pipeline::note_why("a stage of the ray-tracing structure builder, which is off".to_owned());
            self.list_dropped_roots([x, y, z]);
        }
        return;
    }
    let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
        once!(
            pipeline = format_args!("{:#x}", self.pipeline),
            "a dispatch without a host pipeline dropped"
        );
        DROPPED.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            crate::pipeline::note_drop(self.pipeline as This);
            self.list_dropped_roots([x, y, z]);
        }
        return;
    };
    if !p.compute {
        once!("a dispatch with a graphics pipeline");
        return;
    }
    if self.sky_miss_left_out(list, p) {
        return;
    }
    if !self.bind(list, p, true) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        // A stage of the structure builder that cannot be bound is a
        // dropped stage: the others stop too.
        if crate::pipeline::is_builder(self.pipeline as This) {
            crate::pipeline::builder_rests("one of its dispatches could not be bound");
        }
        return;
    }
    #[cfg(feature = "diagnostics")]
    list.note_op(|| self.op_text(format!("dispatch {x}x{y}x{z}"), true));
    #[cfg(feature = "diagnostics")]
    if crate::pipeline::is_builder(self.pipeline as This) {
        crate::capture::op(list as *const _ as usize, || format!("builder {}", p.name));
        self.list_dropped_roots([x, y, z]);
    }
    // Counted in threads: whole groups of them, and the program is told
    // how many of the last one run, where it asks (its `bind` set that to
    // all of them).
    let size = (flags & THREAD_DIMENSIONS != 0 && thread_dimensions())
        .then(|| p.stages.first().and_then(|s| s.translated().threads))
        .flatten();
    let threads = [x, y, z];
    let [x, y, z] = size.map_or(threads, |size| dispatch_groups(threads, size));
    if size.is_some() {
        if !crate::pipeline::is_builder(self.pipeline as This) {
            once!(pipeline = p.name, "a dispatch counted in threads that is not the structure builder's");
        }
        if let Some((param, word)) = compute_word(p, victory_shader::emit::USER_DISPATCH_THREADS_X) {
            // SAFETY: an open list; the root signature has the word.
            unsafe { list.list.SetComputeRoot32BitConstant(param, threads[0], word) };
        }
    }
    note_defrag(p, Some(u64::from(x) * u64::from(y) * u64::from(z)));
    #[cfg(windows)]
    if crate::hwrt::requested()
        && let Some(s) = p.stages.first()
    {
        crate::hwrt::note_dispatch(&s.translated().host.ray_queries);
    }
    // SAFETY: an open list with everything set.
    unsafe { list.list.Dispatch(x, y, z) };
    p.trace_recorded();
    if crate::barstat::on() {
        let access = self.barstat_access(p, true);
        self.bar.dispatch(access, false);
    }
    self.buffers_written();
    DISPATCHED.fetch_add(1, Ordering::Relaxed);
    if let Some(role) = p.stages.first().and_then(|s| s.shader.ambient)
        && crate::ambient::on(role)
        && ![x, y, z].contains(&0)
        && self.ambient(list, p, role)
    {
        self.host_pipeline = 0;
        self.host_roots[1] = 0;
    }
    self.finish_depth_writes(list);
}

/// Which surfaces a dispatch of the reflections' miss program (`CS_RayMiss`) is of: its first
/// root constant (`crate::ambient::MISS_OPAQUE`, `MISS_ALPHA`, then water's); `u32::MAX` if unknown.
pub(super) fn miss_layer(&self, p: &HostPipeline) -> u32 {
    p.stages
        .first()
        .map(|s| s.translated())
        .and_then(|t| t.used.iter().find(|u| u.root == RootType::Constants))
        .and_then(|u| match self.roots_ref(true).get(usize::from(u.slot)) {
            Some(Root::Constants(c)) => c.first().copied(),
            _ => None,
        })
        .unwrap_or(u32::MAX)
}

/// Whether this dispatch of `p` is the reflections' miss program for opaque or transparent
/// surfaces, which is left out (`VICTORY_RAYMISS_KEEP=1`: run, as before). Without the
/// ray-tracing structures nearly every ray the screen-space march does not resolve reaches it,
/// and it gives each the sky's light: on floors seen at a grazing angle, a white grain the
/// title's denoiser cannot smooth (play session 2026-11-27, the house's parquet). Left out,
/// unfilled texels keep old radiance. Initialise the opaque ray image here, before
/// the screen-space resolve writes this frame's hits. Water retains its own miss pass.
pub(super) fn sky_miss_left_out(&mut self, list: &HostList, p: &HostPipeline) -> bool {
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let Some(stage) = p.stages.first().filter(|s| s.shader.ambient == Some(crate::ambient::Role::Miss)) else {
        return false;
    };
    if *KEEP.get_or_init(|| crate::switch::on("VICTORY_RAYMISS_KEEP")) {
        return false;
    }
    let layer = self.miss_layer(p);
    if layer == crate::ambient::MISS_ALPHA && stage.shader.hash == "06bb6e728c7c99bf"
        && victory_shader::emit::clear_glass_reflection_misses()
    {
        once!("initialising unresolved glass reflection samples to zero (VICTORY_GLASS_MISS_CLEAR=1)");
        return false;
    }
    if layer == crate::ambient::MISS_OPAQUE && stage.shader.hash == "06bb6e728c7c99bf"
        && crate::toggled!("VICTORY_OPAQUE_REFLECTION_RESET")
        && !crate::hwrt::requested() && !crate::pipeline::rays_found()
    {
        self.reset_opaque_reflection_image(list);
    }
    matches!(layer, crate::ambient::MISS_OPAQUE | crate::ambient::MISS_ALPHA)
}

fn reset_opaque_reflection_image(&mut self, list: &HostList) {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R11G11B10_FLOAT;
    let (slot, offset) = crate::ambient::MISS_LIGHT;
    let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else { return };
    let Some(view) = crate::descriptor::view(table + u64::from(offset) * 4) else { return };
    let View::Unordered(resource, _, desc) = crate::descriptor::host::placed_texture(&view).unwrap_or(view) else { return };
    let resource = resource as This;
    let Some(texture) = crate::resource::host_resource(resource) else { return };
    // SAFETY: the title's view resolves to a live host texture.
    let image = unsafe { texture.GetDesc() };
    if image.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && image.Format == DXGI_FORMAT_R11G11B10_FLOAT
        && image.DepthOrArraySize == 1 && image.MipLevels == 1 && image.SampleDesc.Count == 1
        && desc.is_none_or(|d| d[1] == D3D12_UAV_DIMENSION_TEXTURE2D.0 as u32 && d[2] == 0 && d[3] == 0)
        && crate::list::zero_texture_uav(list, resource, desc)
    {
        self.replay(list);
        once!(width = image.Width, height = image.Height, "initialising the opaque reflection image before screen-space hits");
    }
}

/// The stand-in for the indirect light after a dispatch of `p`
/// (`crate::ambient`). Whether it recorded anything.
pub(super) fn ambient(&self, list: &HostList, p: &HostPipeline, role: crate::ambient::Role) -> bool {
    use crate::ambient::{AIR, DEPTH, LIGHT, MISS_DEPTH, MISS_LIGHT, MissNote, RADIANCE, Role, Views};
    let Some(t) = p.stages.first().map(|s| s.translated()) else {
        return false;
    };
    // Which surfaces the miss program's rays are of (its first root
    // constant): water's reflections are left as they are (the depth
    // here is of what lies under it).
    let layer = match role {
        Role::Miss => self.miss_layer(p),
        _ => 0,
    };
    // The alpha layer only with VICTORY_AMBIENT_SPECULAR_ALPHA=1: its pixels
    // are of transparent surfaces (glass, foam, wakes on water) and the
    // depth read is the opaque one behind them; outdoors on water that is
    // the bottom, the reflected direction is wrong and the estimate dark
    // (play session 2026-11-27: dark patches on the water around a boat).
    // On again by default (2026-11-27): those dark patches were water tiles the tile
    // list had dropped (`VICTORY_LOOPS_WAVE`), not this; without it glass in a dark room
    // mirrors the bright sky (run fix2, spectacles 75 s into the opening). `=0`: off.
    let alpha_too = !std::env::var("VICTORY_AMBIENT_SPECULAR_ALPHA").is_ok_and(|v| v.trim() == "0");
    if role == Role::Miss
        && !(layer == crate::ambient::MISS_OPAQUE || (alpha_too && layer == crate::ambient::MISS_ALPHA))
    {
        crate::ambient::note_miss(MissNote::Water);
        return false;
    }
    let Some(heap) = (self.heaps[0] != 0).then(|| crate::descriptor::heap(self.heaps[0] as This).host()).flatten()
    else {
        return false;
    };
    // The title resources of the shader views found, by their handle: the
    // depth the pass reads is made readable before it runs (it may still
    // be in the depth-read state the title's draws left it in).
    let found_views: std::cell::RefCell<Vec<(u64, usize)>> = std::cell::RefCell::default();
    let entry = |kind: ResourceType, (slot, offset): (u8, u32)| {
        t.used.iter().find(|u| {
            u.kind == kind && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
        })?;
        let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
            return None;
        };
        // A view of a texture the title placed in its memory is a placed
        // record; its host texture is the one placed_texture names (run
        // final-3: the miss program's depth and most of its textures).
        let view = crate::descriptor::view(table + u64::from(offset) * 4)?;
        let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
        let resource = match view {
            View::Shader(r, _) | View::Unordered(r, ..) => r,
            _ => return None,
        };
        let start = match self.ambient_tables.iter().find(|m| m.0 == slot) {
            Some(m) => m.1,
            None => self.user_value(true, slot, RootType::Table, 0),
        };
        let host = crate::resource::host_resource(resource as This)?;
        // SAFETY: a live resource.
        let desc = unsafe { host.GetDesc() };
        let handle = heap.gpu_handle((start + offset * 4) / 32);
        if kind == ResourceType::Srv {
            found_views.borrow_mut().push((handle.ptr, resource));
        }
        Some((desc, handle))
    };
    let at = match role {
        Role::Resolve => LIGHT,
        Role::Radiance => RADIANCE,
        Role::Air => AIR,
        Role::Miss => MISS_LIGHT,
    };
    // Variants of the miss program bind the rays' image and the depth at
    // other places of their tables than the one found first (run
    // final-1: 416 of 472 dispatches had "other tables"): where the
    // usual place has none, the first table entry of that kind that
    // fits (a 2D R11G11B10 image; a 2D 32-bit depth at least its size).
    // A depth-stencil texture's view of its stencil plane (formats
    // X32_TYPELESS_G8X24_UINT, X24_TYPELESS_G8_UINT, or a 2D view of plane
    // 1) is no depth: the estimate made of it puts every point far away
    // with its normal to the camera (flat floors). Seen in the capture
    // haze2: after the _ReflectiveCaustics variant 34fb51b8a0312e82 the
    // place (0,464) named #6481's stencil plane.
    // (The description's words are D3D12_SHADER_RESOURCE_VIEW_DESC's: its
    // union starts at word 4, so a 2D view's plane is word 6; word 5 is
    // its levels, which run final-3 mistook for the plane.)
    fn stencil_view(view: Option<View>) -> bool {
        let view = view.map(|v| crate::descriptor::host::placed_texture(&v).unwrap_or(v));
        match view {
            Some(View::Shader(_, Some(d))) => {
                matches!(crate::resource::pc_format(d[0]), 22 | 47) || (d[1] == 4 && d[6] == 1)
            }
            _ => false,
        }
    }
    let stencil_at = |(slot, offset): (u8, u32)| {
        let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
            return false;
        };
        stencil_view(crate::descriptor::view(table + u64::from(offset) * 4))
    };
    let depth_like = |d: &D3D12_RESOURCE_DESC| {
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
            DXGI_FORMAT_R24G8_TYPELESS, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
        };
        d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
            && matches!(
                d.Format,
                DXGI_FORMAT_R32_TYPELESS
                    | DXGI_FORMAT_D32_FLOAT
                    | DXGI_FORMAT_R32G8X24_TYPELESS
                    | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                    | DXGI_FORMAT_R24G8_TYPELESS
                    | DXGI_FORMAT_D24_UNORM_S8_UINT
            )
    };
    let scan = |kind: ResourceType, fits: &dyn Fn(&D3D12_RESOURCE_DESC) -> bool| {
        t.used
            .iter()
            .filter(|u| u.kind == kind && u.root == RootType::Table)
            .filter(|u| kind != ResourceType::Srv || !stencil_at((u.slot, u.table_offset_dwords)))
            .filter_map(|u| entry(kind, (u.slot, u.table_offset_dwords)))
            .find(|(desc, _)| fits(desc))
    };
    let image = match role {
        Role::Miss => entry(ResourceType::Uav, at).or_else(|| {
            scan(ResourceType::Uav, &|d| {
                d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && d.Format.0 == 26
            })
        }),
        _ => entry(ResourceType::Uav, at),
    };
    // The optional neutral probe pass has no depth dependency. It has
    // its own root signature and must also work when real depth exists.
    let neutral_view = || {
        let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(at.0)) else { return false };
        let Some(view) = crate::descriptor::view(table + u64::from(at.1) * 4) else { return false };
        match crate::descriptor::host::placed_texture(&view).unwrap_or(view) {
            View::Unordered(_, _, words) => crate::ambient::neutral_uav(words.as_ref()),
            _ => false,
        }
    };
    if role == Role::Resolve && crate::ambient::neutral_level().is_some() && neutral_view()
        && let Some((desc, handle)) = image.as_ref()
        && crate::ambient::neutral_after(list, role, desc, *handle)
    {
        return true;
    }
    let usual_depth = |at: (u8, u32)| {
        if stencil_at(at) {
            static STENCIL: AtomicU64 = AtomicU64::new(0);
            if STENCIL.fetch_add(1, Ordering::Relaxed) == 0 {
                tracing::info!(?role, ?at, "stand-in: the depth place names a stencil plane; another depth view of the tables is taken (counted once)");
            }
            None
        } else {
            entry(ResourceType::Srv, at)
        }
    };
    let depth = match role {
        Role::Resolve => usual_depth(DEPTH).or_else(|| {
            let size = image.as_ref().map(|(d, _)| (d.Width, d.Height));
            scan(ResourceType::Srv, &|d| depth_like(d) && size == Some((d.Width, d.Height)))
        }),
        Role::Miss => usual_depth(MISS_DEPTH)
            .filter(|(d, _)| {
                image.as_ref().is_some_and(|(i, _)| {
                    d.Width.abs_diff(i.Width * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(i.Height) * 2) <= 1
                })
            })
            .or_else(|| {
            let half = image.as_ref().map(|(d, _)| (d.Width, d.Height));
            // The picture's depth: twice the rays' image each way (run
            // final-4: a looser match took another depth texture, which the
            // size check then refused, "another image").
            scan(ResourceType::Srv, &|d| {
                use windows::Win32::Graphics::Dxgi::Common::{
                    DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                    DXGI_FORMAT_R32G8X24_TYPELESS,
                };
                depth_like(d)
                    && matches!(
                        d.Format,
                        DXGI_FORMAT_R32_TYPELESS
                            | DXGI_FORMAT_D32_FLOAT
                            | DXGI_FORMAT_R32G8X24_TYPELESS
                            | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                    )
                    && half.is_some_and(|(w, h)| {
                        d.Width.abs_diff(w * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1
                    })
            })
        })
        .or_else(|| {
            // In the opening's cutscenes the miss program's own places hold no depth of
            // the picture (its usual place a 1x1 texture; run loops1: no stand-in for 80 s,
            // reflections of the bright sky in dark rooms and on eyes). The picture's
            // depth is still in the frame's table, at a place this program does not read
            // (capture haze2: place 752 of table 0, the depth plane of the depth-stencil
            // target; place 448 its stencil plane). So: every place of that table, the
            // depth-stencil target's depth plane first, then any 32-bit depth of that size.
            use windows::Win32::Graphics::Dxgi::Common::{
                DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                DXGI_FORMAT_R32G8X24_TYPELESS,
            };
            let (w, h) = image.as_ref().map(|(d, _)| (d.Width, d.Height))?;
            let Some(Root::Table(table)) = self.roots_ref(true).first() else { return None };
            let start = match self.ambient_tables.iter().find(|m| m.0 == 0) {
                Some(m) => m.1,
                None => self.user_value(true, 0, RootType::Table, 0),
            };
            let mut plain = None;
            for offset in (0..1600u32).step_by(8) {
                let Some(view) = crate::descriptor::view(table + u64::from(offset) * 4) else { continue };
                if stencil_view(Some(view.clone())) {
                    continue;
                }
                let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
                let View::Shader(resource, _) = view else { continue };
                let Some(host) = crate::resource::host_resource(resource as This) else { continue };
                // SAFETY: a live resource.
                let d = unsafe { host.GetDesc() };
                let fits = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                    && d.Width.abs_diff(w * 2) <= 1
                    && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1;
                if !fits {
                    continue;
                }
                let found = (d, heap.gpu_handle((start + offset * 4) / 32));
                found_views.borrow_mut().push((found.1.ptr, resource));
                match d.Format {
                    DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => {
                        static WIDE: AtomicU64 = AtomicU64::new(0);
                        if WIDE.fetch_add(1, Ordering::Relaxed) == 0 {
                            tracing::info!(offset, "reflections stand-in: the picture's depth taken from the frame's table, a place the miss program does not read (counted once)");
                        }
                        return Some(found);
                    }
                    DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT if plain.is_none() => plain = Some(found),
                    _ => {}
                }
            }
            plain
        }),
        Role::Radiance | Role::Air => image,
    };
    // The rays' image alone, for a miss program whose tables hold no depth
    // of the picture (`crate::ambient::without_depth`).
    let without_depth = |of: &D3D12_RESOURCE_DESC, image: D3D12_GPU_DESCRIPTOR_HANDLE| {
        role == Role::Miss
            && of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
            && of.Format.0 == 26
            && crate::ambient::without_depth(list, &Views {
                image,
                depth: image,
                size: [of.Width as u32, of.Height],
                slices: 1,
                depth_size: [of.Width as u32, of.Height],
            })
    };
    let (Some((of, image)), Some((seen, depth))) = (image, depth) else {
        once!(?role, "no stand-in for the indirect light: other tables");
        // With the image and no depth: the light around, without a
        // direction, if that is asked for.
        let bound = image.is_some_and(|(of, image)| without_depth(&of, image));
        if role == Role::Miss {
            crate::ambient::note_miss(if bound { MissNote::Bound } else { MissNote::NotReady });
            // Once per program: what its tables hold, so one run names
            // the place of the rays' image and of the depth.
            static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            if seen.len() < 16 && !seen.contains(&p.name) {
                seen.push(p.name.clone());
                let held: Vec<String> = t
                    .used
                    .iter()
                    .filter(|u| u.root == RootType::Table && matches!(u.kind, ResourceType::Uav | ResourceType::Srv))
                    .map(|u| {
                        let at = (u.slot, u.table_offset_dwords);
                        match entry(u.kind, at) {
                            Some((d, _)) => format!(
                                "{:?}{:?} {}x{} f{} dim{}{}",
                                u.kind,
                                at,
                                d.Width,
                                d.Height,
                                d.Format.0,
                                d.Dimension.0,
                                if stencil_at(at) { " stencil" } else { "" }
                            ),
                            None => format!("{:?}{:?} -", u.kind, at),
                        }
                    })
                    .collect();
                tracing::info!(program = %p.name, tables = %held.join("; "), "reflections stand-in: a miss program whose rays' image or depth was not found");
            }
        }
        return bound;
    };
    // (R32_UINT holding R9G9B9E5; R11G11B10_FLOAT.)
    let format = if role == Role::Resolve { 42 } else { 26 };
    let volume = of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    // The miss program's image is of half the picture's size, its depth
    // (32-bit) of the whole.
    let sizes = match role {
        Role::Miss => {
            use windows::Win32::Graphics::Dxgi::Common::{
                DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_FLOAT,
                DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
            };
            matches!(
                seen.Format,
                DXGI_FORMAT_R32_TYPELESS
                    | DXGI_FORMAT_R32_FLOAT
                    | DXGI_FORMAT_D32_FLOAT
                    | DXGI_FORMAT_R32G8X24_TYPELESS
                    | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
            ) && seen.Width >= of.Width
                && seen.Height >= of.Height
                && seen.Width <= of.Width * 4
        }
        _ => (seen.Width, seen.Height) == (of.Width, of.Height),
    };
    if of.Format.0 != format || !sizes || volume != (role == Role::Air) {
        once!(?role, format = of.Format.0, "no stand-in for the indirect light: another image");
        // The image is the rays', the depth found is not the picture's.
        if without_depth(&of, image) {
            crate::ambient::note_miss(MissNote::Bound);
            return true;
        }
        if role == Role::Miss {
            crate::ambient::note_miss(MissNote::NotReady);
        }
        return false;
    }
    // The depth the pass reads (Resolve and Miss; Radiance and Air read
    // none): a shader resource, and still depth-read for the title's
    // draws that test it (D3D12 debug layer message 538 otherwise). A
    // texture that is no depth target takes the shader states only.
    let depth_title = found_views.borrow().iter().find(|(h, _)| *h == depth.ptr).map(|&(_, r)| r);
    if let Some(resource) = depth_title {
        let state = if seen.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL) {
            DEPTH_READ | SHADER_RESOURCE
        } else {
            SHADER_RESOURCE
        };
        crate::list::ensure_state(list, resource as This, state);
    }
    let ran = crate::ambient::after(list, role, &Views {
        image,
        depth,
        size: [of.Width as u32, of.Height],
        slices: u32::from(of.DepthOrArraySize),
        depth_size: [seen.Width as u32, seen.Height],
    });
    if ran && role == Role::Miss {
        crate::ambient::note_miss(MissNote::Ran(layer));
    }
    ran
}

/// What a draw or dispatch runs, for the device-removed report
/// (diagnostics): the pipeline, then per stage the user data it gets
/// (with the view at that heap index, if one is), the host addresses
/// of its root views and the views its tables name.
#[cfg(feature = "diagnostics")]
pub(super) fn op_text(&self, kind: String, compute: bool) -> String {
    use std::fmt::Write;
    let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
        return kind;
    };
    let mut text = format!("{kind} {}", p.name);
    // What it draws into (a dispatch writes through its views below).
    if !compute {
        let described = |t: usize| {
            crate::resource::host_made(t as This).map(|r| {
                // SAFETY: a live resource.
                let d = unsafe { r.GetDesc() };
                format!("{t:#x} {}x{} f{}", d.Width, d.Height, d.Format.0)
            })
        };
        let targets: Vec<String> = self.targets.iter().filter_map(|&t| described(t)).collect();
        let _ = write!(text, " targets {targets:?} depth {:?} state [{}]", described(self.depth), p.state);
        // The title's scissor and viewport at this draw (the first of
        // each): the title draws what it sees through a
        // portal (a window, from inside a room) under the portal's
        // rectangle, and the listing did not say which draws those are.
        if let Some(r) = self.scissors.first() {
            let _ = write!(text, " scissor [{} {} {} {}]", r.left, r.top, r.right, r.bottom);
        }
        if let Some(v) = self.viewports.first() {
            let _ = write!(
                text,
                " viewport [{} {} {} {} depth {}..{}]",
                v.TopLeftX, v.TopLeftY, v.Width, v.Height, v.MinDepth, v.MaxDepth
            );
        }
    }
    let views = (self.heaps[0] != 0)
        .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
        .flatten();
    for stage in &p.stages {
        let t = stage.translated();
        let _ = write!(text, " | {}:", stage.shader.hash);
        for u in &t.host.user_data {
            let v = match u.root {
                RootType::Other(kind) => self.host_word(compute, kind, u.slot, u.dword, None),
                _ => self.user_value(compute, u.slot, u.root, u.dword),
            };
            let _ = write!(text, " u{}={v:#x}", u.index);
            let index = if u.root == RootType::Table { v / 32 } else { v };
            if let Some(slot) = views.and_then(|h| h.describe_slot(index)) {
                let _ = write!(text, " [heap {index}: {slot}]");
            }
        }
        for (&RootViewBinding { slot, .. }, is_cbv) in stage
            .root_cbvs
            .iter()
            .map(|b| (b, true))
            .chain(stage.root_srvs.iter().chain(&stage.root_uavs).map(|b| (b, false)))
        {
            if let Some(Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) {
                let host = if is_cbv {
                    match crate::shadow::find_root_cbv(*address) {
                        Some(crate::shadow::RootCbv::Shadow(s)) => Some((s.gpu(*address), s.root_left(*address))),
                        _ => None,
                    }
                } else {
                    crate::shadow::find(*address, 1).map(|s| (s.gpu(*address), s.root_left(*address)))
                };
                let _ = write!(text, " root{slot}={address:#x} host {host:#x?}");
            }
        }
    }
    let _ = write!(text, " tables {:?}", self.reads(compute));
    if !compute && !list_slots().is_empty() {
        text.push_str(&self.slots_text());
    }
    text
}
}
