//! Host pipelines are made by workers, not by the title thread that first
//! records a draw with them. Translating a shader and the host driver's
//! compile take from milliseconds to seconds each (structurisation of the
//! biggest compute programs ~0.4 s, some driver compiles 3.4 s), and
//! the title's first world frame wants over 1,200 new pipelines: made
//! on its recording threads, that frame took more than 30 s and the
//! title's GPU watchdog ended the run (decision 0007, "Pipelines made off
//! the title's threads").
//!
//! A first use queues the pipeline and waits for it within a budget per
//! frame, so the cheap ones (menus, one-off passes such as a colour-grading
//! bake) are there at once as before; past the budget a draw or dispatch
//! whose pipeline is not ready is dropped, as an untranslated one is.
//!
//! The default budget is half a second per title frame. A pass the title
//! runs only once and whose pipeline takes longer is lost. Passes over the
//! screen (no vertex input, no depth) have workers and a longer budget of
//! their own ([`screen_budget`]): the title fills its lighting tables with
//! such draws once, at the world's first frame, and behind a world's worth of
//! pipelines they were dropped; that run had no lamps and no diffuse light to
//! its end (run textures-d2, the first after a new translation; Belobug
//! 18e57db8 found the same).

mod state;
mod queue;
mod ahead;

pub(crate) use state::*;
pub(crate) use queue::*;
pub(crate) use ahead::*;

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queue_state: AtomicU8,
    /// Taken by a worker from [`Queue::slow`].
    was_slow: AtomicBool,
    /// Taken by a worker from the early or the slow list ([`keep_free`]).
    was_unasked: AtomicBool,
    /// A compute one taken by a worker from [`Queue::early`] or
    /// [`Queue::slow`] while [`compute_kept`] is on.
    was_early_compute: AtomicBool,
    made: OnceLock<Option<HostPipeline>>,
    /// What identifies it across runs (shader containers and state), and
    /// whether a draw or dispatch has requested it yet.
    key: String,
    usage: OnceLock<Option<Arc<super::usage::Record>>>,
    /// A pass over the screen ([`GraphicsState::screen_pass`]) or a confirmed
    /// opening-scene / bake producer that must never sit behind cold RT shaders.
    screen: bool,
    /// A skinned mesh ([`GraphicsState::skinned`]): a person's skin, hair,
    /// or body, waited for like a pass over the screen ([`character_wait`]).
    character: bool,
    /// Confirmed first-scene / bake producer prepared early even on a cold cache.
    scene_input: bool,
    /// Why this pipeline is intentionally skipped (e.g. RT resolve without BVH).
    left_out: Option<&'static str>,
    /// A compute program known to take seconds to make ([`long_compute`]).
    long: bool,
    /// The last title frame a draw asked for it and found it not made
    /// ([`newest`]).
    asked_frame: AtomicU64,
    /// The worker thread making it now (its Windows thread id, and `1 << 32`
    /// for a worker of passes over the screen alone; 0: none), and how many
    /// draws are waiting for it this moment ([`boost`]).
    maker: AtomicU64,
    waiters: AtomicU32,
    /// One build at a time: a build the memory guard put off leaves `made`
    /// unset (so it is made again), which `OnceLock::get_or_init` alone cannot
    /// do.
    building: Mutex<()>,
    /// Until when (`crate::host::now_ms`) a compile put off for the PC's low
    /// memory is not tried again.
    retry_at: AtomicU64,
    /// This key exhausted memory inside D3D; its rebuilds share a rate limit.
    driver_oom: AtomicBool,
    /// The first frame whose draw of this pass over the screen was dropped
    /// after the whole wait (`u64::MAX`: none, or already drawn since).
    screen_dropped: AtomicU64,
    /// Draws dropped while it was not made yet ([`most_dropped`]).
    dropped_draws: AtomicU64,
    /// A pass over the screen whose wait ran out ([`screen_wait_once`]).
    ran_out: AtomicBool,
}

/// Compute shader classes that only feed or walk ray-tracing structures and
/// produce unused work when the structure builder is off and every ray misses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeadRtKind {
    /// `CSComputeSkinning*`: poses animated meshes solely for BVH input.
    /// Non-RT skinning (`CS_PedStandardSkinning*`, `CS_PosOnlyLodSkinning*`,
    /// `computeclothSkinning`) uses different names and never matches.
    Skin,
    /// `CSGenerateHairVB`: generates hair geometry for BVH input.
    Hair,
    /// `CS_ScreenProbes_TraceRays*_BVH*`: traces screen probes against BVH
    /// (voxel and fallback forms do not walk BVH and must keep running).
    ProbeTraceBvh,
    /// `CS_RaytraceVBuffer*` (non-Voxels, non-Fallback): traces reflections
    /// against BVH.
    RaytraceVBuffer,
    /// `CS_Primary_GatherCopy`: primary probe gather/copy (opt-in skip via
    /// `VICTORY_RT_SKIP_GATHER_COPY=1`).
    PrimaryGatherCopy,
}

/// Configuration for opt-in skipping of ray-tracing compute passes while the
/// structure builder is off. Independently selectable from `VICTORY_BVH_NO_HIT`
/// so miss-only shaders and skipped producers can be A/B compared separately
/// against the same baseline; always off when `VICTORY_BVH_BUILDER=1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DeadRtPolicy {
    skip_dead: bool,
    skip_gather_copy: bool,
}

impl DeadRtPolicy {

}

/// The light in the water's volume, in tiles (`water_shading:CS_TransmissionVolumetrics_Tiled`
/// and `_Tiled_LocalLights`, GTA VI 1.0.2.1): programs of one 64-lane wave a group, which a
/// host of 32-lane waves gets in the wave-wide form only (`victory_shader::emit`, 4 and 7
/// branches taken wave-wide). In that form they leave whole tiles of open water dark, around
/// boats, along shores and under bridges, and take about 15 ms of the card a frame (RTX 5070,
/// runs r_water1 and r_water3 of 2026-11-26: 25 fps with them, 30 without, the blocks gone;
/// fxceless/victory-fork's README of 2026-11-27 names the same two programs and form). Left
/// out there, the water has no light of its own depth (darker, bluer) and no blocks (#739);
/// `VICTORY_WATER_LIGHT=1` (or WATER LIGHT in the F1 menu) runs them again.
pub(crate) const WATER_LIGHT: [&str; 2] = ["5dc3b25986622949", "6f225b641c5b0708"];

/// The compute program that builds the heads' blend-shape map ([`scene_input`]).
pub(crate) const HEAD_BLEND_SHAPE_MAP: &str = "61e54e90adccaf6a";

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {

}

/// How long a pipeline whose compile the memory guard put off waits before it
/// is tried again.
pub(crate) const RETRY_AFTER_MS: u64 = 1000;

/// Across the process, at most four new attempts per second on keys previously
/// refused by D3D for memory. New keys and cache hits do not need a retry slot.
pub(crate) const DRIVER_RETRY_INTERVAL_MS: u64 = 250;
pub(crate) static NEXT_DRIVER_RETRY: AtomicU64 = AtomicU64::new(0);

impl Pending {

}

/// Signalled whenever a worker has made a pipeline.
pub(crate) static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

/// Skinned pipelines seen ([`character_wait`]).
pub(crate) static CHARACTERS: AtomicU64 = AtomicU64::new(0);

/// Pipelines queued and not made yet.
pub(crate) static WAITING: AtomicU64 = AtomicU64::new(0);

/// Draws and dispatches (direct and indirect) asked of a pipeline left out on
/// purpose ([`left_out`]), since the last [`take_left_out`].
pub(crate) static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

/// The pipelines a frame's draws were dropped for, logged when the next
/// frame drops one (at most 4 lines a second, `VICTORY_PIPELINE_DROP_LOG=0`:
/// none). A scene can drop hundreds of draws a frame for many frames in a
/// row; these say which pipelines they waited on.
#[derive(Default)]
pub(crate) struct Dropped {
    frame: u64,
    draws: u64,
    pipelines: std::collections::HashSet<usize>,
    keys: Vec<String>,
    logged_at: Option<Instant>,
    lines: u32,
    skipped: u64,
}

/// The frame [`compute_spent`] counts for, and what its dispatches waited
/// for their compute pipelines so far.
pub(crate) static COMPUTE_SPENT: Mutex<(u64, Duration)> = Mutex::new((u64::MAX, Duration::ZERO));

/// The early list's pipelines by key, made ready from the book of known
/// pipelines (`known::recipes`) before the title creates them, or as the
/// title created them first: one for each key, kept for the run.
pub(crate) static PREFETCHED: Mutex<Option<std::collections::HashMap<String, Arc<Pending>>>> = Mutex::new(None);

/// Workers raised to the title's priority for a waiting draw, since the start.
pub(crate) static BOOSTED: AtomicU64 = AtomicU64::new(0);

/// When a frame last reached our window, in microseconds from [`EPOCH`]
/// plus one (0: none yet), for [`held_room`].
pub(crate) static PRESENTED_US: AtomicU64 = AtomicU64::new(0);
pub(crate) static EPOCH: OnceLock<Instant> = OnceLock::new();
/// The present whose held frame was told of (one line per held frame).
pub(crate) static HELD_TOLD: AtomicU64 = AtomicU64::new(0);

pub(crate) const NOT_QUEUED: u8 = 0;
pub(crate) const EARLY: u8 = 1;
pub(crate) const REQUESTED: u8 = 2;
pub(crate) const MAKING: u8 = 3;

/// How long nothing but known slow pipelines must have been queued before
/// [`quiet_slow_limit`] holds.
pub(crate) const QUIET: Duration = Duration::from_secs(2);

pub(crate) const LONG_MS: u64 = 10_000;

pub(crate) struct Queue {
    /// Requested passes over the screen: before all others, and the only ones
    /// [`SCREEN_WORKERS`] take.
    screen: VecDeque<Arc<Pending>>,
    early: VecDeque<Arc<Pending>>,
    /// Those of the early ones known to take long, and how many of them are
    /// being made ([`slow_limit`]).
    slow: VecDeque<Arc<Pending>>,
    slow_now: usize,
    promotions_since_sweep: usize,
    requested: VecDeque<Arc<Pending>>,
    /// Early and slow pipelines being made ([`keep_free`]).
    unasked_now: usize,
    /// When a pipeline last went into a list other than the slow one.
    others_at: Option<Instant>,
    /// Compute ones being made that no draw asked for, and how many may be
    /// ([`compute_kept`]).
    early_compute_now: usize,
    early_compute_cap: usize,
    /// Compute ones being made by the workers ([`compute_ahead_places`]).
    compute_now: usize,
}

impl Queue {

}

pub(crate) static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());
pub(crate) static AVAILABLE: Condvar = Condvar::new();

/// Workers that make passes over the screen alone, besides the others.
pub(crate) const SCREEN_WORKERS: usize = 2;

/// Workers that take any pipeline (not passes over the screen alone), and
/// how many of them are making one now ([`wait_free_only`]).
pub(crate) static GENERAL_WORKERS: AtomicUsize = AtomicUsize::new(0);
pub(crate) static GENERAL_BUSY: AtomicUsize = AtomicUsize::new(0);

/// The most pipelines waiting at once since the workers last ran out.
pub(crate) static PEAK: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
mod tests;
