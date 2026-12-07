//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content and by the translator
//! (the BLAKE3 of its sources) and its settings, so a changed translator
//! never serves an old translation. Entries go through
//! `victory-pipeline`'s content-addressed cache, which writes them
//! atomically; an entry that does not read back is translated again.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too, and [`FORMAT`] raised.

use std::path::PathBuf;
use std::sync::{Condvar, Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};

use victory_pipeline::{Cache, Converter};
use victory_shader::emit::{HostShader, StaticSampler, UserData};
use victory_shader::resource::RootIndexedView;
use victory_shader::{HwStage, RootType};

/// The form of an entry. This file is not part of the translator's
/// fingerprint (`build.rs`), so a change to `encode` or `decode` that old
/// entries do not read back right must raise it.
pub(crate) const FORMAT: u32 = 1;

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

/// Keeps translated shaders in `dir` from now on.
/// `VICTORY_SHADER_CACHE_DAYS=n`: entries not used for `n` days are removed,
/// on a thread of their own (a folder kept every translation each translator
/// change made: 77,082 entries, 2.7 GB).
pub fn use_shader_cache(dir: PathBuf) {
    #[cfg(windows)]
    crate::pipeline::samplers::use_folder(dir.with_file_name("pipelines"));
    match Cache::open(dir) {
        Ok(cache) => {
            let days = std::env::var("VICTORY_SHADER_CACHE_DAYS").ok().and_then(|v| v.parse::<u64>().ok());
            if let Some(days) = days.filter(|&d| d > 0) {
                let cache = cache.clone();
                let max_age = std::time::Duration::from_secs(days * 24 * 60 * 60);
                let _ = std::thread::Builder::new()
                    .name("shader cache prune".into())
                    .spawn(move || {
                        cache.prune(max_age);
                    });
            }
            let _ = CACHE.set(cache);
        }
        Err(e) => tracing::warn!(error = %e, "no shader cache"),
    }
}

/// What this build translates shaders with: the hash of the translator's
/// sources and the entry form. A cache made under another one holds nothing
/// this build reads (every key differs), so play mode clears it at the start.
pub fn translator_id() -> String {
    format!("{} {FORMAT}", env!("VICTORY_TRANSLATOR"))
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// The switches that pick the form of a translation, by name and value in its
/// key. Without them there, a run with `VICTORY_WAVE_WIDE=0` was served the
/// translations an earlier run of the same executable had cached with the
/// switch unset. Runs with `VICTORY_LOOPS_WAVE=0`, `VICTORY_LDS_FIRST_INIT=0`
/// (the water light's tests, #739), `VICTORY_LDS_INIT_HOIST=0`,
/// `VICTORY_HDR_CLAMP=0`, `VICTORY_SAMPLED_MARKS=1` or `VICTORY_DEFRAG=0` still
/// were. The other switches the translator reads are in the key another way or
/// change no translation: the tests check each of them.
const KEYED: [&str; 50] = [
    "VICTORY_WAVE_WIDE",
    "VICTORY_WATER_VOLUME_PORTALS",
    "VICTORY_WATER_NORMAL_GUARD",
    "VICTORY_WAVE_DEEP_SKIPS",
    "VICTORY_WAVE_OWN_BITS",
    "VICTORY_WAVE_LOCAL",
    "VICTORY_LDS_WRITE_ONLY_OK",
    "VICTORY_LDS_LAST_RESORT",
    "VICTORY_WAVE_WIDE_FALLBACK",
    "VICTORY_WAVE_WIDE_FALLBACK_SKIP",
    "VICTORY_F16_NEAREST",
    "VICTORY_FILTER_3D",
    "VICTORY_HELPER_OWN",
    "VICTORY_FIRSTLANE_OWN",
    "VICTORY_FIRST_HALF",
    "VICTORY_STRICT_JOINS",
    "VICTORY_UNIFORM_LOADS",
    "VICTORY_MESH_OUTPUT_STRICT",
    "VICTORY_BVH_FENCES",
    "VICTORY_BVH_BOUNDS",
    "VICTORY_BVH_MISS",
    "VICTORY_GLASS_MISS_CLEAR",
    "VICTORY_SHADOW_RAYS_LIT",
    "VICTORY_NAN_SCRUB",
    "VICTORY_MEMORY_NEAR",
    "VICTORY_MESH_LINK",
    "VICTORY_QUAD_DIVERGENT",
    "VICTORY_THREAD_TICKET",
    "VICTORY_LDS_LOOP_ATOMICS",
    "VICTORY_LDS_BOUNDS",
    "VICTORY_LDS_BOUNDS_EXEMPT",
    "VICTORY_LDS_MESH_FREE",
    "VICTORY_RAW_HIGH",
    "VICTORY_LOOPS_WAVE",
    "VICTORY_LDS_FIRST_INIT",
    "VICTORY_LDS_INIT_HOIST",
    "VICTORY_HDR_CLAMP",
    "VICTORY_SAMPLED_MARKS",
    "VICTORY_DEFRAG",
    "VICTORY_SAFE_SINGLE_WAVE",
    "VICTORY_CODE_TABLE_AFTER",
    "VICTORY_WAVE_FOLDED",
    "VICTORY_WAVE_FOLDED_ONLY",
    "VICTORY_WAVE_FOLDED_SKIP",
    "VICTORY_WAVE_PAIR",
    "VICTORY_WAVE_PAIR_NOT",
    "VICTORY_MINMAX_NONZERO",
    "VICTORY_MED3_CLAMP",
    "VICTORY_MUL_SELF",
    "VICTORY_VMEM_ALIGN4",
];

/// What identifies a translation beside its container: the translator
/// (the BLAKE3 of its sources, `build.rs`), the settings it runs with, and
/// what it was told of the host. Not our executable: a rebuild of anything
/// else used to translate every shader again.
fn build() -> [u8; 32] {
    // The view heap's null slot differs by host GPU: a translation cached
    // without the clamp must not be served (`host_settings` below).
    crate::descriptor::host::probe_view_limit();
    static FIXED: OnceLock<Vec<u8>> = OnceLock::new();
    let fixed = FIXED.get_or_init(|| {
        let limit = victory_shader::emit::loop_limit();
        if limit != victory_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::warn!(
                limit,
                "VICTORY_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut bytes = env!("VICTORY_TRANSLATOR").as_bytes().to_vec();
        bytes.extend_from_slice(&FORMAT.to_le_bytes());
        bytes.extend_from_slice(&limit.to_le_bytes());
        // Which group barriers wait is part of the translation too.
        bytes.push(victory_shader::emit::group_sync());
        // So are the switches that pick the form of a translation ([`KEYED`]).
        for name in KEYED {
            bytes.extend_from_slice(name.as_bytes());
            append_setting_value(&mut bytes, std::env::var_os(name).as_deref());
        }
        // `VICTORY_BVH_MISS` is in that list by its value, but whether rays
        // miss every node is that and the title's builder being off
        // (`victory_shader::emit::bvh_miss`). `victory play` sets the switch
        // always and the menu's RAY TRACING sets the builder: under one key
        // a run with the builder was served the translations of the runs
        // without it, and a run without it those of a run with. Keyed only
        // where the switch is set: the caches of runs without it are what
        // they were. With `VICTORY_HW_RT=1` the fallback misses whatever the
        // switch says (`victory_shader::emit::bvh_miss`): keyed then too, so a
        // run with `VICTORY_BVH_MISS=0` or unset is not served the walks of
        // the builds before (the switch's value alone said "walk").
        if std::env::var_os("VICTORY_BVH_MISS").is_some_and(|v| v == "1") || victory_shader::emit::hw_rt() {
            bytes.extend_from_slice(if victory_shader::emit::bvh_miss() { b"rays miss every node\0".as_slice() } else { b"rays walk: the builder runs\0" });
        }
        // So is whether pixel programs keep the console's early depth test
        // (`VICTORY_EARLY_DEPTH=1`): only while it is on, so that the
        // translations cached without it are still served without it.
        if victory_shader::emit::early_depth() {
            tracing::info!(
                "VICTORY_EARLY_DEPTH=1: pixel programs whose console code tests depth before them get the host's early depth-stencil test"
            );
            bytes.extend_from_slice(b"VICTORY_EARLY_DEPTH=1");
            bytes.push(0);
        }
        // And the NaN scrub (`VICTORY_NAN_SCRUB=1`), only while it is on, as above.
        if std::env::var_os("VICTORY_NAN_SCRUB").is_some_and(|v| v == "1") {
            bytes.extend_from_slice(b"VICTORY_NAN_SCRUB=1");
            bytes.push(0);
        }
        // And sampled-slot marks (`VICTORY_SAMPLED_MARKS=1`): shaders translated
        // with root UAV `u251` (`SLOT_SAMPLED`) must never be served when the
        // switch is off, or `draw` leaves the root UAV unbound and the GPU faults.
        if victory_shader::emit::sampled_marks_on() {
            bytes.extend_from_slice(b"VICTORY_SAMPLED_MARKS=1");
            bytes.push(0);
        }
        // And which clean-up passes ran over the translated code.
        bytes.extend_from_slice(&victory_shader::emit::shader_opt().to_le_bytes());
        // Ray-tracing node tests answering no hit (`VICTORY_BVH_NO_HIT=1`,
        // opt-in; off by default and never active with `VICTORY_BVH_BUILDER=1`).
        // Keyed only when active so default full-traversal caches stay valid.
        if victory_shader::emit::bvh_no_hit() {
            bytes.extend_from_slice(b"VICTORY_BVH_NO_HIT=1\0");
        }
        // Renderer port 5 (`VICTORY_PORT_CBV=1`): constant buffers read as raw
        // bytes. Only when on, so the translations cached without it keep
        // their key.
        if victory_shader::emit::constants_raw() {
            bytes.extend_from_slice(b"VICTORY_PORT_CBV=1");
        }
        // Hardware ray tracing (`VICTORY_HW_RT=1`): traversal loops lifted to
        // `RayQuery`. Only when on, as above.
        if victory_shader::emit::hw_rt() {
            bytes.extend_from_slice(b"VICTORY_HW_RT=1\0");
            // `VICTORY_HW_RT_LIFT=0` (diagnostic): no loop lifted. Only when
            // set, so the lifted translations keep their key.
            if !victory_shader::emit::hw_rt_lift() {
                bytes.extend_from_slice(b"VICTORY_HW_RT_LIFT=0\0");
            }
        }
        bytes
    });
    let mut hash = blake3::Hasher::new();
    hash.update(fixed);
    if let Some(scale) = victory_shader::emit::fog_scatter_scale() {
        hash.update(b"VICTORY_FOG_SCATTER");
        hash.update(&scale.to_bits().to_le_bytes());
    }
    if let Some(knee) = victory_shader::emit::particle_knee() {
        hash.update(b"VICTORY_PARTICLE_KNEE");
        hash.update(&knee.to_bits().to_le_bytes());
    }
    for value in victory_shader::emit::host_settings() {
        hash.update(&value.to_le_bytes());
    }
    *hash.finalize().as_bytes()
}

/// Unset can select a built-in policy while an explicitly empty value opts out.
/// Encode presence separately. Environment values cannot contain a NUL.
fn append_setting_value(bytes: &mut Vec<u8>, value: Option<&std::ffi::OsStr>) {
    bytes.push(b'=');
    bytes.push(u8::from(value.is_some()));
    if let Some(value) = value {
        bytes.extend_from_slice(value.as_encoded_bytes());
    }
    bytes.push(0);
}

/// What tells one set of translations from another ([`build`]).
pub(crate) fn translation() -> [u8; 32] {
    build()
}

/// Puts the translation of `container` into the cache before any title asks
/// for it (`victory shaders`): whether it was there already, or why it does
/// not translate. The host is opened first, as a run does: what the card
/// can do decides the form of some programs.
pub fn precompile(container: &[u8]) -> Result<bool, String> {
    let _ = crate::host::host();
    let misses = MISSES.load(Ordering::Relaxed);
    host_shader(container)?;
    // (Counts other threads' misses too: the caller only adds them up.)
    Ok(MISSES.load(Ordering::Relaxed) == misses)
}

/// Translations the pipeline workers run at once, when
/// `VICTORY_TRANSLATE_JOBS` is set: `n`, or `auto` for the host's
/// processors less the title's (an Xbox Series title has 7 cores, 14
/// threads), at least one. Unset, the workers translate as many as they
/// are. The title's own threads never wait here: a draw that asks for a
/// shader first translates it at once.
const TITLE_THREADS: usize = 14;

struct Turns {
    limit: usize,
    busy: Mutex<usize>,
    free: Condvar,
}

struct Turn<'a>(&'a Turns);

impl Turns {
    fn new(limit: usize) -> Self {
        Self { limit: limit.max(1), busy: Mutex::new(0), free: Condvar::new() }
    }

    fn take(&self) -> Turn<'_> {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        while *busy >= self.limit {
            busy = self.free.wait(busy).unwrap_or_else(|e| e.into_inner());
        }
        *busy += 1;
        Turn(self)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        self.0.free.notify_one();
    }
}

/// A turn to translate when this is a pipeline worker (`pipeline::make`)
/// and `VICTORY_TRANSLATE_JOBS` asks for a limit.
fn worker_turn() -> Option<Turn<'static>> {
    static TURNS: OnceLock<Option<Turns>> = OnceLock::new();
    if !std::thread::current().name().is_some_and(|n| n.starts_with("victory-pipelines-")) {
        return None;
    }
    let turns = TURNS.get_or_init(|| {
        let asked = std::env::var("VICTORY_TRANSLATE_JOBS").ok()?;
        let processors = std::thread::available_parallelism().map_or(2, |n| n.get());
        let limit = match asked.trim() {
            "auto" => processors.saturating_sub(TITLE_THREADS),
            n => n.parse().ok()?,
        };
        tracing::info!(limit = limit.max(1), "translations at once on the pipeline workers");
        Some(Turns::new(limit))
    });
    turns.as_ref().map(Turns::take)
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    shader_variant(container, None)
}

pub(crate) enum MeshLink<'a> {
    Pixel { masked: bool },
    Mesh(Option<&'a [u8]>),
}

pub(crate) fn linked_shader(container: &[u8], link: MeshLink<'_>) -> Result<HostShader, String> {
    shader_variant(container, Some(link))
}

/// The translation of a pixel shader container for draws under the
/// console's sample mask (`victory_shader::emit::with_pixel_mask`), cached
/// apart from its plain one.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn host_shader_masked(container: &[u8]) -> Result<HostShader, String> {
    shader_variant_as(container, None, true)
}

fn shader_variant(container: &[u8], link: Option<MeshLink<'_>>) -> Result<HostShader, String> {
    shader_variant_as(container, link, false)
}

fn variant_masked(link: Option<&MeshLink<'_>>, masked: bool) -> bool {
    masked || matches!(link, Some(MeshLink::Pixel { masked: true }))
}

fn variant_key(
    base: [u8; 32],
    link: Option<&MeshLink<'_>>,
    masked: bool,
) -> [u8; 32] {
    let masked = variant_masked(link, masked);
    let mut key = base;
    if let Some(link) = link {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&key);
        match link {
            MeshLink::Pixel { .. } => {
                hasher.update(b"linked pixel");
            }
            MeshLink::Mesh(pixel) => {
                hasher.update(b"linked mesh");
                if let Some(pixel) = pixel {
                    hasher.update(pixel);
                }
            }
        }
        key = *hasher.finalize().as_bytes();
    }
    if masked {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&key);
        hasher.update(b"pixel-mask");
        key = *hasher.finalize().as_bytes();
    }
    key
}

fn shader_variant_as(container: &[u8], link: Option<MeshLink<'_>>, masked: bool) -> Result<HostShader, String> {
    let masked = variant_masked(link.as_ref(), masked);
    use victory_shader::emit;
    // (The container's name as run logs give it, for the settings that name programs.)
    let translate = |c: &[u8]| {
        let _turn = worker_turn();
        let hash = blake3::hash(c).to_hex();
        let run = || match &link {
            None => emit::translate(c),
            Some(MeshLink::Pixel { .. }) => emit::link_pixel(c),
            Some(MeshLink::Mesh(pixel)) => emit::link_mesh(c, *pixel),
        };
        emit::with_program(&hash[..16], || {
            let out = if masked { emit::with_pixel_mask(run) } else { run() };
            // (The programs still held to their header's LDS size, to find the face ones
            // missing from the exempt list.)
            #[cfg(feature = "diagnostics")]
            if emit::lds_clamped() > 0 {
                tracing::info!(
                    shader = %&hash[..16],
                    accesses = emit::lds_clamped(),
                    mesh = emit::lds_clamped_mesh(),
                    "LDS bounds kept"
                );
            }
            out
        })
        .map_err(|e| e.to_string())
    };
    let key = variant_key(build(), link.as_ref(), masked);
    let shader = match CACHE.get() {
        Some(cache) => cached(cache, &key, container, translate),
        None => translate(container),
    }?;
    // Its static samplers into the list every process makes them from.
    #[cfg(windows)]
    crate::pipeline::samplers::know(&shader.static_samplers);
    Ok(shader)
}

/// The cache entry's converter: the build and the container in, the
/// encoded translation out, retaining the shader for the caller.
struct Translate<F> {
    translate: F,
    produced: Mutex<Option<HostShader>>,
}

impl<F: Fn(&[u8]) -> Result<HostShader, String>> Translate<F> {
    fn convert_container(&self, container: &[u8]) -> anyhow::Result<Vec<u8>> {
        let shader = (self.translate)(container).map_err(anyhow::Error::msg)?;
        let encoded = encode(&shader);
        *self.produced.lock().unwrap_or_else(|e| e.into_inner()) = Some(shader);
        Ok(encoded)
    }
}

impl<F: Fn(&[u8]) -> Result<HostShader, String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        "shader.dxil"
    }
    fn version(&self) -> u32 {
        // The build fingerprint in the input does the versioning.
        1
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        let container = input
            .get(32..)
            .ok_or_else(|| anyhow::anyhow!("missing shader build fingerprint"))?;
        self.convert_container(container)
    }

    fn convert_chunks(&self, chunks: &[&[u8]]) -> anyhow::Result<Vec<u8>> {
        match chunks {
            // The build fingerprint goes into the hash, and the translator reads the original bytes.
            [build, container] if build.len() == 32 => self.convert_container(container),
            [input] => self.convert(input),
            _ => self.convert(&chunks.concat()),
        }
    }
}

fn cached(
    cache: &Cache,
    build: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    let mut converter = Translate {
        translate,
        produced: Mutex::new(None),
    };
    let chunks = [&build[..], container];
    let mut hit = None;
    let published = cache.get_or_convert_checked_chunks(&converter, &chunks, |path| {
        let Some(shader) = std::fs::read(path).ok().and_then(|bytes| decode(&bytes)) else {
            return false;
        };
        if !victory_shader::emit::sampled_marks_on() && shader.root_uavs.contains(&victory_shader::emit::SLOT_SAMPLED) {
            tracing::debug!(
                entry = %entry_name(path),
                "shader cache entry carries SLOT_SAMPLED while VICTORY_SAMPLED_MARKS=0; translating again"
            );
            return false;
        }
        hit = Some(shader);
        true
    });
    if let (Some(shader), Ok(path)) = (hit, &published) {
        HITS.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(entry = %entry_name(path), "shader from the cache");
        return Ok(shader);
    }

    if let Some(shader) = converter.produced.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
        MISSES.fetch_add(1, Ordering::Relaxed);
        match published {
            Ok(path) => tracing::debug!(entry = %entry_name(&path), "shader translated and cached"),
            Err(error) => tracing::debug!(%error, "shader translated, cache write failed"),
        }
        return Ok(shader);
    }
    Err(format!("{:#}", published.expect_err("successful conversion retains its shader")))
}

/// An entry's name without the folders above it (they are the user's).
fn entry_name(path: &std::path::Path) -> String {
    let parent = path.parent().and_then(|p| p.file_name()).unwrap_or_default();
    format!("<path>/{}/{}", parent.to_string_lossy(), path.file_name().unwrap_or_default().to_string_lossy())
}

const MAGIC: &[u8; 4] = b"VSH1";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Exact VSH1 serialized size: ten fixed words, byte payloads and records.
fn encoded_len(s: &HostShader) -> usize {
    40 + s.dxil.len()
        + 16 * s.user_data.len()
        + 16 * s.samplers.len()
        + 40 * s.static_samplers.len()
        + s.root_cbvs.len()
        + s.root_srvs.len()
        + s.root_uavs.len()
        + 20 * s.root_indexed_views.len()
        + ray_queries_len(&s.ray_queries)
}

/// With `VICTORY_HW_RT=1`: the ray queries' record after the rest, none for
/// a program without any (so the entries of every other one are as before).
fn ray_queries_len(q: &victory_shader::emit::RayQueries) -> usize {
    if *q == victory_shader::emit::RayQueries::default() {
        return 0;
    }
    16 + 12 * q.tlas_srvs.len() + q.why.as_ref().map_or(0, String::len)
}

/// Little-endian words and length-prefixed lists.
fn encode(s: &HostShader) -> Vec<u8> {
    // Allocate once; avoid growing and copying a potentially large DXIL
    // payload when its metadata is appended.
    let mut out = Vec::with_capacity(encoded_len(s));
    out.extend_from_slice(MAGIC);
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    let q = &s.ray_queries;
    if ray_queries_len(q) > 0 {
        word(&mut out, q.tlas_srvs.len() as u32);
        for &(tlas, table, dword) in &q.tlas_srvs {
            word(&mut out, u32::from(tlas));
            word(&mut out, u32::from(table));
            word(&mut out, dword);
        }
        word(&mut out, u32::from(q.found[0]) | u32::from(q.found[1]) << 16);
        word(&mut out, u32::from(q.lifted[0]) | u32::from(q.lifted[1]) << 16);
        let why = q.why.as_deref().unwrap_or("");
        word(&mut out, why.len() as u32);
        out.extend(why.as_bytes());
    }
    out
}

fn decode(bytes: &[u8]) -> Option<HostShader> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        // Reject impossible record counts before allocation or iteration.
        // Division avoids overflow even when a corrupt count is u32::MAX.
        fn count(&mut self, stride: usize) -> Option<usize> {
            let n = self.word()? as usize;
            (n <= self.0.len() / stride).then_some(n)
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.count(16)?;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.count(16)?;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.count(40)?;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.count(20)?;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let mut ray_queries = victory_shader::emit::RayQueries::default();
    if !r.0.is_empty() {
        let n = r.count(12)?;
        for _ in 0..n {
            ray_queries.tlas_srvs.push((
                u8::try_from(r.word()?).ok()?,
                u8::try_from(r.word()?).ok()?,
                r.word()?,
            ));
        }
        let (found, lifted) = (r.word()?, r.word()?);
        ray_queries.found = [found as u16, (found >> 16) as u16];
        ray_queries.lifted = [lifted as u16, (lifted >> 16) as u16];
        let why = r.list()?;
        if !why.is_empty() {
            ray_queries.why = Some(String::from_utf8(why).ok()?);
        }
    }
    r.0.is_empty().then_some(HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        ray_queries,
    })
}

#[cfg(test)]
mod tests;
