//! Paired linear RGBA16F colours on the DLSS list, immediately before and
//! after evaluation. Set `VICTORY_DLSS_CAPTURE` to an existing folder and
//! create `dlss.request` there after reaching the scene. The next 48 DLSS
//! evaluations are selected, with at most two bursts per process.
//! `VICTORY_DLSS_CAPTURE_DEPTH=1` adds the DLSS input's D32S8 depth plane
//! to the same colour pair. It does not depend on a title G-buffer pass.
//! `VICTORY_DLSS_CAPTURE_GBUFFER=1` also saves the first two matching skin
//! render targets at the title's intermediate whole-texture copies.
//! `VICTORY_DLSS_CAPTURE_GBUFFER_DEPTH=1` adds their depth plane after the
//! first depth consumer's existing transition to shader read.
//! `VICTORY_DLSS_CAPTURE_GBUFFER_PRE_RESOLVE=1` adds the bound RT1 contents
//! immediately before the first normal-unpacking dispatch.
//! With `VICTORY_DLSS_CAPTURE_GBUFFER_BEFORE_FIXUP=1`, that RT1 snapshot
//! is taken before the earlier stencil-gated G-buffer fixup instead.
//! `VICTORY_DLSS_CAPTURE_GBUFFER_CBV=1` logs the guest table CBVs of the
//! selected mesh/pixel pipeline during these bursts, without a GPU readback.
//! With that trace on, `VICTORY_DLSS_CAPTURE_GBUFFER_EARLY_RT1=1` also
//! captures RT1 at the close of a list with three matching draws.
//! `VICTORY_DLSS_CAPTURE_GBUFFER_THIRD_DRAW=1` brackets the third native
//! mesh ExecuteIndirect with RT0 and RT1 snapshots in the same window.
//! `VICTORY_DLSS_CAPTURE_THIRD_REGION=x0,y0,x1,y1` instead selects just
//! those four RGBA8 slices, with exclusive right and bottom coordinates.
//! The request starts at the next title Present;
//! `VICTORY_DLSS_CAPTURE_THIRD_FRAMES` defaults to 600, within the copy budget.
//! `VICTORY_DLSS_CAPTURE_THIRD_ORDINAL=1|2|3` chooses which native call to
//! bracket in a region. The default is 3.
//! `VICTORY_DLSS_CAPTURE_THIRD_SLOT_HISTORY=1` also saves the bound view
//! heap's ID and a bounded journal of title texture-slot changes.
//! Use `VICTORY_DLSS_CAPTURE_THIRD_SLOT_HISTORY=only` to open a bounded
//! journal at the next title Present without any DLSS or G-buffer readbacks.
//! `VICTORY_DIAG_EARLY_SKIN_DEPTH_ALWAYS=1` uses the depth-ALWAYS PSO for
//! that captured call when it normally uses GREATER_EQUAL.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
    DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
    DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
    DXGI_FORMAT_R16G16B16A16_FLOAT,
};

use crate::host::HostList;
use crate::object::This;
use crate::resource::HostTexture;

pub(crate) mod slots;

const BURST: usize = 48;
const DEPTH_CONSUMER: &str = "54bcc8478432ba15";
pub(crate) const CBV_MESH: &str = "5bd95fdec765c0d6";
pub(crate) const CBV_PIXEL: &str = "398971d1222d8f95";
const CBV_DRAWS_PER_PRESENT: usize = 16;
const EARLY_RT1_LIMIT: usize = 24;
const THIRD_DRAW_LIMIT: usize = 12;
const THIRD_DRAW_BYTES_LIMIT: u64 = 64 * 1024 * 1024;
const THIRD_REGION_BYTES_LIMIT: u64 = 256 * 1024 * 1024;
const THIRD_CAPTURE_FRAMES: usize = 600;
const THIRD_CAPTURE_MAX_FRAMES: usize = 1800;
const SHADER_READ: D3D12_RESOURCE_STATES =
    D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0 | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0);

#[derive(Clone, Copy)]
struct ThirdRegion {
    bounds: [u32; 4],
    frames: usize,
}

fn requested_frames(frames: Option<&str>) -> Option<usize> {
    let frames = match frames {
        Some(frames) => frames.trim().parse::<usize>().ok()?,
        None => THIRD_CAPTURE_FRAMES,
    };
    (frames != 0).then_some(frames.min(THIRD_CAPTURE_MAX_FRAMES))
}

impl ThirdRegion {
    fn parse(region: &str, frames: Option<&str>, arguments: bool) -> Option<Self> {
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

    fn fits(self, [width, height]: [u32; 2]) -> bool {
        self.bounds[2] <= width && self.bounds[3] <= height
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Full,
    Region(ThirdRegion),
    SlotsOnly(usize),
    Invalid,
}

impl Mode {
    fn from_env() -> Self {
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
fn third_draw_bytes(width: u32, height: u32) -> u64 {
    4 * u64::from(super::rgba8_readback_pitch(width)) * u64::from(height)
}

fn third_region_bytes(width: u32, height: u32, arguments: bool) -> u64 {
    third_draw_bytes(width, height) + u64::from(arguments) * MESH_ARGUMENT_BYTES as u64
}

fn third_args_enabled() -> bool {
    static ARGUMENTS: OnceLock<bool> = OnceLock::new();
    *ARGUMENTS.get_or_init(|| crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER_THIRD_ARGS"))
}

struct Selection {
    next_poll: Option<Instant>,
    bursts: usize,
    remaining: usize,
    gbuffer_copies: usize,
    gbuffer_depths: usize,
    gbuffer_pre_resolves: usize,
    early_rt1_copies: usize,
    third_draw_copies: usize,
    third_draw_bytes: u64,
    third_draw_present: u64,
    third_windows: Vec<[u64; 2]>,
    cbv_draws: usize,
    cbv_present: (u64, usize),
}

static SELECTION: Mutex<Selection> = Mutex::new(Selection::new());
static CAPTURE_ORDER: AtomicU64 = AtomicU64::new(0);
static PRESENT_LOG_UNTIL: AtomicU64 = AtomicU64::new(0);

fn folder() -> Option<&'static Path> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| std::env::var_os("VICTORY_DLSS_CAPTURE").map(PathBuf::from)).as_deref()
}

impl Selection {
    const fn new() -> Self {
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

    fn requested(&mut self, folder: &Path) -> bool {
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

    fn active(&self, near_present: u64) -> bool {
        self.third_windows.last().map_or(self.remaining != 0, |&[first, last]| {
            (first..=last).contains(&near_present.saturating_add(1))
        })
    }
}

pub(super) fn poll_capture_window(presented: u64) {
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
    buffer: ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    bytes_per_pixel: usize,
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
fn copy_source(list: &HostList, texture: &ID3D12Resource, bytes_per_pixel: usize) -> Option<Readback> {
    let host = crate::host::host_made()?;
    let (buffer, footprint) = super::read_back(&host.device, &list.list, texture)?;
    // The copy runs even if the other texture or the evaluation fails.
    list.keep(&buffer);
    Some(Readback { buffer, footprint, bytes_per_pixel })
}

fn dlss_depth_enabled() -> bool {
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

fn gbuffer_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| folder().is_some() && match Mode::from_env() {
        Mode::Full => crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER"),
        Mode::Region(_) => true, // Keep submission ordering for the regional readbacks.
        Mode::SlotsOnly(_) | Mode::Invalid => false,
    })
}

fn full_gbuffer_enabled() -> bool {
    gbuffer_enabled() && matches!(Mode::from_env(), Mode::Full)
}

fn gbuffer_depth_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| full_gbuffer_enabled() && crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER_DEPTH"))
}

fn gbuffer_pre_resolve_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| full_gbuffer_enabled() && crate::switch::on("VICTORY_DLSS_CAPTURE_GBUFFER_PRE_RESOLVE"))
}

struct ResolveConsumer {
    shader: &'static str,
    stage: &'static str,
    prefix: &'static str,
}

static EARLY_RT1_CONSUMER: ResolveConsumer = ResolveConsumer {
    shader: CBV_PIXEL,
    stage: "rt1_early_list_close",
    prefix: "gbuffer-early-rt1",
};

fn gbuffer_pre_resolve_consumer() -> &'static ResolveConsumer {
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
struct GBufferTargets {
    serials: [u64; 2],
    depth_serial: Option<u64>,
    shader: &'static str,
}

static GBUFFER_TARGETS: Mutex<VecDeque<GBufferTargets>> = Mutex::new(VecDeque::new());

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

#[derive(PartialEq, Eq)]
struct BoundCbv {
    stage: &'static str,
    root: u8,
    offset_dwords: u32,
    src: u64,
    len: u32,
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
    burst: usize,
    draw_order: u64,
    near_present: u64,
    rt1_serial: u64,
    bindings: Vec<BoundCbv>,
    skin_banks: Vec<SkinBank>,
    early_rt0_serial: Option<u64>,
    native_mesh_indirect: bool,
}

pub(crate) struct SelectedCbvSlot {
    pub(crate) list_address: usize,
    pub(crate) step: usize,
    pub(crate) slot: u32,
    pub(crate) guest_src: usize,
    pub(crate) len: usize,
    pub(crate) gpu_src: usize,
}

fn cbv_enabled() -> bool {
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

    fn matches_early_rtv(&self, burst: usize, near_present: u64, [rt0, rt1]: [u64; 2]) -> bool {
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
    burst: usize,
    near_present: u64,
    rt0_serial: u64,
    pub(crate) rt1_serial: u64,
    draw_orders: [u64; 3],
    all_native: bool,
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
    burst: usize,
    near_present: u64,
    ordinal: usize,
    previous_serials: Option<[u64; 2]>,
    previous_orders: [u64; 2],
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
    fn matches_mark(&self, mark: &EarlyRt1Mark, serials: [u64; 2], draw_order: u64) -> bool {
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

#[derive(Clone, Copy)]
struct ThirdRegionSample {
    bounds: [u32; 4],
    source: [u32; 2],
    presents: [u64; 2],
}

pub(crate) struct ThirdDrawSample {
    prefix: ThirdDrawPrefix,
    serials: [u64; 2],
    targets: [Arc<HostTexture>; 2],
    resource_formats: [i32; 2],
    view_formats: [i32; 2],
    region: Option<ThirdRegionSample>,
    arguments: ThirdDrawArguments,
    before: [Readback; 2],
    before_order: u64,
    after: Option<[Readback; 2]>,
    native_order: u64,
    after_order: u64,
    depth_always: bool,
    argument_readback: Option<Result<(ID3D12Resource, u64), &'static str>>,
    draw_order: Option<u64>,
    submission: Option<(Submission, [u64; 3])>,
}

fn copy_rtv_pair(list: &HostList, targets: &[Arc<HostTexture>; 2], region: Option<ThirdRegionSample>) -> Option<[Readback; 2]> {
    let textures = targets.each_ref().map(|target| &target.texture);
    let (rtv, copy) = (D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
    // Both targets are whole, locally tracked RTV subresources. The native
    // draw sees the original bindings and states once the copies are recorded.
    unsafe { crate::barstat::rb(&list.list, &textures.map(|t| crate::host::transition(t, rtv, copy))) };
    let [rt0, rt1] = textures.map(|texture| {
        if let Some(region) = region {
            let (buffer, footprint) = super::read_back_rgba8_region(&list.list, texture, region.bounds)?;
            list.keep(&buffer);
            Some(Readback { buffer, footprint, bytes_per_pixel: 4 })
        } else {
            copy_source(list, texture, 4)
        }
    });
    unsafe { crate::barstat::rb(&list.list, &textures.map(|t| crate::host::transition(t, copy, rtv))) };
    Some([rt0?, rt1?])
}

pub(crate) fn copy_before_third_draw(
    list: &HostList,
    prefix: ThirdDrawPrefix,
    targets: [Arc<HostTexture>; 2],
    views: [Option<i32>; 2],
    arguments: ThirdDrawArguments,
) -> Option<Box<ThirdDrawSample>> {
    let rtv = D3D12_RESOURCE_STATE_RENDER_TARGET.0 as u32;
    let serials = targets.each_ref().map(|texture| texture.serial);
    if prefix.previous_serials.is_some_and(|previous| previous != serials)
        || prefix.near_present != crate::queue::presented()
        || targets.iter().any(|target| {
            target.aliased_rt.is_some() || target.tiled.is_some() || list.recorded_texture_state(target) != Some(rtv)
        })
    {
        return None;
    }
    // SAFETY: the two live references are held by this list's state table.
    let desc = targets.each_ref().map(|target| unsafe { target.texture.GetDesc() });
    let [rt0, rt1] = desc;
    if !matches!(rt0.Format, DXGI_FORMAT_R8G8B8A8_TYPELESS | DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB)
        || rt1.Format != DXGI_FORMAT_R8G8B8A8_UNORM || rt0.Width != rt1.Width || rt0.Height != rt1.Height
        || !(1..=3840).contains(&rt0.Width) || !(1..=2160).contains(&rt0.Height)
        || desc.iter().any(|d| {
            d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || d.SampleDesc.Count != 1 || d.MipLevels != 1
                || d.DepthOrArraySize != 1 || !d.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)
        })
    {
        return None;
    }
    let resource_formats = [rt0.Format.0, rt1.Format.0];
    let view_formats = std::array::from_fn(|i| views[i].unwrap_or(resource_formats[i]));
    if ![DXGI_FORMAT_R8G8B8A8_UNORM.0, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB.0].contains(&view_formats[0])
        || view_formats[1] != DXGI_FORMAT_R8G8B8A8_UNORM.0
    {
        return None;
    }
    let source = [rt0.Width as u32, rt0.Height];
    let region = match Mode::from_env() {
        Mode::Full => None,
        Mode::SlotsOnly(_) | Mode::Invalid => return None,
        Mode::Region(region) => {
            if !region.fits(source) {
                static WARNED: OnceLock<()> = OnceLock::new();
                WARNED.get_or_init(|| {
                    tracing::warn!(region = ?region.bounds, ?source, "G-buffer third draw region: outside the render targets");
                });
                return None;
            }
            Some(region)
        }
    };
    let (bytes, limit, bytes_limit) = match region {
        Some(ThirdRegion { bounds: [x0, y0, x1, y1], frames }) =>
            (third_region_bytes(x1 - x0, y1 - y0, third_args_enabled()), frames, THIRD_REGION_BYTES_LIMIT),
        None => (third_draw_bytes(source[0], source[1]), THIRD_DRAW_LIMIT, THIRD_DRAW_BYTES_LIMIT),
    };
    let region = {
        let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if selection.bursts != prefix.burst || !selection.active(prefix.near_present) || selection.third_draw_copies >= limit
            || selection.third_draw_bytes + bytes > bytes_limit
        {
            return None;
        }
        let region = if let Some(region) = region {
            let present = prefix.near_present.saturating_add(1);
            if present <= selection.third_draw_present {
                return None;
            }
            let presents = *selection.third_windows.last()?;
            selection.third_draw_present = present;
            Some(ThirdRegionSample { bounds: region.bounds, source, presents })
        } else {
            None
        };
        selection.third_draw_copies += 1;
        selection.third_draw_bytes += bytes;
        region
    };
    let before = copy_rtv_pair(list, &targets, region)?;
    let before_order = CAPTURE_ORDER.fetch_add(1, Relaxed) + 1;
    Some(Box::new(ThirdDrawSample {
        prefix, serials, targets, resource_formats, view_formats, region, arguments, before, before_order,
        after: None, native_order: 0, after_order: 0, depth_always: false, argument_readback: None,
        draw_order: None, submission: None,
    }))
}

const MESH_ARGUMENT_BYTES: usize = 3 * size_of::<u32>();

fn copy_mesh_arguments(
    list: &HostList,
    source: &ID3D12Resource,
    batch_scratch: bool,
    args: &ThirdDrawArguments,
) -> Result<(ID3D12Resource, u64), &'static str> {
    let size = MESH_ARGUMENT_BYTES as u64;
    if args.max_count != 1 || args.stride != size as u32 || args.scratch_step < args.stride
        || args.counter.is_some() || !args.offset.is_multiple_of(4)
    {
        return Err("unsupported_shape");
    }
    let indirect = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;
    // The active batch owns its scratch and leaves it in INDIRECT_ARGUMENT.
    // A single or windowed clamp must have recorded that state for this buffer.
    if !batch_scratch && list.indirect_state(source) != indirect {
        return Err("unknown_state");
    }
    // SAFETY: the source is the still-live buffer used by ExecuteIndirect.
    let desc = unsafe { source.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER || !desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)
        || !args.offset.checked_add(size).is_some_and(|end| end <= desc.Width)
    {
        return Err("unsupported_buffer");
    }
    // SAFETY: the resource was confirmed to be a live buffer.
    let gpu_base = unsafe { source.GetGPUVirtualAddress() };
    if gpu_base == 0 || gpu_base.checked_add(args.offset) != Some(args.gpu_va) {
        return Err("mismatched_address");
    }
    let host = crate::host::host_made().ok_or("host_unavailable")?;
    let readback = host.read_back_buffer(size).ok_or("allocation_failed")?;
    list.keep(&readback);
    let copy = D3D12_RESOURCE_STATE_COPY_SOURCE;
    // SAFETY: an open list and in-bounds buffers. The scratch state is
    // restored before any subsequent clamp or ExecuteIndirect can use it.
    unsafe {
        crate::barstat::rb(&list.list, &[crate::host::transition(source, indirect, copy)]);
        list.list.CopyBufferRegion(&readback, 0, source, args.offset, size);
        crate::barstat::rb(&list.list, &[crate::host::transition(source, copy, indirect)]);
    }
    Ok((readback, CAPTURE_ORDER.fetch_add(1, Relaxed) + 1))
}

fn read_mesh_arguments(buffer: &ID3D12Resource) -> Option<[u8; MESH_ARGUMENT_BYTES]> {
    let mut bytes = [0; MESH_ARGUMENT_BYTES];
    let mut mapped = std::ptr::null_mut();
    let range = D3D12_RANGE { Begin: 0, End: bytes.len() };
    // SAFETY: called after the list fence; the buffer received exactly this
    // range, and it is kept alive through the copy and the map.
    unsafe {
        buffer.Map(0, Some(&range), Some(&mut mapped)).ok()?;
        if !mapped.is_null() {
            std::ptr::copy_nonoverlapping(mapped.cast::<u8>(), bytes.as_mut_ptr(), bytes.len());
        }
        buffer.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
    }
    (!mapped.is_null()).then_some(bytes)
}

impl ThirdDrawSample {
    pub(crate) fn is_third(&self) -> bool {
        self.prefix.ordinal == 3
    }

    /// Called after the witnessed ExecuteIndirect and any temporary PSO
    /// restoration, before recording further draw or dispatch work.
    pub(crate) fn copy_after(
        mut self: Box<Self>,
        list: &HostList,
        depth_always: bool,
        argument_buffer: &ID3D12Resource,
        batch_scratch: bool,
    ) -> Option<Box<Self>> {
        self.native_order = CAPTURE_ORDER.fetch_add(1, Relaxed) + 1;
        if third_args_enabled() {
            self.argument_readback = Some(copy_mesh_arguments(list, argument_buffer, batch_scratch, &self.arguments));
        }
        self.after = Some(copy_rtv_pair(list, &self.targets, self.region)?);
        self.after_order = CAPTURE_ORDER.fetch_add(1, Relaxed) + 1;
        self.depth_always = depth_always;
        Some(self)
    }

    /// Links the native call to the actual CBV sample made for this draw.
    pub(crate) fn confirmed(mut self: Box<Self>, sample: &CbvSample) -> Option<Box<Self>> {
        let prefix = &self.prefix;
        if !sample.native_mesh_indirect || !sample.matches_early_rtv(prefix.burst, prefix.near_present, self.serials) {
            return None;
        }
        self.draw_order = Some(sample.draw_order);
        Some(self)
    }

    pub(crate) fn submitted(&mut self, order: Submission, mark: Option<EarlyRt1Mark>) {
        if let (Some(mark), Some(draw_order)) = (mark, self.draw_order)
            && self.prefix.matches_mark(&mark, self.serials, draw_order)
        {
            self.submission = Some((order, mark.draw_orders));
        }
    }
}

pub(crate) struct GBufferSample {
    targets: GBufferTargets,
    burst: usize,
    capture_order: u64,
    near_present: u64,
    submission: Option<Submission>,
    readback: Readback,
}

pub(crate) struct DepthProbe {
    texture: Arc<HostTexture>,
    targets: GBufferTargets,
    burst: usize,
}

pub(crate) struct DepthSample {
    probe: DepthProbe,
    readback: Readback,
    source_format: i32,
    row_bytes: u64,
    capture_order: u64,
    near_present: u64,
    submission: Option<Submission>,
}

impl DepthSample {
    pub(crate) fn submitted(&mut self, submission: Submission) {
        self.submission = Some(submission);
    }
}

#[derive(Default)]
enum ResolveUav {
    #[default]
    None,
    Match(Arc<HostTexture>, GBufferTargets),
    Ambiguous,
}

struct ResolveScope {
    consumer: &'static ResolveConsumer,
    burst: usize,
    uav: ResolveUav,
}

thread_local! {
    static RESOLVE_SCOPE: RefCell<Option<ResolveScope>> = const { RefCell::new(None) };
}

pub(crate) struct ResolveBindings {
    previous: Option<ResolveScope>,
    active: bool,
}

impl Drop for ResolveBindings {
    fn drop(&mut self) {
        RESOLVE_SCOPE.with_borrow_mut(|scope| *scope = self.previous.take());
    }
}

/// Scope the UAV observations to this bind, including an inactive scope for
/// nested binds of other shaders. An early bind failure drops the observations.
pub(crate) fn resolve_bindings(pipeline: &crate::pipeline::host::HostPipeline, compute: bool) -> Option<ResolveBindings> {
    if !gbuffer_pre_resolve_enabled() {
        return None;
    }
    let consumer = gbuffer_pre_resolve_consumer();
    let scope = if compute && pipeline.stages.iter().any(|stage| stage.shader.hash == consumer.shader) {
        let selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        (selection.remaining > 0 && selection.gbuffer_pre_resolves < BURST)
            .then_some(ResolveScope { consumer, burst: selection.bursts, uav: ResolveUav::None })
    } else {
        None
    };
    let active = scope.is_some();
    let previous = RESOLVE_SCOPE.with_borrow_mut(|current| std::mem::replace(current, scope));
    Some(ResolveBindings { previous, active })
}

/// The descriptor binding prepared this exact texture as a UAV. Save only
/// a unique match to the RT1 serial registered by the skin draw.
pub(crate) fn resolve_uav(resource: This) {
    if !gbuffer_pre_resolve_enabled() {
        return;
    }
    RESOLVE_SCOPE.with_borrow_mut(|scope| {
        let Some(scope) = scope.as_mut() else { return };
        if matches!(scope.uav, ResolveUav::Ambiguous) {
            return;
        }
        let Some(texture) = crate::resource::host_copy(resource) else { return };
        let known = GBUFFER_TARGETS.lock().unwrap_or_else(|e| e.into_inner());
        let mut matches = known.iter().filter(|pair| pair.serials[1] == texture.serial);
        let Some(&targets) = matches.next() else { return };
        if matches.next().is_some() {
            scope.uav = ResolveUav::Ambiguous;
            return;
        }
        match &scope.uav {
            ResolveUav::None => scope.uav = ResolveUav::Match(texture, targets),
            ResolveUav::Match(previous, pair) if previous.serial == texture.serial && *pair == targets => {}
            _ => scope.uav = ResolveUav::Ambiguous,
        }
    });
}

pub(crate) struct PreResolveSample {
    consumer: &'static ResolveConsumer,
    targets: GBufferTargets,
    burst: usize,
    capture_order: u64,
    near_present: u64,
    submission: Option<Submission>,
    draw_orders: Option<[u64; 3]>,
    readback: Readback,
}

impl PreResolveSample {
    pub(crate) fn submitted(&mut self, submission: Submission) {
        self.submission = Some(submission);
    }
}

impl ResolveBindings {
    pub(crate) fn copy_before_dispatch(self, list: &HostList) {
        if !self.active {
            return;
        }
        let Some(ResolveScope { consumer, burst, uav: ResolveUav::Match(texture, targets) }) =
            RESOLVE_SCOPE.with_borrow_mut(Option::take)
        else {
            return;
        };
        let uav = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        if texture.aliased_rt.is_some() || list.recorded_texture_state(&texture) != Some(uav.0 as u32) {
            return;
        }
        let texture = &texture.texture;
        // SAFETY: the matched host texture is alive on this list.
        let desc = unsafe { texture.GetDesc() };
        if desc.Format != DXGI_FORMAT_R8G8B8A8_UNORM || desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || !desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)
            || desc.SampleDesc.Count != 1 || desc.MipLevels != 1 || desc.DepthOrArraySize != 1
            || !(1..=3840).contains(&desc.Width) || !(1..=2160).contains(&desc.Height)
        {
            return;
        }
        if !list.first_gbuffer_pre_resolve() {
            return;
        }
        {
            let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
            if selection.bursts != burst || selection.remaining == 0 || selection.gbuffer_pre_resolves >= BURST {
                return;
            }
            selection.gbuffer_pre_resolves += 1;
        }
        // The binding already established UAV state. Restore it before the
        // dispatch without changing the state the list keeps for the texture.
        let copy = D3D12_RESOURCE_STATE_COPY_SOURCE;
        unsafe { crate::barstat::rb(&list.list, &[crate::host::transition(texture, uav, copy)]) };
        let readback = copy_source(list, texture, 4);
        unsafe { crate::barstat::rb(&list.list, &[crate::host::transition(texture, copy, uav)]) };
        if let Some(readback) = readback {
            list.keep_gbuffer_pre_resolve(PreResolveSample {
                consumer,
                targets,
                burst,
                capture_order: CAPTURE_ORDER.fetch_add(1, Relaxed) + 1,
                near_present: crate::queue::presented() + 1,
                submission: None,
                draw_orders: None,
                readback,
            });
        }
    }
}

/// Only this consumer is known to end the skin DSV's write use before the
/// intermediate colour copies. Require that write state on this same list.
pub(crate) fn before_gbuffer_depth(
    list: &HostList,
    pipeline: &crate::pipeline::host::HostPipeline,
    depth: This,
) -> Option<DepthProbe> {
    if !gbuffer_depth_enabled() || depth.is_null()
        || !pipeline.stages.iter().any(|stage| stage.shader.hash == DEPTH_CONSUMER)
        || list.has_gbuffer_depth()
    {
        return None;
    }
    let burst = {
        let selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if selection.remaining == 0 || selection.gbuffer_depths >= BURST {
            return None;
        }
        selection.bursts
    };
    let texture = crate::resource::host_copy(depth)?;
    if texture.aliased_rt.is_some()
        || list.recorded_texture_state(&texture) != Some(D3D12_RESOURCE_STATE_DEPTH_WRITE.0 as u32)
    {
        return None;
    }
    let targets = GBUFFER_TARGETS
        .lock().unwrap_or_else(|e| e.into_inner())
        .iter().rev().find(|pair| pair.depth_serial == Some(texture.serial)).copied()?;
    Some(DepthProbe { texture, targets, burst })
}

pub(crate) fn copy_gbuffer_depth(list: &HostList, probe: DepthProbe) {
    if list.recorded_texture_state(&probe.texture) != Some(SHADER_READ.0 as u32) {
        return;
    }
    let texture = &probe.texture.texture;
    let Some(footprint) = DepthFootprint::new(texture) else {
        return;
    };
    {
        let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if selection.bursts != probe.burst || selection.remaining == 0 || selection.gbuffer_depths >= BURST {
            return;
        }
        selection.gbuffer_depths += 1;
    }
    if let Some(readback) = footprint.copy(list, texture, SHADER_READ) {
        list.keep_gbuffer_depth(DepthSample {
            probe,
            readback,
            source_format: footprint.source_format,
            row_bytes: footprint.row_bytes,
            capture_order: CAPTURE_ORDER.fetch_add(1, Relaxed) + 1,
            near_present: crate::queue::presented() + 1,
            submission: None,
        });
    }
}

struct DepthFootprint {
    placed: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    row_bytes: u64,
    source_format: i32,
}

impl DepthFootprint {
    fn new(texture: &ID3D12Resource) -> Option<Self> {
        // SAFETY: a live texture.
        let desc = unsafe { texture.GetDesc() };
        if !matches!(desc.Format, DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT)
            || desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || !desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)
            || desc.SampleDesc.Count != 1 || desc.MipLevels != 1 || desc.DepthOrArraySize != 1
            || !(1..=3840).contains(&desc.Width) || !(1..=2160).contains(&desc.Height)
        {
            return None;
        }
        let host = crate::host::host_made()?;
        let mut placed = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let (mut rows, mut row_bytes, mut total) = (0, 0, 0);
        // SAFETY: one mip and one slice make subresource 0 the depth plane.
        unsafe {
            host.device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut placed), Some(&mut rows), Some(&mut row_bytes), Some(&mut total))
        };
        let footprint = placed.Footprint;
        if !matches!(footprint.Format, DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
            | DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS | DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_R32_FLOAT | DXGI_FORMAT_D32_FLOAT)
            || footprint.Depth != 1 || u64::from(footprint.Width) != desc.Width || footprint.Height != desc.Height
            || rows != desc.Height || ![desc.Width * 4, desc.Width * 8].contains(&row_bytes)
            || row_bytes > u64::from(footprint.RowPitch) || total == u64::MAX
            || total < placed.Offset + u64::from(footprint.RowPitch) * u64::from(desc.Height - 1) + row_bytes
        {
            return None;
        }
        Some(Self { placed, row_bytes, source_format: desc.Format.0 })
    }

    fn copy(&self, list: &HostList, texture: &ID3D12Resource, state: D3D12_RESOURCE_STATES) -> Option<Readback> {
        let footprint = self.placed.Footprint;
        let depth_barrier = |before, after| {
            let mut barrier = crate::host::transition(texture, before, after);
            // SAFETY: host::transition initialized the transition member.
            unsafe { (*barrier.Anonymous.Transition).Subresource = 0 };
            barrier
        };
        let copy = D3D12_RESOURCE_STATE_COPY_SOURCE;
        // Only the depth plane moves. Restore its state even if the buffer
        // could not be allocated, before anything else reads the texture.
        if state != copy {
            // SAFETY: the caller holds the texture in this state on this open list.
            unsafe { crate::barstat::rb(&list.list, &[depth_barrier(state, copy)]) };
        }
        let result = copy_source(list, texture, (self.row_bytes / u64::from(footprint.Width)) as usize);
        if state != copy {
            // SAFETY: the transition above moved this plane to COPY_SOURCE.
            unsafe { crate::barstat::rb(&list.list, &[depth_barrier(copy, state)]) };
        }
        result.filter(|readback| {
            readback.footprint.Offset == self.placed.Offset
                && readback.footprint.Footprint.Format == footprint.Format
                && readback.footprint.Footprint.RowPitch == footprint.RowPitch
                && readback.footprint.Footprint.Depth == footprint.Depth
                && readback.extent() == [footprint.Width, footprint.Height]
        })
    }
}

impl GBufferSample {
    pub(crate) fn submitted(&mut self, submission: Submission) {
        self.submission = Some(submission);
    }

    pub(crate) fn same_group(&self, burst: usize, serials: [u64; 2]) -> bool {
        self.burst == burst && self.targets.serials == serials
    }
}

/// Records a readback beside the title's CopyResource, already in COPY_SOURCE.
pub(crate) fn copy_gbuffer(list: &HostList, src: This, from: &ID3D12Resource, to: &ID3D12Resource) {
    if !full_gbuffer_enabled() {
        return;
    }
    let burst = {
        let selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if selection.remaining == 0 || selection.gbuffer_copies >= 2 * BURST {
            return;
        }
        selection.bursts
    };
    let slot = list.gbuffer_captures();
    if slot > 1 {
        return;
    }
    // SAFETY: the title's copy holds both resources.
    let (source, destination) = unsafe { (from.GetDesc(), to.GetDesc()) };
    let (source_format, destination_format) = if slot == 0 {
        (DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB)
    } else {
        (DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM)
    };
    if source.Format != source_format || destination.Format != destination_format
        || source.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || source.SampleDesc.Count != 1
        || source.MipLevels != 1 || source.DepthOrArraySize != 1 || source.Width > 3840 || source.Height > 2160
    {
        return;
    }
    let Some(texture) = crate::resource::host_copy(src) else { return };
    let targets = GBUFFER_TARGETS
        .lock().unwrap_or_else(|e| e.into_inner())
        .iter().rev().find(|pair| pair.serials[slot] == texture.serial).copied();
    let Some(targets) = targets else { return };
    if slot == 1 && !list.matches_gbuffer_start(burst, targets.serials) {
        return;
    }
    {
        let mut selection = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        if selection.bursts != burst || selection.remaining == 0 || selection.gbuffer_copies >= 2 * BURST {
            return;
        }
        selection.gbuffer_copies += 1;
    }
    if let Some(readback) = copy_source(list, from, 4) {
        list.keep_gbuffer_capture(GBufferSample {
            targets,
            burst,
            capture_order: CAPTURE_ORDER.fetch_add(1, Relaxed) + 1,
            near_present: crate::queue::presented() + 1,
            submission: None,
            readback,
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Submission {
    pub(crate) number: u64,
    pub(crate) list: usize,
    pub(crate) queue: usize,
}

impl Submission {
    fn metadata(self) -> String {
        format!("submission={}\nsubmission_list={}\nsubmission_queue={:#x}\n", self.number, self.list, self.queue)
    }
}

/// Paired colour and depth captures retain the recent Present boundaries so
/// another readback on the same queue can be matched by its submission.
pub(super) fn paired_window(frame: u64) -> bool {
    let until = PRESENT_LOG_UNTIL.load(Relaxed);
    until != 0 && frame <= until
}

pub(crate) fn present_boundary(frame: u64, last_submission: u64, queue: usize) {
    let window_boundary = matches!(Mode::from_env(), Mode::Region(_) | Mode::SlotsOnly(_))
        && SELECTION.lock().unwrap_or_else(|e| e.into_inner())
        .third_windows.iter().any(|&[first, last]| (first.saturating_sub(1)..=last).contains(&frame));
    if window_boundary || paired_window(frame) {
        tracing::info!(frame, last_submission, queue = format_args!("{queue:#x}"), "DLSS capture: host present boundary");
    }
}

pub(crate) struct Pair {
    id: u64,
    near_present: u64,
    utc_us: u128,
    capture_order: u64,
    submission: Option<Submission>,
    render: [u32; 2],
    display: [u32; 2],
    pre_exposure: f32,
    input: Readback,
    output: Readback,
    depth: Option<(Readback, bool)>,
}

impl Pair {
    pub(crate) fn new(
        id: u64, render: [u32; 2], display: [u32; 2], pre_exposure: f32,
        input: Readback, output: Readback, depth: Option<(Readback, bool)>,
    ) -> Self {
        Self {
            id,
            near_present: crate::queue::presented() + 1,
            utc_us: SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default().as_micros(),
            capture_order: CAPTURE_ORDER.fetch_add(1, Relaxed) + 1,
            submission: None,
            render,
            display,
            pre_exposure,
            input,
            output,
            depth,
        }
    }

    pub(crate) fn submitted(&mut self, submission: Submission) {
        self.submission = Some(submission);
    }
}

impl Readback {
    fn extent(&self) -> [u32; 2] {
        [self.footprint.Footprint.Width, self.footprint.Footprint.Height]
    }

    fn pixels(&self) -> windows::core::Result<Vec<u8>> {
        self.pixels_prefix(self.bytes_per_pixel)
    }

    fn pixels_prefix(&self, stored_bytes: usize) -> windows::core::Result<Vec<u8>> {
        let f = self.footprint.Footprint;
        let offset = self.footprint.Offset as usize;
        let pitch = f.RowPitch as usize;
        let row = f.Width as usize * self.bytes_per_pixel;
        let height = f.Height as usize;
        let end = offset + (height - 1) * pitch + row;
        let range = D3D12_RANGE { Begin: offset, End: end };
        let mut data = std::ptr::null_mut();
        let mut pixels = Vec::with_capacity(f.Width as usize * stored_bytes * height);
        // SAFETY: called after the list's fence. GetCopyableFootprints describes
        // exactly the allocation. Only actual row bytes, including in the last
        // row, belong to the texture; the final padding may not be allocated.
        unsafe {
            self.buffer.Map(0, Some(&range), Some(&mut data))?;
            let bytes = data.cast::<u8>();
            for y in 0..height {
                let source = std::slice::from_raw_parts(bytes.add(offset + y * pitch), row);
                if stored_bytes == self.bytes_per_pixel {
                    pixels.extend_from_slice(source);
                } else {
                    for pixel in source.chunks_exact(self.bytes_per_pixel) {
                        pixels.extend_from_slice(&pixel[..stored_bytes]);
                    }
                }
            }
            self.buffer.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        }
        Ok(pixels)
    }
}

struct ImageCapture {
    stage: &'static str,
    id: u64,
    metadata: String,
    first: (&'static str, Vec<u8>),
    second: Option<(&'static str, Vec<u8>)>,
    extra: Vec<(&'static str, Vec<u8>)>,
    arguments: Option<[u8; MESH_ARGUMENT_BYTES]>,
}

fn publish(pair: ImageCapture) {
    let Some(folder) = folder() else { return };
    static WRITER: OnceLock<mpsc::SyncSender<ImageCapture>> = OnceLock::new();
    let writer = WRITER.get_or_init(|| {
        // A slow disk may enqueue the entire regional window. The queue is
        // bounded by the two bursts and their byte budgets and need not block
        // the fence thread or drop a consecutive frame because it is full.
        let capacity = match Mode::from_env() {
            Mode::Region(region) => 2 * region.frames,
            _ => 24,
        };
        let (send, receive) = mpsc::sync_channel::<ImageCapture>(capacity);
        std::thread::Builder::new().name("victory-dlss-capture".into()).spawn(move || {
            while let Ok(pair) = receive.recv() {
                if let Err(error) = write_capture(folder, &pair) {
                    tracing::warn!(stage = pair.stage, id = pair.id, %error, "DLSS capture: write failed");
                }
            }
        }).ok();
        send
    });
    let (stage, id) = (pair.stage, pair.id);
    if let Err(error) = writer.try_send(pair) {
        let reason = match error {
            mpsc::TrySendError::Full(_) => "writer queue full",
            mpsc::TrySendError::Disconnected(_) => "writer unavailable",
        };
        tracing::warn!(stage, id, reason, "DLSS capture: pair skipped");
    }
}

/// Called once the GPU has executed this list. Own the bytes before allowing
/// that list and its readback allocations to be reused.
pub(crate) fn finished(pair: Pair) {
    let id = pair.id;
    if let Err(error) = (|| {
        let [iw, ih] = pair.input.extent();
        let [ow, oh] = pair.output.extent();
        let [rw, rh] = pair.render;
        let [dw, dh] = pair.display;
        let mut metadata = format!(
            "id={id}\nnear_present={}\nutc_us={}\npre_exposure={}\nformat=RGBA16F_LE\ninput={iw}x{ih}\noutput={ow}x{oh}\nrender={rw}x{rh}\ndisplay={dw}x{dh}\n",
            pair.near_present, pair.utc_us, pair.pre_exposure,
        );
        if let Some(submission) = pair.submission {
            metadata.push_str(&format!("capture_order={}\n", pair.capture_order));
            metadata.push_str(&submission.metadata());
        }
        let mut extra = Vec::new();
        if let Some((depth, inverted)) = &pair.depth {
            let [width, height] = depth.extent();
            match depth.pixels_prefix(4) {
                Ok(pixels) => {
                    metadata.push_str(&format!("depth={width}x{height}\ndepth_format=R32_FLOAT_LE\ndepth_inverted={inverted}\n"));
                    extra.push(("depth.f32le", pixels));
                }
                Err(error) => tracing::warn!(id, %error, "DLSS capture: input depth readback failed"),
            }
        }
        publish(ImageCapture {
            stage: "dlss",
            id,
            metadata,
            first: ("in.rgba16f", pair.input.pixels()?),
            second: Some(("out.rgba16f", pair.output.pixels()?)),
            extra,
            arguments: None,
        });
        Ok::<(), windows::core::Error>(())
    })() {
        tracing::warn!(id, %error, "DLSS capture: readback failed");
    }
}

pub(crate) fn finished_gbuffer(samples: Vec<GBufferSample>) {
    let Ok([rt0, rt1]) = <[GBufferSample; 2]>::try_from(samples) else { return };
    let Some(submission) = rt0.submission.filter(|&order| Some(order) == rt1.submission) else { return };
    let [width, height] = rt0.readback.extent();
    if rt1.readback.extent() != [width, height] {
        return;
    }
    let id = rt0.capture_order;
    if let Err(error) = (|| {
        let [serial0, serial1] = rt0.targets.serials;
        let mut metadata = format!(
            "id={id}\nstage=intermediate_copy_source\nburst={}\nnear_present={}\nrt1_near_present={}\nrt0_capture_order={id}\nrt1_capture_order={}\nskin_pixel_shader={}\nsize={width}x{height}\nrt0_format={}\nrt1_format={}\nrt0_serial={serial0}\nrt1_serial={serial1}\n",
            rt0.burst, rt0.near_present, rt1.near_present, rt1.capture_order, rt0.targets.shader,
            rt0.readback.footprint.Footprint.Format.0, rt1.readback.footprint.Footprint.Format.0,
        );
        if let Some(serial) = rt0.targets.depth_serial {
            metadata.push_str(&format!("depth_serial={serial}\n"));
        }
        metadata.push_str(&submission.metadata());
        publish(ImageCapture {
            stage: "gbuffer",
            id,
            metadata,
            first: ("rt0.rgba8", rt0.readback.pixels()?),
            second: Some(("rt1.rgba8", rt1.readback.pixels()?)),
            extra: Vec::new(),
            arguments: None,
        });
        Ok::<(), windows::core::Error>(())
    })() {
        tracing::warn!(id, %error, "G-buffer capture: readback failed");
    }
}

pub(crate) fn finished_gbuffer_depth(sample: DepthSample) {
    let Some(submission) = sample.submission else { return };
    let id = sample.capture_order;
    if let Err(error) = (|| {
        let [width, height] = sample.readback.extent();
        let [rt0, rt1] = sample.probe.targets.serials;
        let footprint = sample.readback.footprint.Footprint;
        let mut metadata = format!(
            "id={id}\nstage=depth_after_dsv_to_srv\nburst={}\nnear_present={}\ncapture_order={id}\nconsumer={DEPTH_CONSUMER}\nsize={width}x{height}\nformat=R32_FLOAT_LE\nsubresource=0\nsource_format={}\nfootprint_format={}\nrow_size_bytes={}\nrow_pitch_bytes={}\nfootprint_bytes_per_texel={}\ndepth_serial={}\nrt0_serial={rt0}\nrt1_serial={rt1}\n",
            sample.probe.burst, sample.near_present, sample.source_format, footprint.Format.0,
            sample.row_bytes, footprint.RowPitch, sample.readback.bytes_per_pixel, sample.probe.texture.serial,
        );
        metadata.push_str(&submission.metadata());
        publish(ImageCapture {
            stage: "gbuffer-depth",
            id,
            metadata,
            // Some D32S8 footprints include four more bytes per texel. The
            // first four hold the depth in both supported layouts.
            first: ("depth.f32le", sample.readback.pixels_prefix(4)?),
            second: None,
            extra: Vec::new(),
            arguments: None,
        });
        Ok::<(), windows::core::Error>(())
    })() {
        tracing::warn!(id, %error, "G-buffer depth capture: readback failed");
    }
}

pub(crate) fn finished_gbuffer_pre_resolve(sample: PreResolveSample) {
    let Some(submission) = sample.submission else { return };
    let id = sample.capture_order;
    let ResolveConsumer { shader, stage, prefix } = *sample.consumer;
    if let Err(error) = (|| {
        let [width, height] = sample.readback.extent();
        let [rt0, rt1] = sample.targets.serials;
        let mut metadata = format!(
            "id={id}\nstage={stage}\nburst={}\nnear_present={}\ncapture_order={id}\nconsumer={shader}\nsize={width}x{height}\nformat=RGBA8_UNORM\nrt0_serial={rt0}\nrt1_serial={rt1}\n",
            sample.burst, sample.near_present,
        );
        if let Some([first, second, third]) = sample.draw_orders {
            metadata.push_str(&format!(
                "mesh={CBV_MESH}\nselected_draws=3\ndraw_orders={first},{second},{third}\nstate_before_copy=RENDER_TARGET\n",
            ));
        }
        metadata.push_str(&submission.metadata());
        publish(ImageCapture {
            stage: prefix,
            id,
            metadata,
            first: ("rt1.rgba8", sample.readback.pixels()?),
            second: None,
            extra: Vec::new(),
            arguments: None,
        });
        Ok::<(), windows::core::Error>(())
    })() {
        tracing::warn!(id, consumer = shader, %error, "G-buffer pre-resolve capture: readback failed");
    }
}

pub(crate) fn finished_third_draw(sample: ThirdDrawSample) {
    let (Some((submission, [first, second, third])), Some([after_rt0, after_rt1])) = (sample.submission, sample.after)
        else { return };
    let id = sample.before_order;
    let ThirdDrawPrefix { burst, near_present, ordinal, .. } = sample.prefix;
    let (file_stage, metadata_stage) = if ordinal == 3 {
        ("gbuffer-third-draw", "rt01_around_third_execute_indirect")
    } else {
        ("gbuffer-early-draw", "rt01_around_early_execute_indirect")
    };
    if let Err(error) = (|| {
        use std::fmt::Write as _;

        let [before_rt0, before_rt1] = sample.before;
        let [width, height] = before_rt0.extent();
        let [rt0, rt1] = sample.serials;
        let [rt0_resource, rt1_resource] = sample.resource_formats;
        let [rt0_view, rt1_view] = sample.view_formats;
        let (rt0_footprint, rt1_footprint) = (before_rt0.footprint.Footprint.Format.0, before_rt1.footprint.Footprint.Format.0);
        let mut metadata = format!(
            "id={id}\nstage={metadata_stage}\nburst={burst}\nnear_present={}\n\
             capture_order={id}\nbefore_capture_order={id}\nnative_capture_order={}\nafter_capture_order={}\n\
             mesh={CBV_MESH}\nconsumer={CBV_PIXEL}\nnative_ordinal={ordinal}\nselected_draws=3\ndraw_orders={first},{second},{third}\n\
             size={width}x{height}\nformat=RGBA8_RAW\nsubresource=0\nrt0_serial={rt0}\nrt1_serial={rt1}\n\
             rt0_resource_format={rt0_resource}\nrt1_resource_format={rt1_resource}\nrt0_rtv_format={rt0_view}\nrt1_rtv_format={rt1_view}\n\
             rt0_footprint_format={rt0_footprint}\nrt1_footprint_format={rt1_footprint}\n",
            near_present.saturating_add(1), sample.native_order, sample.after_order,
        );
        if let Some(ThirdRegionSample { bounds: [x0, y0, x1, y1], source: [sw, sh], presents: [first, last] }) = sample.region {
            let _ = write!(metadata,
                "source_size={sw}x{sh}\nregion={x0},{y0},{x1},{y1}\nfirst_present={first}\nlast_present={last}\n");
            if slots::enabled() {
                let _ = writeln!(metadata, "view_heap_id={}", sample.arguments.view_heap_id);
            }
        }
        let args = sample.arguments;
        let _ = write!(metadata,
            "cmd_kind=DISPATCH_MESH\ncmd_argument_layout=XYZ_U32_LE\ncmd_max_count={}\ncmd_signature_stride={}\ncmd_scratch_step={}\n\
             cmd_argument_offset={:#x}\ncmd_argument_gpu_va={:#x}\nguest_arguments={:#x}\n\
             clamp_recorded_for_call={}\ncmd_depth_always={}\n",
            args.max_count, args.stride, args.scratch_step, args.offset, args.gpu_va, args.guest, u8::from(args.clamped),
            u8::from(sample.depth_always),
        );
        let mut arguments = None;
        let argument_status = match sample.argument_readback {
            None => "off",
            Some(Err(reason)) => reason,
            Some(Ok((buffer, order))) => match read_mesh_arguments(&buffer) {
                Some(bytes) => {
                    let [x, y, z] = std::array::from_fn(|i| u32::from_le_bytes(bytes[i * 4..][..4].try_into().unwrap()));
                    let _ = write!(metadata,
                        "cmd_argument_capture_order={order}\ncmd_argument_bytes={MESH_ARGUMENT_BYTES}\n\
                         cmd_argument_source_state=INDIRECT_ARGUMENT\ncmd_actual_groups={x},{y},{z}\ncmd_argument_raw_le=",
                    );
                    for byte in bytes {
                        let _ = write!(metadata, "{byte:02x}");
                    }
                    metadata.push('\n');
                    if ordinal != 3 {
                        arguments = Some(bytes);
                        let _ = writeln!(metadata, "cmd_argument_sidecar={file_stage}-{id:08}-args.u32le");
                    }
                    "post_execute"
                }
                None => "map_failed",
            },
        };
        let _ = writeln!(metadata, "cmd_argument_readback={argument_status}");
        if argument_status != "post_execute" {
            metadata.push_str("cmd_actual_groups=GPU_ONLY\n");
        }
        if let (Some((address, offset)), Some(guest)) = (args.counter, args.guest_count) {
            let _ = write!(metadata, "cmd_counter_present=1\ncmd_counter_gpu_va={address:#x}\ncmd_counter_offset={offset:#x}\nguest_count={guest:#x}\n");
        } else {
            metadata.push_str("cmd_counter_present=0\ncmd_counter_gpu_va=none\ncmd_counter_offset=none\nguest_count=none\n");
        }
        metadata.push_str(&submission.metadata());
        publish(ImageCapture {
            stage: file_stage,
            id,
            metadata,
            first: ("before-rt0.rgba8", before_rt0.pixels()?),
            second: Some(("before-rt1.rgba8", before_rt1.pixels()?)),
            extra: vec![("after-rt0.rgba8", after_rt0.pixels()?), ("after-rt1.rgba8", after_rt1.pixels()?)],
            arguments,
        });
        Ok::<(), windows::core::Error>(())
    })() {
        tracing::warn!(id, %error, "G-buffer third draw capture: readback failed");
    }
}

fn write_capture(folder: &Path, pair: &ImageCapture) -> io::Result<()> {
    let base = format!("{}-{:08}", pair.stage, pair.id);
    let second = pair.second.as_ref().map(|(suffix, pixels)| (*suffix, pixels.as_slice()));
    let extra = pair.extra.iter().map(|(suffix, pixels)| (*suffix, pixels.as_slice()));
    let arguments = pair.arguments.as_ref().map(|bytes| ("args.u32le", bytes.as_slice()));
    for (suffix, bytes) in [(pair.first.0, pair.first.1.as_slice())]
        .into_iter().chain(second).chain(extra).chain(arguments).chain([("txt", pair.metadata.as_bytes())])
    {
        std::fs::File::create_new(folder.join(format!("{base}-{suffix}")))?.write_all(bytes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dlss_depth_readback_preserves_the_next_depth_clear() {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
        use windows::core::Interface;

        let Some(host) = crate::host::host() else {
            eprintln!("no D3D12 device; depth readback test skipped");
            return;
        };
        if crate::switch::on("VICTORY_D3D12_DEBUG") {
            assert!(host.device.cast::<ID3D12InfoQueue>().is_ok(), "D3D12 debug layer requested");
        }

        let [width, height] = [3u32, 2u32];
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R32G8X24_TYPELESS,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            ..Default::default()
        };
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
            ..Default::default()
        };
        let write = D3D12_RESOURCE_STATE_DEPTH_WRITE;
        let mut depth = None;
        // SAFETY: the default heap and description define a single-sample depth texture.
        unsafe {
            host.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, write, None, &mut depth).unwrap();
        }
        let depth: ID3D12Resource = depth.unwrap();
        let dsv = host.dsv(&depth, Some(&D3D12_DEPTH_STENCIL_VIEW_DESC {
            Format: DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
            ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
            ..Default::default()
        }));
        let footprint = DepthFootprint::new(&depth).expect("D32S8 depth footprint");
        let list = host.new_list().unwrap();
        let samples = [0.125f32, 0.75].map(|value| {
            // SAFETY: this texture and view remain live until submission completes.
            unsafe {
                list.list.ClearDepthStencilView(dsv, D3D12_CLEAR_FLAG_DEPTH | D3D12_CLEAR_FLAG_STENCIL, value, 35, None);
                crate::barstat::rb(&list.list, &[crate::host::transition(&depth, write, SHADER_READ)]);
            }
            let readback = footprint.copy(&list, &depth, SHADER_READ).expect("DLSS input depth readback");
            // SAFETY: the capture restored plane 0 and left plane 1 in SHADER_READ.
            unsafe { crate::barstat::rb(&list.list, &[crate::host::transition(&depth, SHADER_READ, write)]) };
            (value, readback)
        });
        list.close();
        assert_eq!(host.log_messages(), None, "D3D12 rejected depth capture commands");
        host.execute(&[&list]);
        assert_eq!(host.log_messages(), None, "D3D12 rejected depth capture submission");
        for (value, readback) in samples {
            assert_eq!(readback.extent(), [width, height]);
            assert_eq!(readback.pixels_prefix(4).unwrap(), value.to_le_bytes().repeat((width * height) as usize));
        }
    }

    #[test]
    fn input_depth_is_written_with_its_colour_pair() {
        let folder = tempfile::tempdir().unwrap();
        let depth = 0.125f32.to_le_bytes();
        let pair = ImageCapture {
            stage: "dlss",
            id: 8,
            metadata: "depth=1x1\ndepth_format=R32_FLOAT_LE\ndepth_inverted=true\n".to_owned(),
            first: ("in.rgba16f", vec![0; 8]),
            second: Some(("out.rgba16f", vec![1; 8])),
            extra: vec![("depth.f32le", depth.to_vec())],
            arguments: None,
        };

        write_capture(folder.path(), &pair).unwrap();

        assert_eq!(std::fs::read(folder.path().join("dlss-00000008-in.rgba16f")).unwrap(), [0; 8]);
        assert_eq!(std::fs::read(folder.path().join("dlss-00000008-out.rgba16f")).unwrap(), [1; 8]);
        assert_eq!(std::fs::read(folder.path().join("dlss-00000008-depth.f32le")).unwrap(), depth);
        assert_eq!(std::fs::read_to_string(folder.path().join("dlss-00000008-txt")).unwrap(), pair.metadata);
    }

    #[test]
    fn early_capture_checks_ordinal_predecessors_and_render_targets() {
        let marks = [10, 20, 30];
        let serials = [41, 42];
        let mut mark = EarlyRt1Mark {
            burst: 1, near_present: 70, rt0_serial: serials[0], rt1_serial: serials[1],
            draw_orders: marks, all_native: true,
        };
        let mut prefix = ThirdDrawPrefix {
            burst: 1, near_present: 70, ordinal: 1, previous_serials: None, previous_orders: [0; 2],
        };
        assert!(prefix.matches_mark(&mark, serials, 10));
        assert!(!prefix.matches_mark(&mark, serials, 30));
        assert!(!prefix.matches_mark(&mark, [serials[0], 43], 10));
        prefix.ordinal = 2;
        assert!(!prefix.matches_mark(&mark, serials, 20));
        prefix.previous_orders[0] = 10;
        assert!(prefix.matches_mark(&mark, serials, 20));
        mark.all_native = false;
        assert!(!prefix.matches_mark(&mark, serials, 20));
        prefix.ordinal = 3;
        prefix.previous_orders[1] = 20;
        assert!(prefix.matches_mark(&mark, serials, 30));
        assert!(!prefix.matches_mark(&mark, serials, 10));
    }

    #[test]
    fn third_region_respects_box_and_byte_budget() {
        let region = ThirdRegion::parse("160,140,240,260", None, false).unwrap();
        assert_eq!(region.bounds, [160, 140, 240, 260]);
        assert!(region.fits([240, 260]));
        assert!(!region.fits([239, 260]));
        assert!(!region.fits([240, 259]));
        assert_eq!(region.frames, 600);
        assert_eq!(third_draw_bytes(80, 120), 245_760);
        assert_eq!(third_region_bytes(80, 120, true), 245_772);
        assert_eq!(ThirdRegion::parse("0,0,640,360", None, false).unwrap().frames, 72);
        assert!(ThirdRegion::parse("160,140,160,260", None, false).is_none());
        assert!(ThirdRegion::parse("160,140,240,260,261", None, false).is_none());
        assert!(ThirdRegion::parse("160,140,240,260", Some("0"), false).is_none());
    }

    #[test]
    fn slot_history_window_accepts_only_positive_bounded_frame_counts() {
        assert_eq!(requested_frames(None), Some(600));
        assert_eq!(requested_frames(Some(" 900 ")), Some(900));
        assert_eq!(requested_frames(Some("3600")), Some(1800));
        assert_eq!(requested_frames(Some("0")), None);
        assert_eq!(requested_frames(Some("invalid")), None);
    }

    #[test]
    fn third_region_uses_the_next_present_and_keeps_full_selection_separate() {
        let mut selection = Selection::new();
        assert!(!selection.active(100));
        selection.remaining = BURST;
        assert!(selection.active(100));
        assert!(selection.third_windows.is_empty());
        selection.remaining = 0;
        selection.third_windows.push([101, 700]);
        assert!(!selection.active(99));
        assert!(selection.active(100));
        assert!(selection.active(699));
        assert!(!selection.active(700));
    }
}
