//! Texture contents the title writes itself (decision 0007, "Texture
//! memory"): streamed pages, layout-library copies, movie frames, glyph
//! atlases. Such a texture lives in console memory in its tiled layout;
//! before a submission samples its host copy, the memory is detiled into a
//! staging buffer when its content changed, and the staging buffer is
//! copied into the host texture.
//!
//! "Changed" means a page of the memory was written since the last detiling
//! ([`crate::watch`]), in write-watched memory; in physical-page views,
//! which cannot be watched, a content hash of the whole memory at every
//! submission that samples it.
//!
//! shortcut: a change detiles the whole texture, not the pages written.
//! Only textures read through descriptor tables are brought up to date
//! (directly indexed views are not known per draw); plane 0 is uploaded
//! (every mip and array slice), depth and stencil planes are not.

pub(crate) mod ahead;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

mod upload;
mod write;
mod staging;

pub(crate) use upload::*;
pub(crate) use write::*;
pub(crate) use staging::*;

use windows::Win32::Graphics::Direct3D12::*;

use crate::host::{HostList, host};
use crate::object::This;
use windows_sys::Win32::System::ProcessStatus::PSAPI_WORKING_SET_EX_INFORMATION;


/// A texture's upload state: the staging buffer laid out as the host
/// texture's subresources, and what was last detiled.
pub(crate) struct Staging {
    /// A buffer of its own, or the block [`Staging::piece`] is part of.
    buffer: ID3D12Resource,
    /// Where in `buffer` it begins (the footprints count from there).
    base: u64,
    /// Back in the pool with the last list that names it.
    _piece: Option<crate::pool::StagingPiece>,
    /// Its bytes.
    #[cfg(feature = "diagnostics")]
    size: u64,
    data: *mut u8,
    footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
    rows: Vec<u32>,
    layout: victory_formats::texture::Layout,
    /// Mips per array slice, of the title's texture.
    mips: u32,
    /// The first of them that is read and uploaded
    /// (`crate::resource::held_only`), the one the host copy begins at, and
    /// the bytes of title memory read.
    first: u32,
    level0: u32,
    read: usize,
    /// Which host copy it uploads into, and what that is told to hold.
    serial: u64,
    holds: Arc<crate::resource::Holds>,
    /// Made by the pass over textures picked by index, for one upload
    /// ([`once`]): read when the list is submitted, and never looked at again.
    once: std::sync::atomic::AtomicBool,
    /// The staging buffer's bytes (counted in `STAGED` while it lives).
    bytes: u64,
    memory: *const u8,
    last: Mutex<Last>,
    /// Whether the staging buffer was detiled since a submitted list last
    /// uploaded it, and whether one has uploaded it at all: a list records
    /// the upload only then. (Every list that sampled a title texture
    /// uploaded all of it again, changed or not: 5,411 subresource copies
    /// of 1,120 textures in one frame of run 18.)
    dirty: std::sync::atomic::AtomicBool,
    uploaded: std::sync::atomic::AtomicBool,
    /// When a list last recorded a use of it (`crate::host::moment`).
    used: std::sync::atomic::AtomicU64,
    /// How many bytes of the texture's memory were mapped when a list last
    /// recorded an upload of it ([`fill_unlocked`]; 0: not asked).
    expected: std::sync::atomic::AtomicU64,
    /// Levels on demand (`crate::tiles`): the texture's host copy was made
    /// without memory of its own when the staging buffer was made.
    on_demand: bool,
    /// For such a texture: the levels that were the title's at the last
    /// detiling (a bit a level; the staging buffer holds zeros for the
    /// others), and what that was judged by ([`Staging::judgement`]).
    detiled: std::sync::atomic::AtomicU32,
    judged: [std::sync::atomic::AtomicU64; 2],
    /// For such a texture: when an upload last left a held level without
    /// tiles (`crate::host::moment`, never 0; 0: none did). The upload is
    /// recorded again about a second later if the card has room by then
    /// ([`upload`]).
    waiting: std::sync::atomic::AtomicU64,
    /// Recorded for a one-shot decoration bake (`BAKING`): submission-time
    /// refresh must wait for title memory to stop remapping
    /// (`title_memory_reading`) instead of taking `no_wait()` /
    /// `refresh_unlocked()` or the 30-frame partial-read throttle.
    exact: std::sync::atomic::AtomicBool,
    /// Detiled on the card (`crate::gpudetile`, `VICTORY_GPU_DETILE`):
    /// `buffer` then holds the title's bytes as they lie in its memory
    /// (and the levels' mask and the pattern tables after them), and this
    /// what the card detiles them into and the list copies from.
    gpu: Option<Gpu>,
}

/// A texture's detiling on the card ([`Staging::gpu`]).
struct Gpu {
    /// Device-local, laid out as `footprints`; in the common state between
    /// submissions.
    linear: ID3D12Resource,
    /// Its pool size ([`linear_buffer`]; 0: not pooled).
    pooled: u64,
    raw: crate::gpudetile::Raw,
    jobs: Vec<crate::gpudetile::Job>,
    /// The submission whose prelude last recorded the detiling (one
    /// detiling serves every list of a submission: they all copy what the
    /// staging buffer holds when the submission runs).
    recorded: std::sync::atomic::AtomicU64,
}

/// Device-local buffers of [`Gpu::linear`] nothing holds, by size.
static SPARE_LINEAR: Mutex<(std::collections::BTreeMap<u64, Vec<SpareLinear>>, u64)> =
    Mutex::new((std::collections::BTreeMap::new(), 0));

const LINEAR_ITEM_MOST: u64 = 64 << 20;
const LINEAR_POOL_MOST: u64 = 256 << 20;

struct SpareLinear(ID3D12Resource);
// SAFETY: a device-local buffer only lists name.
unsafe impl Send for SpareLinear {}

/// Since the last frame-rate line, of detiling on the PC: the time it took
/// (microseconds, all threads), the bytes of title memory detiled, the
/// textures.
pub(crate) static DETILED: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
/// Since the last frame-rate line: the bytes detiled either way, by
/// swizzle mode (`victory_formats::texture::Swizzle` numbers 0 to 27).
pub(crate) static BY_MODE: [std::sync::atomic::AtomicU64; 28] = [const { std::sync::atomic::AtomicU64::new(0) }; 28];

/// What a texture's staging buffer holds: the hash of the memory detiled
/// (memory not watched), or the write-watch asking it was detiled after.
#[derive(Default)]
pub(crate) struct Last {
    hash: Option<Digest>,
    asked: u64,
    /// The frame a partly mapped texture was last read in.
    partial: Option<u64>,
    /// Until this frame a guarded texture is hashed at every check: its
    /// first checks, and after the hash found a change the guard had not
    /// seen ([`hot_textures`]). 0: not checked under the guard yet.
    hot_until: u64,
    /// Linear planes the CPU writes ([`Staging::movie_plane`]): the digest of
    /// the memory at the last asking ([`Staging::plane_unchanged`]), the frame
    /// of that asking and what it found, how many askings in a row found it
    /// changed, and the frame until which it is taken as changing unasked.
    plane: Option<Digest>,
    plane_frame: u64,
    plane_same: bool,
    plane_changes: u32,
    plane_trust_until: u64,
    /// Signature of the bytes that filled the last upload at submission.
    plane_uploaded: Option<Digest>,
    /// Recorded uploads whose source has yet to be filled.
    plane_pending: usize,
}

impl Last {
}

/// A list can be recorded ahead of submission, or be reset without executing.
/// Keep its pending upload separate from the last snapshot used for reuse.
struct PlaneUpload {
    staging: Arc<Staging>,
    reuse: bool,
    pending: std::cell::Cell<bool>,
}

impl PlaneUpload {

}

impl Drop for PlaneUpload {
    fn drop(&mut self) {
        if self.pending.get() {
            self.staging.last.lock().unwrap_or_else(|e| e.into_inner()).plane_pending -= 1;
        }
    }
}

/// Since the start: uploads of linear CPU-written planes recorded, uploads
/// skipped because memory had not changed, and skipped bytes.
static PLANES: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Frames a guarded texture is hashed at every check from its first check,
/// and after the hash found a change the guard did not see.
const HOT_FRAMES: u64 = 64;

/// Every how many frames a partly mapped texture is read while the guards
/// see no write to it (reading around unmapped pages is slow).
const PARTIAL_EVERY: u64 = 30;

// SAFETY: the staging mapping is written only at submission, under
// `last`'s lock; the title memory is only read.
unsafe impl Send for Staging {}
// SAFETY: as above.
unsafe impl Sync for Staging {}

static STAGING: Mutex<Option<HashMap<usize, Arc<Staging>>>> = Mutex::new(None);

/// The buffer a texture the host writes is copied through into the texture
/// of a view the title placed in its memory in another format
/// ([`alias`]): every level of every layer as each of the two formats lays
/// it out for a copy (the same bytes: the texels are as wide), the written
/// texture's layout first. No buffer when the two formats copy straight
/// into each other ([`direct`]).
struct Through {
    buffer: Option<ID3D12Resource>,
    parts: Vec<(
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    )>,
}

impl Through {
}

/// One part of a [`Through`]: its layout in the written texture's format,
/// then in the read one's.
type AliasPart = (D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_PLACED_SUBRESOURCE_FOOTPRINT);

#[cfg(test)]
mod alias_layout_tests;

/// Since the start: alias layouts made again because the textures they
/// were made for changed ([`through_fits`]).
static THROUGH_STALE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The most levels times layers [`alias`] copies (a cube of nine levels).
const ALIAS_PARTS: u32 = 54;

// SAFETY: a device-local buffer only lists record copies with.
unsafe impl Send for Through {}
// SAFETY: as above.
unsafe impl Sync for Through {}

/// The copy buffers of [`alias`], by the placed view's texture.
static THROUGH: Mutex<Option<HashMap<usize, Arc<Through>>>> = Mutex::new(None);

/// Since the last frame-rate line, with [`no_wait`]: refreshes that read
/// through the kernel because title memory was being remapped, and those
/// left for the next refresh because a page was not there; staging buffers
/// filled from the pages there ([`fill_unlocked`]), and of them those that
/// got less than was mapped (their slots are looked at again).
pub(crate) static UNLOCKED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last frame-rate line, exact refreshes (for a bake) that found
/// the runtime remapping title memory ([`exact_unlocked`]): read whole
/// through the kernel without waiting, and those that had to wait (a page
/// was not there).
pub(crate) static EXACT_UNLOCKED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the last frame-rate line, of texture refreshes on every thread, in
/// microseconds: waiting for the texture's own lock (another thread is
/// refreshing the same texture), asking the write watch and the guards,
/// waiting for title memory to hold still (the lock the runtime takes
/// alone while it remaps, `crate::watch::title_memory_reading`), and the
/// refreshes in all.
///
/// While the world streams in, the frame line's "textures" is seconds a
/// frame in some runs and tenths in others for the same megabytes (2,566
/// ms for 110 MB in run 93, 314 ms for 132 MB in run 91; before these
/// counters, runs 81, 83, 85 and 94 each had lines of 1.5-2.9 s), and the
/// submitting thread is not running while it lasts (run 93: 240-310 ms of
/// its own time a frame beside 1,100-1,800 ms of "textures"): it waits.
/// These say for what.
pub(crate) static REFRESH_WAITS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

thread_local! {
    /// Room to read a texture's memory into: one buffer per submitting
    /// thread. Each texture kept its own, a second copy in memory of every
    /// write-watched or partly mapped texture ever sampled, for the run.
    static READ: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Staging buffers alive (also those only a list still holds) and their
/// bytes.
static STAGED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

impl Drop for Staging {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        STAGED[0].fetch_sub(1, Relaxed);
        STAGED[1].fetch_sub(self.bytes, Relaxed);
        if let Some(gpu) = &self.gpu
            && gpu.pooled != 0
        {
            let mut all = SPARE_LINEAR.lock().unwrap_or_else(|e| e.into_inner());
            if all.1 + gpu.pooled <= LINEAR_POOL_MOST {
                all.1 += gpu.pooled;
                all.0.entry(gpu.pooled).or_default().push(SpareLinear(gpu.linear.clone()));
            }
        }
    }
}

/// Staging buffers let go as idle since the start, and their bytes.
static LET_GO: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Textures the host GPU wrote by a copy or resolve: their contents are on
/// the host, not in title memory, which stays as it was.
static HOST_WRITTEN: std::sync::RwLock<Option<std::collections::HashSet<usize>>> = std::sync::RwLock::new(None);

/// The title memory of textures the host copied into, by address: bytes
/// and description words 4, 6, 7 and 8 (width, height, layers and levels,
/// format).
static HOST_WRITTEN_AT: Mutex<std::collections::BTreeMap<u64, (u64, u32, u32, u32, u32, usize)>> =
    Mutex::new(std::collections::BTreeMap::new());

/// Views made after the host copied into the texture at their memory, of
/// another block format (`crate::resource::texture_at`): by view, the
/// texture their levels are taken from at their first use ([`seed_pending`]).
/// Behind a `RwLock`: asked of every texture read on every recording
/// thread (two to five times cheaper than a `Mutex` with eight of them
/// asking, 2026-11-29 under Wine), written only when a view is seeded or forgotten.
static SEEDS: std::sync::RwLock<Option<HashMap<usize, usize>>> = std::sync::RwLock::new(None);

thread_local! {
    /// The thread records uploads for a draw that bakes from them.
    pub(crate) static BAKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The thread records the upload of a texture picked by index, of which
    /// that many bytes were found mapped just now (`u64::MAX`: not asked).
    pub(crate) static PICKING: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// See [`digest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Digest(u128);

thread_local! {
    /// Set by [`upload_from`] when it found or made the texture's staging
    /// buffer (its upload is recorded or checked at submission): for a
    /// caller that must know the upload happened.
    pub(crate) static UPLOAD_STAGED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the prelude of the list being submitted records the upload into
/// a host texture ([`PreludeUpload::finish_refresh`]): `Some(first upload)`
/// when it was never uploaded or its staging buffer was detiled since the
/// last upload; `None` when the host texture holds what the staging buffer
/// holds. (Ported from Belobug/VIctory-Belobug-AMD 5d6bd84.)
fn claim_upload(uploaded: &std::sync::atomic::AtomicBool, dirty: &std::sync::atomic::AtomicBool) -> Option<bool> {
    use std::sync::atomic::Ordering::AcqRel;
    let was_uploaded = uploaded.swap(true, AcqRel);
    let was_dirty = dirty.swap(false, AcqRel);
    (!was_uploaded || was_dirty).then_some(!was_uploaded)
}

/// A title texture a list samples, its upload decided at the list's
/// submission ([`prelude_uploads`]): its staging buffer, its host copy (both
/// held by the list until it is reset), and its levels on demand. (Ported
/// from Belobug/VIctory-Belobug-AMD 5d6bd84, without its texture store's
/// prefill, which this tree does not have.)
#[derive(Clone)]
pub(crate) struct PreludeUpload {
    staging: Arc<Staging>,
    pub(crate) copy: Arc<crate::resource::HostTexture>,
    on_demand: Option<crate::resource::OnDemand>,
    /// The title's texture, for the check at submission that the host has
    /// not written it since the list was recorded ([`host_written`]).
    resource: usize,
}

impl PreludeUpload {

}

/// Textures a host copy or resolve wrote, by a list already submitted
/// ([`host_write_listed`]).
static WRITE_SUBMITTED: Mutex<Option<std::collections::HashSet<usize>>> = Mutex::new(None);

/// Uploads from title memory found, at their list's submission, to come
/// after a host write of the same texture submitted before them: [found,
/// skipped].
pub(crate) static UPLOADS_OVER_WRITES: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// The guard's predicates: an upload buffer of 64-bit values, used in turn.
pub(crate) struct Predicates {
    buffer: ID3D12Resource,
    at: usize,
}
// SAFETY: the buffer is a COM object safe across threads; `at` is its
// persistent mapping, written one 64-bit value per slot.
unsafe impl Send for Predicates {}
unsafe impl Sync for Predicates {}
const PREDICATE_SLOTS: u64 = 1 << 18;

/// Levels on demand: the levels a list claimed for its zeros
/// (`crate::tiles::Tiled::claim`), held by the list's submission-time
/// step. A list that is reset without having been submitted gives the
/// claim up, or the next list that writes those levels would send no zeros
/// and what its write does not cover would be what the tiles' last owner
/// left.
struct Claimed {
    on_demand: crate::resource::OnDemand,
    fresh: u32,
    ran: std::sync::atomic::AtomicBool,
}

impl Drop for Claimed {
    fn drop(&mut self) {
        if self.fresh != 0
            && !*self.ran.get_mut()
            && let Some(tiled) = self.on_demand.tiled()
        {
            tiled.unclaim(self.fresh);
        }
    }
}

#[cfg(test)]
mod movie_plane_tests;

impl Staging {

}

/// Adds the time since its start to [`DETILED`] when dropped (the PC's
/// detile returns early on a refused subresource).
struct DetileTimed(std::time::Instant);

impl Drop for DetileTimed {
    fn drop(&mut self) {
        DETILED[0].fetch_add(self.0.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

const KERNEL_PAGE: usize = 4096;

#[cfg(test)]
mod title_memory_tests;

/// [`claim_upload`] (ported from Belobug/VIctory-Belobug-AMD 5d6bd84).
#[cfg(test)]
mod prelude_upload_tests;

/// How long this PC's card takes to make the allocations a staged texture needs, for
/// `cargo test -p victory-gpu allocation_costs -- --ignored --nocapture`.
#[cfg(test)]
mod allocation_costs;

#[cfg(test)]
mod partial_tests;

#[cfg(test)]
mod alias_copy_tests;

#[cfg(test)]
mod spare_linear_tests;
