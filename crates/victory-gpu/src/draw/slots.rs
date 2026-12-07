use super::*;

impl State {
/// For the frame listing, after a draw whose shader `VICTORY_LIST_SLOTS`
/// names: the heap slots it will pick textures from by index, and what
/// the title and the host hold there (one `~slot` line each), with the
/// words they were read from (`~raw` lines, to decode offline what is
/// not decoded here).
///
/// Where the slots are, for the title's character shaders
/// (`PS_DeferredPedTexturedNC`, from their native code): in the small
/// buffers and constants of the draw's own table (every word of those
/// that names a texture view gets a line); in the material record, at
/// the byte offset the draw's constants (table 1, dword 56) hold at
/// 0x1c, of the buffer at table 0, dword 160; and in the record at the
/// byte offset the second root constant holds of the buffer at table 0,
/// dword 688. A word that is a small number by chance and names a
/// texture gets a line too.
#[cfg(feature = "diagnostics")]
pub(super) fn slots_text(&self) -> String {
    use std::fmt::Write;
    const MATERIALS: u32 = 160;
    const GLOBAL: u32 = 688;
    const DRAW_CONSTANTS: u32 = 56;
    let wanted = list_slots();
    let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
        return String::new();
    };
    let Some(stage) = p.stages.iter().find(|s| wanted.iter().any(|w| s.shader.hash.starts_with(w.as_str())))
    else {
        return String::new();
    };
    let Some(heap) = self
        .heaps
        .iter()
        .filter(|&&h| h != 0)
        .map(|&h| crate::descriptor::heap(h as This))
        .find(|h| !h.samplers())
    else {
        return String::new();
    };
    let t = stage.translated();
    let mut text = String::new();
    let entry = |slot: u8, dwords: u32| -> Option<View> {
        let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(slot)) else {
            return None;
        };
        crate::descriptor::view(table + u64::from(dwords) * 4)
    };
    let mut material = None;
    for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind != ResourceType::Sampler) {
        let label = format!("s{}+{}", u.slot, u.table_offset_dwords);
        let Some(view) = entry(u.slot, u.table_offset_dwords) else {
            let _ = write!(text, "\n    ~table {label} no view");
            continue;
        };
        let range = match &view {
            View::Constant(address, size) => Some((*address, u64::from(*size))),
            other => crate::descriptor::host::buffer_range(other),
        };
        match range {
            // A small buffer or constants: its words.
            Some((address, len)) if len <= 2048 => {
                Self::slot_words(&mut text, heap, &label, address, len as usize);
                if u.slot == 1 && u.table_offset_dwords == DRAW_CONSTANTS && len >= 0x20 {
                    let mut word = [0u8; 4];
                    if crate::host::read_into((address + 0x1c) as *const u8, &mut word) {
                        material = Some(u32::from_le_bytes(word));
                    }
                }
            }
            Some(_) => {}
            // A texture read through the table: the title slot it sits in.
            None => {
                let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot)) else {
                    continue;
                };
                match heap.index(table + u64::from(u.table_offset_dwords) * 4) {
                    Some(index) => text.push_str(&Self::slot_line(heap, &format!("table:{label}"), 0, index)),
                    None => {
                        let _ = write!(text, "\n    ~table {label} title=[{}]", view_state(Some(&view)));
                    }
                }
            }
        }
    }
    let uses = |slot: u8, dwords: u32| {
        t.used.iter().any(|u| u.root == RootType::Table && u.slot == slot && u.table_offset_dwords == dwords)
    };
    if let Some(at) = material
        && uses(0, MATERIALS)
        && let Some((base, len)) = entry(0, MATERIALS).as_ref().and_then(crate::descriptor::host::buffer_range)
    {
        let at = u64::from(at);
        let _ = write!(text, "\n    ~material record at {at:#x} of the buffer at {base:#x} bytes {len}");
        if at + 64 <= len {
            Self::slot_words(&mut text, heap, "M", base + at, 64);
        }
        if at + 1936 + 512 <= len {
            Self::slot_words(&mut text, heap, "M+1936", base + at + 1936, 512);
        }
    }
    if uses(0, GLOBAL)
        && let Some(slot) = t.used.iter().find(|u| u.root == RootType::Constants).map(|u| u.slot)
        && let Some(Root::Constants(words)) = self.roots_ref(false).get(usize::from(slot))
        && let Some(&at) = words.get(1)
        && let Some((base, len)) = entry(0, GLOBAL).as_ref().and_then(crate::descriptor::host::buffer_range)
    {
        let at = u64::from(at);
        let _ = write!(text, "\n    ~root constants {words:08x?}: record at {at:#x} of the buffer at {base:#x} bytes {len}");
        if at + 64 <= len {
            Self::slot_words(&mut text, heap, "G", base + at, 64);
        }
    }
    text
}

/// Up to 512 bytes of title memory at `address` as hex words (a `~raw`
/// line), and a `~slot` line for every word of them that names a
/// texture view in `heap`.
#[cfg(feature = "diagnostics")]
pub(super) fn slot_words(text: &mut String, heap: &crate::descriptor::Heap, label: &str, address: u64, len: usize) {
    use std::fmt::Write;
    let mut bytes = vec![0u8; len.min(512) & !3];
    if bytes.is_empty() || !crate::host::read_into(address as *const u8, &mut bytes) {
        let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}: unreadable");
        return;
    }
    let words: Vec<u32> =
        bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
    let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}:");
    for w in &words {
        let _ = write!(text, " {w:08x}");
    }
    for (i, &index) in words.iter().enumerate() {
        let names = index != 0
            && heap
                .handle(index)
                .and_then(crate::descriptor::view)
                .as_ref()
                .is_some_and(crate::descriptor::host::is_texture_view);
        if names {
            text.push_str(&Self::slot_line(heap, label, i * 4, index));
        }
    }
}

/// One `~slot` line: where the slot number was read (`from`, byte
/// `at`), what the title's heap holds in slot `index` with the state
/// of that texture ([`view_state`]), what the host slot was made from,
/// and what the queue of textures picked by index knows of it.
#[cfg(feature = "diagnostics")]
pub(super) fn slot_line(heap: &crate::descriptor::Heap, from: &str, at: usize, index: u32) -> String {
    let title = heap.handle(index).and_then(crate::descriptor::view);
    let host: String = heap
        .host()
        .and_then(|h| h.describe_slot(index))
        .unwrap_or_else(|| "none".into())
        .chars()
        .take(90)
        .collect();
    let queue = match heap.host() {
        Some(h) => h.texture_slot_state(index, crate::frame::current()),
        None => "no host heap".into(),
    };
    format!(
        "\n    ~slot from={from}+{at:#x} slot={index} title=[{}] host=[{host}] queue=[{queue}]",
        view_state(title.as_ref())
    )
}

/// A mesh draw under `VICTORY_MESH_TEST=scissor` rasterises one pixel:
/// the scissors before it (`on`), the title's after it.
pub(super) fn mesh_scissor(&mut self, list: &HostList, on: bool) {
    if mesh_test() != 2 {
        return;
    }
    if on {
        let one = clamp_scissor(RECT { left: 0, top: 0, right: 1, bottom: 1 }, self.target_bounds);
        self.host_scissors.clear();
        crate::draw::scissors(list, &vec![one; self.scissors.len().max(1)]);
    } else {
        self.sync_scissors(list, true);
    }
}

/// Records the three group counts supplied by the command list.
pub(crate) fn dispatch_mesh(&mut self, list: &HostList, groups: [u32; 3]) {
    self.window = None;
    let grid = direct_mesh_grid(groups);
    if grid.map(|(dims, _)| dims) != Some(groups) {
        once!(?groups, "mesh dispatch exceeds D3D12 grid limits");
    }
    #[cfg(feature = "diagnostics")]
    self.trace("mesh", groups[0], 0);
    let ran = if let Some(([x, y, z], _total)) = grid
        && mesh_test() != 1
        && mesh_kept(self.pipeline)
        && self.prepare_for(list, false, true)
    {
        match list.list.cast::<ID3D12GraphicsCommandList6>() {
            Ok(l6) => {
                #[cfg(feature = "diagnostics")]
                list.note_op(|| self.op_text(format!("mesh {x}x{y}x{z}"), false));
                self.mesh_scissor(list, true);
                #[cfg(feature = "diagnostics")]
                if let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) {
                    list.ran_indirect(p.pso.as_raw() as usize, &p.name, crate::host::indirects::DIRECT, _total, &self.user);
                }
                // The launch stage reads one count: a one-dimensional mesh
                // dispatch takes it; any other grid stays on DispatchMesh.
                let launch = (y == 1 && z == 1)
                    .then(|| crate::pipeline::host_pipeline(self.pipeline as This).and_then(|p| p.launch.as_ref()))
                    .flatten();
                if let Some((roots, _)) = launch {
                    crate::launch::record(list, *roots, crate::launch::Launch::Direct(x));
                } else {
                    // SAFETY: an open list with the pipeline bound and a grid within host limits.
                    unsafe { l6.DispatchMesh(x, y, z) };
                }
                self.drew(crate::pipeline::host_pipeline(self.pipeline as This), Some(list));
                self.mesh_scissor(list, false);
                self.finish_depth_writes(list);
                DRAWN.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(_) => false,
        }
    } else {
        false
    };
    if !ran {
        list.taint_queries();
        DROPPED.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        dropped(self.pipeline);
    }
}

/// The walls trace (`crate::host::walls_trace`): one log line per
/// frame with the draws of its main pass (four or more colour targets)
/// by scissor rectangle, and how often each of the title's culling
/// programs was dispatched. The title clips what it draws
/// through a window or door to that opening's rectangle while it holds
/// the camera to be in a room (run 182, frame 1529: 1,386 draws under
/// `531 0 1789 1337`); in a launch without the room's walls the same
/// shot has no such rectangle (run 187, frame 1414). The line shows
/// the frame in which that changes.
pub(super) fn walls_census(&self, p: &HostPipeline, compute: bool) {
    const CULL: [(&str, &str); 9] = [
        ("55679a0547649d0b", "tree"),
        ("89d08e561897d4e5", "tree_imposter"),
        ("9209777e8face9dd", "grass"),
        ("17af15c4015cb4b6", "prop"),
        ("fdd56d97a806bcca", "prop_nocull"),
        ("42f717f1b4d18e94", "simple"),
        ("1c4b3c0547e3e6fa", "slod"),
        ("9146291b38ea9ce1", "meshlet_args"),
        ("42683eebec081520", "depth_pyramid_cpu_occlusion"),
    ];
    type Census = (u64, std::collections::BTreeMap<[i32; 4], u32>, [u32; 9]);
    static CENSUS: std::sync::Mutex<Census> =
        std::sync::Mutex::new((u64::MAX, std::collections::BTreeMap::new(), [0; 9]));
    let frame = crate::frame::current();
    let mut census = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
    if census.0 != frame {
        let draws: u32 = census.1.values().sum();
        if draws > 0 {
            let mut rects: Vec<([i32; 4], u32)> = census.1.iter().map(|(r, n)| (*r, *n)).collect();
            rects.sort_unstable_by_key(|r| std::cmp::Reverse(r.1));
            let scissors: Vec<String> = rects
                .iter()
                .take(5)
                .map(|(r, n)| format!("{} {} {} {} x{n}", r[0], r[1], r[2], r[3]))
                .collect();
            let counts = census.2;
            let culling: Vec<String> = CULL
                .iter()
                .zip(counts)
                .filter(|(_, n)| *n > 0)
                .map(|(c, n)| format!("{}={n}", c.1))
                .collect();
            tracing::info!(
                frame = census.0,
                main_pass_draws = draws,
                rectangles = rects.len(),
                scissors = ?scissors,
                culling = ?culling,
                "walls trace: the frame's main pass by scissor rectangle, and its culling dispatches"
            );
        }
        census.0 = frame;
        census.1.clear();
        census.2 = [0; 9];
    }
    if compute {
        for (i, c) in CULL.iter().enumerate() {
            if p.stages.iter().any(|s| s.shader.hash.as_str() == c.0) {
                census.2[i] += 1;
            }
        }
    } else if self.targets.iter().filter(|&&t| t != 0).count() >= 4 {
        let r = self.scissors.first().map_or([0; 4], |r| [r.left, r.top, r.right, r.bottom]);
        *census.1.entry(r).or_insert(0) += 1;
    }
}
}
