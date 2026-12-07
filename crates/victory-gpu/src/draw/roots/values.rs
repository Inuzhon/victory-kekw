use super::*;

impl State {
/// The user-data value of a root argument, as translated shaders read
/// it: a table's byte offset in its heap, a constant's value.
pub(crate) fn user_value(&self, compute: bool, slot: u8, root: RootType, dword: u32) -> u32 {
    match (self.roots_ref(compute).get(usize::from(slot)), root) {
        (Some(Root::Table(handle)), RootType::Table) => match self.heap_of(*handle) {
            Some(heap) => (handle - heap.start) as u32,
            None => {
                once!(
                    handle = format_args!("{handle:#x}"),
                    "descriptor table outside the bound heaps"
                );
                0
            }
        },
        (Some(Root::Constants(c)), RootType::Constants) => {
            c.get(dword as usize).copied().unwrap_or(0)
        }
        // The host's own ([`Self::host_word`]): no root argument.
        (_, RootType::Other(_)) => 0,
        _ => {
            once!(
                slot,
                ?root,
                "a shader reads a root argument the title did not set"
            );
            0
        }
    }
}

/// A user-data dword the host computes for a translated shader
/// (`victory_shader::emit::USER_MEMORY_BASE`, `USER_VIEW_ADDRESS`).
pub(crate) fn host_word(
    &self,
    compute: bool,
    kind: u32,
    slot: u8,
    dword: u32,
    memory: Option<&crate::memory::Ready>,
) -> u32 {
    use victory_shader::emit::{USER_MEMORY_BASE, USER_ROOT_ADDRESS, USER_VIEW_BIAS};
    if kind == USER_MEMORY_BASE {
        return memory.map_or(0, |m| m.base);
    }
    if kind == victory_shader::emit::USER_PIXEL_MASK {
        return self.pixel_mask().unwrap_or(0xf);
    }
    // All of every group, unless the dispatch says otherwise.
    if kind == victory_shader::emit::USER_DISPATCH_THREADS_X {
        return 0;
    }
    if kind == USER_ROOT_ADDRESS || kind == USER_ROOT_ADDRESS + 1 {
        return match self.roots_ref(compute).get(usize::from(slot)) {
            Some(&Root::View(address)) if kind == USER_ROOT_ADDRESS => address as u32,
            Some(&Root::View(address)) => (address >> 32) as u32,
            _ => 0,
        };
    }
    if kind == USER_VIEW_BIAS {
        // The view begins on 16 bytes of the copy the address finds
        // (`root_uav`, `root_srv_table`).
        // shortcut: found again here, not taken from the list's slot.
        return match self.roots_ref(compute).get(usize::from(slot)) {
            Some(&Root::View(address)) => crate::shadow::find(address, 1).map_or(0, |s| {
                // SAFETY: a live buffer.
                let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                ((s.gpu(address) - base) & 15) as u32
            }),
            _ => 0,
        };
    }
    if kind != USER_VIEW_ADDRESS && kind != USER_VIEW_ADDRESS + 1 {
        once!(kind, "a shader reads a host value this build does not know");
        return 0;
    }
    let address = self.view_address_for_shader(compute, slot, dword);
    (address >> (32 * (kind - USER_VIEW_ADDRESS))) as u32
}

pub(crate) fn view_address_for_shader(&self, compute: bool, slot: u8, dword: u32) -> u64 {
    let address = self.view_address(compute, slot, dword);
    if address == 0 {
        // The first few say what lies there instead.
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
            let view = match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4),
                _ => None,
            };
            tracing::warn!(slot, dword, ?view, "a shader takes the address of a buffer view that is not there: it reads 0");
        }
    }
    address
}

/// The title address the view at dword `dword` of the table in root
/// slot `slot` starts at, 0 without one.
pub(crate) fn view_address(&self, compute: bool, slot: u8, dword: u32) -> u64 {
    match self.roots_ref(compute).get(usize::from(slot)) {
        Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4)
            .and_then(|view| crate::descriptor::host::view_address(&view))
            .unwrap_or(0),
        _ => 0,
    }
}

/// For a shader that reads title memory by address
/// ([`crate::memory`]): its directory, fault notes and view slots,
/// with the pages made ready of the root views the list has set and of
/// the views whose addresses it takes (`t`: the ray-tracing structures
/// it walks).
pub(crate) fn memory_ready(
    &self,
    list: &HostList,
    t: &crate::pipeline::Translated,
    compute: bool,
    use_: crate::memory::Use,
    view_addresses: &ViewAddresses,
) -> Option<crate::memory::Ready> {
    let heap = match self.heaps[0] {
        0 => None,
        h => crate::descriptor::heap(h as This).host(),
    }?;
    let (mut addresses, mut constants) = (Vec::new(), Vec::new());
    // (What it may write: its root views of unordered access.)
    let written: Vec<u64> = t
        .used
        .iter()
        .filter(|u| u.kind == ResourceType::Uav && u.root == RootType::Descriptor)
        .filter_map(|u| match self.roots_ref(compute).get(usize::from(u.slot)) {
            Some(&Root::View(address)) => Some(address),
            _ => None,
        })
        .collect();
    for root in self.roots_ref(compute) {
        match root {
            // (Of a program that only walks structures, the structures'
            // views below: its root views are constants and tables.)
            Root::View(address) if use_ != crate::memory::Use::Reads => addresses.push(*address),
            Root::Constants(values) => constants.extend_from_slice(values),
            _ => {}
        }
    }
    addresses.extend(view_addresses.iter().map(|&(_, address)| address));
    crate::memory::ready(list, heap, &addresses, &written, &constants, use_, t.threads)
}

/// The bound heap holding `handle`.
pub(crate) fn heap_of(&self, handle: u64) -> Option<&'static crate::descriptor::Heap> {
    self.heaps
        .iter()
        .filter(|&&h| h != 0)
        .map(|&h| crate::descriptor::heap(h as This))
        .find(|h| h.index(handle).is_some())
}

/// The draw that makes a mirror view's material mask reads the view's
/// colour: the 2D texture of 8 bits a channel among its tables' views.
pub(crate) fn mirror_colour(&self, p: &HostPipeline) {
    for stage in &p.stages {
        let t = stage.translated();
        for u in t.used.iter().filter(|u| u.kind == ResourceType::Srv && u.root == RootType::Table) {
            let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot)) else {
                continue;
            };
            let Some(view) = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4) else {
                continue;
            };
            let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
            let View::Shader(resource, _) = view else {
                continue;
            };
            let Some(texture) = crate::resource::host_resource(resource as This) else {
                continue;
            };
            // SAFETY: a live resource.
            let d = unsafe { texture.GetDesc() };
            if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && matches!(d.Format.0, 27..=29) {
                crate::mirror::note_colour(resource);
                return;
            }
        }
    }
}

/// Before the sky is drawn into a mirror view's lit image (this draw's
/// first target): the light around, added there within the draw's
/// scissor. True if the pass was recorded (it leaves its own state on
/// the host list).
pub(crate) fn mirror_light(&self, list: &HostList) -> bool {
    const RENDER_TARGET: u32 = 0x4;
    const PIXEL_SHADER_RESOURCE: u32 = 0x80;
    let (Some(&lit), Some(colour)) = (self.targets.first(), crate::mirror::colour()) else {
        return false;
    };
    if crate::mirror::level() == 0.0 || colour == lit {
        return false;
    }
    let rect = match (self.scissors.first(), self.viewports.first()) {
        (Some(rect), _) => *rect,
        (None, Some(v)) => RECT {
            left: v.TopLeftX as i32,
            top: v.TopLeftY as i32,
            right: (v.TopLeftX + v.Width) as i32,
            bottom: (v.TopLeftY + v.Height) as i32,
        },
        (None, None) => return false,
    };
    crate::list::ensure_state(list, lit as This, RENDER_TARGET);
    crate::list::ensure_state(list, colour as This, PIXEL_SHADER_RESOURCE);
    crate::mirror::light(list, lit as This, colour as This, rect)
}

/// Brings the host list up to date for a draw; false if the draw cannot
/// run on the host.
pub(crate) fn prepare(&mut self, list: &HostList, indexed: bool) -> bool {
    self.prepare_for(list, indexed, false)
}
}
