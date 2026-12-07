use super::*;

#[derive(PartialEq, Eq)]
pub(crate) struct BoundCbv {
    pub(crate) stage: &'static str,
    pub(crate) root: u8,
    pub(crate) offset_dwords: u32,
    pub(crate) src: u64,
    pub(crate) len: u32,
}

pub(crate) struct SkinBank {
    pub(crate) bank: u32,
    pub(crate) root: u8,
    pub(crate) index: u32,
    pub(crate) guest_index: u32,
    pub(crate) heap_id: u64,
    pub(crate) guest_range: Option<(u64, u64)>,
    pub(crate) host_buffer: Option<(u64, u64)>,
    pub(crate) shadow: Option<(u64, bool, bool, bool)>,
    pub(crate) guest_words: Vec<(u64, Option<u32>)>,
}

pub(crate) struct CbvSample {
    pub(crate) burst: usize,
    pub(crate) draw_order: u64,
    pub(crate) near_present: u64,
    pub(crate) rt1_serial: u64,
    pub(crate) bindings: Vec<BoundCbv>,
    pub(crate) skin_banks: Vec<SkinBank>,
    pub(crate) early_rt0_serial: Option<u64>,
    pub(crate) native_mesh_indirect: bool,
}

pub(crate) struct SelectedCbvSlot {
    pub(crate) list_address: usize,
    pub(crate) step: usize,
    pub(crate) slot: u32,
    pub(crate) guest_src: usize,
    pub(crate) len: usize,
    pub(crate) gpu_src: usize,
}

pub(crate) fn cbv_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| gbuffer_enabled() && (matches!(Mode::from_env(), Mode::Region(_))
        || crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER_CBV")))
}

pub(crate) fn early_rt1_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| full_gbuffer_enabled()
        && crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER_EARLY_RT1") && cbv_enabled())
}

pub(crate) fn third_draw_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        if !cbv_enabled() || native_draw_ordinal().is_none() || !(matches!(Mode::from_env(), Mode::Region(_))
            || crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER_THIRD_DRAW"))
        {
            return false;
        }
        if crate::indirect::merge::on() {
            tracing::info!("G-buffer third draw capture skips merged ExecuteIndirect recordings");
            return false;
        }
        true
    })
}

pub(crate) fn native_draw_ordinal() -> Option<usize> {
    if !matches!(Mode::from_env(), Mode::Region(_)) {
        return Some(3);
    }
    static ORDINAL: OnceLock<Option<usize>> = OnceLock::new();
    *ORDINAL.get_or_init(|| {
        let Some(value) = std::env::var_os("VICTORY_DLSS_CAPTURE_THIRD_ORDINAL") else { return Some(3) };
        let ordinal = value.to_str().and_then(|value| value.trim().parse::<usize>().ok())
            .filter(|value| (1..=3).contains(value));
        if ordinal.is_none() {
            tracing::warn!("G-buffer region: VICTORY_DLSS_CAPTURE_THIRD_ORDINAL must be 1, 2 or 3");
        }
        ordinal
    })
}

pub(crate) fn cbv_mesh_pipeline(pipeline: &crate::pipeline::host::HostPipeline) -> bool {
    pipeline.mesh && [CBV_MESH, CBV_PIXEL]
        .into_iter()
        .all(|hash| pipeline.stages.iter().any(|stage| stage.shader.hash.as_str() == hash))
}

pub(crate) fn cbv_sample(pipeline: &crate::pipeline::host::HostPipeline, targets: &[usize]) -> Option<CbvSample> {
    if !cbv_enabled() || !cbv_mesh_pipeline(pipeline) {
        return None;
    }
    let near_present = crate::queue::presented();
    let frames = match Mode::from_env() {
        Mode::Region(region) => region.frames,
        _ => BURST,
    };
    let burst = {
        let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if !selection.active(near_present) || selection.cbv_draws >= frames * CBV_DRAWS_PER_PRESENT {
            return None;
        }
        if selection.cbv_present.0 != near_present {
            selection.cbv_present = (near_present, 0);
        }
        if selection.cbv_present.1 >= CBV_DRAWS_PER_PRESENT {
            return None;
        }
        selection.cbv_present.1 += 1;
        selection.cbv_draws += 1;
        selection.bursts
    };
    let rt1 = crate::resource::host_copy(*targets.get(1)? as This)?;
    Some(CbvSample {
        burst,
        draw_order: CAPTURE_ORDER.fetch_add(1, Relaxed) + 1,
        near_present,
        rt1_serial: rt1.serial,
        bindings: Vec::new(),
        skin_banks: Vec::new(),
        early_rt0_serial: None,
        native_mesh_indirect: false,
    })
}

impl CbvSample {
    pub(crate) fn skin_bank(&mut self, bank: SkinBank) {
        self.skin_banks.push(bank);
    }

    pub(crate) fn note_early_rtvs(&mut self, [rt0, rt1]: [u64; 2]) {
        if self.rt1_serial == rt1 {
            self.early_rt0_serial = Some(rt0);
        }
    }

    pub(crate) fn note_native_mesh_indirect(&mut self) {
        self.native_mesh_indirect = true;
    }

    pub(crate) fn matches_early_rtv(&self, burst: usize, near_present: u64, [rt0, rt1]: [u64; 2]) -> bool {
        self.burst == burst && self.near_present == near_present
            && self.early_rt0_serial == Some(rt0) && self.rt1_serial == rt1
    }

    pub(crate) fn binding(&mut self, stage: &'static str, root: u8, offset_dwords: u32, src: u64, len: u32) {
        let binding = BoundCbv { stage, root, offset_dwords, src, len };
        if !self.bindings.contains(&binding) {
            self.bindings.push(binding);
        }
    }

    pub(crate) fn overlaps(&self, src: usize, len: usize) -> bool {
        let src = src as u64;
        let end = src.saturating_add(len as u64);
        src < end
            && self.bindings.iter().any(|b| {
                b.len != 0 && b.src < end && src < b.src.saturating_add(u64::from(b.len))
            })
    }

    pub(crate) fn submitted(&self, order: Submission) {
        use std::fmt::Write as _;
        let mut bindings = String::new();
        for binding in &self.bindings {
            if !bindings.is_empty() {
                bindings.push(',');
            }
            let _ = write!(
                bindings,
                "{}:r{}+{}={:#x}+{:#x}",
                binding.stage, binding.root, binding.offset_dwords, binding.src, binding.len
            );
        }
        tracing::info!(
            mesh = CBV_MESH,
            pixel = CBV_PIXEL,
            burst = self.burst,
            draw_order = self.draw_order,
            near_present = self.near_present,
            rt1_serial = self.rt1_serial,
            queue = format_args!("{:#x}", order.queue),
            submission = order.number,
            list = order.list,
            bindings = %bindings,
            "G-buffer CBV capture: draw bindings"
        );
        for bank in &self.skin_banks {
            let guest = bank.guest_range.map(|(base, len)| format!("{base:#x}+{len:#x}"));
            let host = bank.host_buffer.map(|(va, len)| format!("{va:#x}+{len:#x}"));
            let shadow = bank.shadow.map(|(id, carded, written, stores_kept)| {
                format!("{id} carded={carded} written={written} stores_kept={stores_kept}")
            });
            let mut words = String::new();
            for &(offset, value) in &bank.guest_words {
                let _ = write!(words, "{offset:#x}={value:08x?} ");
            }
            tracing::info!(
                burst = self.burst,
                draw_order = self.draw_order,
                near_present = self.near_present,
                queue = format_args!("{:#x}", order.queue),
                submission = order.number,
                list = order.list,
                bank = bank.bank,
                root = bank.root,
                heap_id = bank.heap_id,
                slot = bank.index,
                guest_slot = bank.guest_index,
                ?guest,
                ?host,
                ?shadow,
                guest_words_at_recording = %words.trim_end(),
                "G-buffer skin capture: mesh buffer binding"
            );
        }
    }

    pub(crate) fn selected_slots(&self, order: Submission, list_address: usize, slots: &[SelectedCbvSlot]) {
        use std::fmt::Write as _;
        let mut selected = String::new();
        let mut matches = 0;
        let mut exact = 0;
        for slot in slots.iter().filter(|s| s.list_address == list_address && self.overlaps(s.guest_src, s.len)) {
            let same = self.bindings.iter().any(|b| b.src == slot.guest_src as u64 && b.len as usize == slot.len);
            matches += 1;
            exact += usize::from(same);
            if !selected.is_empty() {
                selected.push(',');
            }
            let _ = write!(
                selected,
                "{}:step{}/slot{}={:#x}+{:#x}@{:#x}",
                if same { "exact" } else { "overlap" }, slot.step, slot.slot, slot.guest_src, slot.len, slot.gpu_src
            );
        }
        tracing::info!(
            burst = self.burst,
            draw_order = self.draw_order,
            near_present = self.near_present,
            rt1_serial = self.rt1_serial,
            queue = format_args!("{:#x}", order.queue),
            submission = order.number,
            list = order.list,
            matches,
            exact,
            slots = %selected,
            "G-buffer CBV capture: GPU slot selection"
        );
    }
}

pub(crate) struct EarlyRt1Mark {
    pub(crate) burst: usize,
    pub(crate) near_present: u64,
    pub(crate) rt0_serial: u64,
    pub(crate) rt1_serial: u64,
    pub(crate) draw_orders: [u64; 3],
    pub(crate) all_native: bool,
}

pub(crate) fn early_rt1_mark(samples: &[CbvSample]) -> Option<EarlyRt1Mark> {
    let [first, second, third] = samples else { return None };
    let rt0_serial = first.early_rt0_serial?;
    let serials = [rt0_serial, first.rt1_serial];
    if [second, third].iter().any(|sample| !sample.matches_early_rtv(first.burst, first.near_present, serials)) {
        return None;
    }
    Some(EarlyRt1Mark {
        burst: first.burst,
        near_present: first.near_present,
        rt0_serial,
        rt1_serial: first.rt1_serial,
        draw_orders: [first.draw_order, second.draw_order, third.draw_order],
        all_native: [first, second, third].iter().all(|sample| sample.native_mesh_indirect),
    })
}

pub(crate) fn copy_early_rt1_at_close(list: &HostList) {
    if !early_rt1_enabled() {
        return;
    }
    let Some((mark, target)) = list.early_rt1_at_close() else { return };
    if target.aliased_rt.is_some() || target.tiled.is_some() {
        return;
    }
    let texture = &target.texture;
    // SAFETY: the list's local state table holds this live texture.
    let desc = unsafe { texture.GetDesc() };
    if desc.Format != DXGI_FORMAT_R8G8B8A8_UNORM || desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || !desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)
        || desc.SampleDesc.Count != 1 || desc.MipLevels != 1 || desc.DepthOrArraySize != 1
        || !(1..=3840).contains(&desc.Width) || !(1..=2160).contains(&desc.Height)
    {
        return;
    }
    {
        let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if selection.bursts != mark.burst || selection.remaining == 0 || selection.early_rt1_copies >= EARLY_RT1_LIMIT {
            return;
        }
        selection.early_rt1_copies += 1;
    }
    // The local state was checked after flushing pending draws. The original
    // close epilogue sees the same render-target state when it resumes.
    let (rtv, copy) = (D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
    unsafe { crate::barstat::rb(&list.list, &[crate::host::transition(texture, rtv, copy)]) };
    let readback = copy_source(list, texture, 4);
    unsafe { crate::barstat::rb(&list.list, &[crate::host::transition(texture, copy, rtv)]) };
    if let Some(readback) = readback {
        list.keep_gbuffer_pre_resolve(PreResolveSample {
            consumer: &EARLY_RT1_CONSUMER,
            targets: GBufferTargets {
                serials: [mark.rt0_serial, mark.rt1_serial], depth_serial: None, shader: CBV_PIXEL,
            },
            burst: mark.burst,
            capture_order: CAPTURE_ORDER.fetch_add(1, Relaxed) + 1,
            near_present: mark.near_present.saturating_add(1),
            submission: None,
            draw_orders: Some(mark.draw_orders),
            readback,
        });
    }
}

pub(crate) struct ThirdDrawPrefix {
    pub(crate) burst: usize,
    pub(crate) near_present: u64,
    pub(crate) ordinal: usize,
    pub(crate) previous_serials: Option<[u64; 2]>,
    pub(crate) previous_orders: [u64; 2],
}

pub(crate) fn third_draw_prefix(samples: &[CbvSample], ordinal: usize) -> Option<ThirdDrawPrefix> {
    let (first, second) = match (ordinal, samples) {
        (1, []) => {
            let near_present = crate::queue::presented();
            let selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
            if selection.third_windows.is_empty() || !selection.active(near_present) {
                return None;
            }
            return Some(ThirdDrawPrefix {
                burst: selection.bursts, near_present, ordinal, previous_serials: None, previous_orders: [0; 2],
            });
        }
        (2, [first]) => (first, None),
        (3, [first, second]) => (first, Some(second)),
        _ => return None,
    };
    let serials = [first.early_rt0_serial?, first.rt1_serial];
    if !first.native_mesh_indirect || second.is_some_and(|second| {
        !second.native_mesh_indirect || !second.matches_early_rtv(first.burst, first.near_present, serials)
    }) {
        return None;
    }
    Some(ThirdDrawPrefix {
        burst: first.burst,
        near_present: first.near_present,
        ordinal,
        previous_serials: Some(serials),
        previous_orders: [first.draw_order, second.map_or(0, |sample| sample.draw_order)],
    })
}

impl ThirdDrawPrefix {
    pub(crate) fn matches_mark(&self, mark: &EarlyRt1Mark, serials: [u64; 2], draw_order: u64) -> bool {
        let preceding = self.ordinal - 1;
        mark.draw_orders[preceding] == draw_order
            && mark.draw_orders[..preceding] == self.previous_orders[..preceding]
            && (self.ordinal == 3 || mark.all_native)
            && mark.burst == self.burst && mark.near_present == self.near_present
            && [mark.rt0_serial, mark.rt1_serial] == serials
    }
}

/// Shape and addresses of the actual D3D12 call. Scratch record contents
/// are produced by a GPU clamp and are not represented by these CPU values.
pub(crate) struct ThirdDrawArguments {
    pub(crate) max_count: u32,
    pub(crate) stride: u32,
    pub(crate) scratch_step: u32,
    pub(crate) offset: u64,
    pub(crate) gpu_va: u64,
    pub(crate) counter: Option<(u64, u64)>,
    pub(crate) guest: u64,
    pub(crate) guest_count: Option<u64>,
    pub(crate) clamped: bool,
    pub(crate) view_heap_id: u64,
}
