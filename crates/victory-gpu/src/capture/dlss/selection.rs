use super::*;

pub(crate) const BURST: usize = 48;
pub(crate) const DEPTH_CONSUMER: &str = "54bcc8478432ba15";
pub(crate) const CBV_MESH: &str = "5bd95fdec765c0d6";
pub(crate) const CBV_PIXEL: &str = "398971d1222d8f95";
pub(crate) const CBV_DRAWS_PER_PRESENT: usize = 16;
pub(crate) const EARLY_RT1_LIMIT: usize = 24;
pub(crate) const THIRD_DRAW_LIMIT: usize = 12;
pub(crate) const THIRD_DRAW_BYTES_LIMIT: u64 = 64 * 1024 * 1024;
pub(crate) const THIRD_REGION_BYTES_LIMIT: u64 = 256 * 1024 * 1024;
pub(crate) const THIRD_CAPTURE_FRAMES: usize = 600;
pub(crate) const THIRD_CAPTURE_MAX_FRAMES: usize = 1800;
pub(crate) const SHADER_READ: D3D12_RESOURCE_STATES =
    D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0 | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0);

#[derive(Clone, Copy)]
pub(crate) struct ThirdRegion {
    pub(crate) bounds: [u32; 4],
    pub(crate) frames: usize,
}

pub(crate) fn requested_frames(frames: Option<&str>) -> Option<usize> {
    let frames = match frames {
        Some(frames) => frames.trim().parse::<usize>().ok()?,
        None => THIRD_CAPTURE_FRAMES,
    };
    (frames != 0).then_some(frames.min(THIRD_CAPTURE_MAX_FRAMES))
}

impl ThirdRegion {
    pub(crate) fn parse(region: &str, frames: Option<&str>, arguments: bool) -> Option<Self> {
        let mut coordinates = region.split(',');
        let [Some(x0), Some(y0), Some(x1), Some(y1)] = std::array::from_fn(|_| coordinates.next()?.trim().parse::<u32>().ok())
            else { return None };
        if coordinates.next().is_some() || x0 >= x1 || y0 >= y1 || x1 > 3840 || y1 > 2160 {
            return None;
        }
        let budget_frames = (THIRD_REGION_BYTES_LIMIT / third_region_bytes(x1 - x0, y1 - y0, arguments)) as usize;
        let frames = requested_frames(frames)?.min(budget_frames);
        (frames != 0).then_some(Self { bounds: [x0, y0, x1, y1], frames })
    }

    pub(crate) fn fits(self, [width, height]: [u32; 2]) -> bool {
        self.bounds[2] <= width && self.bounds[3] <= height
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    Full,
    Region(ThirdRegion),
    SlotsOnly(usize),
    Invalid,
}

impl Mode {
    pub(crate) fn from_env() -> Self {
        static MODE: OnceLock<Mode> = OnceLock::new();
        *MODE.get_or_init(|| {
            let region = std::env::var_os("VICTORY_DLSS_CAPTURE_THIRD_REGION");
            let slots_only = slots::only();
            if !slots_only && region.is_none() {
                return Self::Full;
            }
            let frames = std::env::var_os("VICTORY_DLSS_CAPTURE_THIRD_FRAMES");
            let frames = frames.as_deref().map(|value| value.to_str().unwrap_or_default());
            if slots_only {
                if let Some(frames) = requested_frames(frames) {
                    return Self::SlotsOnly(frames);
                }
                tracing::warn!("G-buffer slot history: expected a positive frame count");
                return Self::Invalid;
            }
            let parsed = region.as_deref().and_then(|region| region.to_str()).and_then(|region| {
                ThirdRegion::parse(region, frames, third_args_enabled())
            });
            if let Some(region) = parsed {
                return Self::Region(region);
            }
            tracing::warn!("G-buffer third draw region: expected x0,y0,x1,y1 and a positive frame count");
            Self::Invalid
        })
    }
}

/// Four RGBA8 readbacks with one aligned row footprint each.
pub(crate) fn third_draw_bytes(width: u32, height: u32) -> u64 {
    4 * u64::from(super::super::rgba8_readback_pitch(width)) * u64::from(height)
}

pub(crate) fn third_region_bytes(width: u32, height: u32, arguments: bool) -> u64 {
    third_draw_bytes(width, height) + u64::from(arguments) * MESH_ARGUMENT_BYTES as u64
}

pub(crate) fn third_args_enabled() -> bool {
    static ARGUMENTS: OnceLock<bool> = OnceLock::new();
    *ARGUMENTS.get_or_init(|| crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER_THIRD_ARGS"))
}

pub(crate) struct Selection {
    pub(crate) next_poll: Option<Instant>,
    pub(crate) bursts: usize,
    pub(crate) remaining: usize,
    pub(crate) gbuffer_copies: usize,
    pub(crate) gbuffer_depths: usize,
    pub(crate) gbuffer_pre_resolves: usize,
    pub(crate) early_rt1_copies: usize,
    pub(crate) third_draw_copies: usize,
    pub(crate) third_draw_bytes: u64,
    pub(crate) third_draw_present: u64,
    pub(crate) third_windows: Vec<[u64; 2]>,
    pub(crate) cbv_draws: usize,
    pub(crate) cbv_present: (u64, usize),
}

pub(crate) static SELECTION: Mutex<Selection> = Mutex::new(Selection::new());
pub(crate) static CAPTURE_ORDER: AtomicU64 = AtomicU64::new(0);
pub(crate) static PRESENT_LOG_UNTIL: AtomicU64 = AtomicU64::new(0);

pub(crate) fn folder() -> Option<&'static Path> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| std::env::var_os("VICTORY_DLSS_CAPTURE").map(PathBuf::from)).as_deref()
}

impl Selection {
    pub(crate) const fn new() -> Self {
        Self {
            next_poll: None,
            bursts: 0,
            remaining: 0,
            gbuffer_copies: 0,
            gbuffer_depths: 0,
            gbuffer_pre_resolves: 0,
            early_rt1_copies: 0,
            third_draw_copies: 0,
            third_draw_bytes: 0,
            third_draw_present: 0,
            third_windows: Vec::new(),
            cbv_draws: 0,
            cbv_present: (0, 0),
        }
    }

    pub(crate) fn requested(&mut self, folder: &Path) -> bool {
        let now = Instant::now();
        if self.bursts >= 2 || self.next_poll.is_some_and(|due| now < due) {
            return false;
        }
        self.next_poll = Some(now + Duration::from_millis(250));
        match std::fs::remove_file(folder.join("dlss.request")) {
            Ok(()) => {
                self.bursts += 1;
                self.gbuffer_copies = 0;
                self.gbuffer_depths = 0;
                self.gbuffer_pre_resolves = 0;
                self.early_rt1_copies = 0;
                self.third_draw_copies = 0;
                self.third_draw_bytes = 0;
                self.third_draw_present = 0;
                self.cbv_draws = 0;
                self.cbv_present = (0, 0);
                true
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                tracing::warn!(%error, "DLSS capture: could not consume dlss.request");
                false
            }
        }
    }

    pub(crate) fn active(&self, near_present: u64) -> bool {
        self.third_windows.last().map_or(self.remaining != 0, |&[first, last]| {
            (first..=last).contains(&near_present.saturating_add(1))
        })
    }
}

pub(crate) fn poll_capture_window(presented: u64) {
    slots::close_after(presented);
    let (frames, region) = match Mode::from_env() {
        Mode::Region(region) if third_draw_enabled() => (region.frames, Some(region.bounds)),
        Mode::SlotsOnly(frames) => (frames, None),
        _ => return,
    };
    let Some(folder) = folder() else { return };
    let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
    if selection.third_windows.last().is_some_and(|&[_, last]| presented < last) || !selection.requested(folder) {
        return;
    }
    let first_present = presented.saturating_add(1);
    let last_present = presented.saturating_add(frames as u64);
    selection.third_windows.push([first_present, last_present]);
    slots::begin(folder, selection.bursts, first_present, last_present);
    if let Some(region) = region {
        tracing::info!(
            burst = selection.bursts, frames, first_present, last_present, region = ?region,
            bytes_limit = THIRD_REGION_BYTES_LIMIT, "G-buffer third draw region: burst requested"
        );
    } else {
        tracing::info!(burst = selection.bursts, frames, first_present, last_present, "G-buffer slot history: burst requested");
    }
}

pub(crate) fn claim() -> bool {
    let Some(folder) = folder() else { return false };
    if !matches!(Mode::from_env(), Mode::Full) {
        return false;
    }
    let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
    if selection.remaining == 0 {
        if !selection.requested(folder) {
            return false;
        }
        selection.remaining = BURST;
        tracing::info!(frames = BURST, "DLSS capture: burst requested");
    }
    selection.remaining -= 1;
    if gbuffer_enabled() || dlss_depth_enabled() {
        PRESENT_LOG_UNTIL.fetch_max(crate::queue::presented().saturating_add(4), Relaxed);
    }
    true
}

pub(crate) struct Readback {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    pub(crate) bytes_per_pixel: usize,
}

pub(crate) fn copy(list: &HostList, title: This, texture: &ID3D12Resource, state: u32) -> Option<Readback> {
    // SAFETY: a live texture whose state this open list already tracks.
    let desc = unsafe { texture.GetDesc() };
    if desc.Format != DXGI_FORMAT_R16G16B16A16_FLOAT || desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || desc.SampleDesc.Count != 1 || desc.Width > 3840 || desc.Height > 2160
    {
        tracing::warn!(format = desc.Format.0, width = desc.Width, height = desc.Height, "DLSS capture: unsupported texture");
        return None;
    }
    crate::list::ensure_state(list, title, D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32);
    let copied = copy_source(list, texture, 8);
    crate::list::ensure_state(list, title, state);
    copied
}

/// The caller has already made this subresource a copy source.
pub(crate) fn copy_source(list: &HostList, texture: &ID3D12Resource, bytes_per_pixel: usize) -> Option<Readback> {
    let host = crate::host::host_made()?;
    let (buffer, footprint) = super::super::read_back(&host.device, &list.list, texture)?;
    // The copy runs even if the other texture or the evaluation fails.
    list.keep(&buffer);
    Some(Readback { buffer, footprint, bytes_per_pixel })
}

pub(crate) fn dlss_depth_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| crate::switch::on("VICTORY_DLSS_CAPTURE_DEPTH"))
}

/// The caller has prepared the exact texture and state it will tag for DLSS.
pub(crate) fn copy_dlss_depth(list: &HostList, texture: &ID3D12Resource, state: u32) -> Option<Readback> {
    if !dlss_depth_enabled() {
        return None;
    }
    let copy = DepthFootprint::new(texture)
        .and_then(|footprint| footprint.copy(list, texture, D3D12_RESOURCE_STATES(state as i32)));
    if copy.is_none() {
        static WARNED: OnceLock<()> = OnceLock::new();
        WARNED.get_or_init(|| tracing::warn!("DLSS capture: the input depth plane could not be copied"));
    }
    copy
}

pub(crate) fn track_submissions() -> bool {
    gbuffer_enabled() || (folder().is_some() && dlss_depth_enabled())
}

pub(crate) fn gbuffer_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| folder().is_some() && match Mode::from_env() {
        Mode::Full => crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER"),
        Mode::Region(_) => true, // Keep submission ordering for the regional readbacks.
        Mode::SlotsOnly(_) | Mode::Invalid => false,
    })
}

pub(crate) fn full_gbuffer_enabled() -> bool {
    gbuffer_enabled() && matches!(Mode::from_env(), Mode::Full)
}

pub(crate) fn gbuffer_depth_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| full_gbuffer_enabled() && crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER_DEPTH"))
}

pub(crate) fn gbuffer_pre_resolve_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| full_gbuffer_enabled() && crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER_PRE_RESOLVE"))
}

pub(crate) struct ResolveConsumer {
    pub(crate) shader: &'static str,
    pub(crate) stage: &'static str,
    pub(crate) prefix: &'static str,
}

pub(crate) static EARLY_RT1_CONSUMER: ResolveConsumer = ResolveConsumer {
    shader: CBV_PIXEL,
    stage: "rt1_early_list_close",
    prefix: "gbuffer-early-rt1",
};

pub(crate) fn gbuffer_pre_resolve_consumer() -> &'static ResolveConsumer {
    static CONSUMER: OnceLock<ResolveConsumer> = OnceLock::new();
    CONSUMER.get_or_init(|| {
        let consumer = if crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER_BEFORE_FIXUP") {
            ResolveConsumer { shader: "565cc0b38920b229", stage: "rt1_before_gbuffer_fixup", prefix: "gbuffer-pre-resolve" }
        } else {
            ResolveConsumer { shader: DEPTH_CONSUMER, stage: "rt1_before_normal_unpack", prefix: "gbuffer-pre-resolve" }
        };
        tracing::info!(consumer = consumer.shader, stage = consumer.stage, "G-buffer pre-resolve capture: selected dispatch");
        consumer
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct GBufferTargets {
    pub(crate) serials: [u64; 2],
    pub(crate) depth_serial: Option<u64>,
    pub(crate) shader: &'static str,
}

pub(crate) static GBUFFER_TARGETS: Mutex<VecDeque<GBufferTargets>> = Mutex::new(VecDeque::new());

/// Identifies the source attachment slots by live host texture generation.
pub(crate) fn note_skin_targets(pipeline: &crate::pipeline::host::HostPipeline, targets: &[usize], depth: This) {
    if !full_gbuffer_enabled() || targets.len() != 6 {
        return;
    }
    let Some(shader) = pipeline.stages.iter().find_map(|stage| match stage.shader.hash.as_str() {
        "7fe75645c406cac6" => Some("7fe75645c406cac6"),
        "d6283d4ead06a3ef" => Some("d6283d4ead06a3ef"),
        _ => None,
    }) else {
        return;
    };
    let [Some(rt0), Some(rt1)] = [targets[0], targets[1]].map(|r| crate::resource::host_copy(r as This)) else {
        return;
    };
    let depth_serial = if gbuffer_depth_enabled() && !depth.is_null() {
        crate::resource::host_copy(depth).map(|copy| copy.serial)
    } else {
        None
    };
    let pair = GBufferTargets { serials: [rt0.serial, rt1.serial], depth_serial, shader };
    let mut known = GBUFFER_TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    if known.back() == Some(&pair) {
        return;
    }
    known.retain(|other| other.serials != pair.serials);
    if known.len() == 8 {
        known.pop_front();
    }
    known.push_back(pair);
}
