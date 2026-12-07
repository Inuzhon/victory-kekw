use super::*;

/// What the user asked for, read from the environment once.
#[derive(Clone, Debug)]
pub struct Asked {
    pub dlss: bool,
    pub framegen: bool,
    pub mode: Mode,
    pub preset: u32,
    pub dir: PathBuf,
    /// `VICTORY_DLSS_JITTER` and `VICTORY_DLSS_MV`: sign or scale fixes.
    pub jitter: [f32; 2],
    pub mvec: [f32; 2],
    /// `VICTORY_DLSS_REACTIVE=0`: the reactive mask is not given to DLSS.
    pub reactive: bool,
    /// `VICTORY_STREAMLINE_LOG=<folder>`: Streamline's own log there, verbose.
    pub log_dir: Option<PathBuf>,
    /// `VICTORY_FRAMEGEN_HUDLESS=0`: with frame generation, no colour
    /// without the interface is copied or tagged where the title draws its
    /// interface into the frame (Series X).
    pub hudless: bool,
    /// `VICTORY_STREAMLINE_PRESENT=1`: with DLSS and no frame generation,
    /// our swap chain is Streamline's proxy of it, so that Streamline sees
    /// the presents (its bookkeeping per frame).
    pub present_hook: bool,
    /// `VICTORY_FSR_FRAMEGEN=1`: AMD FSR 3 frame generation where DLSS Frame
    /// Generation does not run ([`fsr`]), from `fidelityfx_dir`
    /// (`VICTORY_FIDELITYFX_DIR`).
    pub fsr_framegen: bool,
    pub fidelityfx_dir: PathBuf,
    /// The Series S profile (the caller sets it; from the environment,
    /// `VICTORY_MENU_CONSOLE=series-s`). Without DLSS the title's own
    /// FidelityFX upscales, made for the Series S sizes only: FSR 3 frame
    /// generation, which needs that upscaling, runs on Series X with DLSS only.
    pub series_s: bool,
}

/// What [`init`] made available: the upscaling (the title's renderer may be
/// patched to the FidelityFX path for it) and frame generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Available {
    pub dlss: bool,
    pub framegen: bool,
    /// AMD's DLLs for FSR 3 frame generation are in (it runs if DLSS Frame
    /// Generation does not).
    pub fsr_framegen: bool,
}

/// One upscaling the title asked for: a FidelityFX `ffxDispatch` of an
/// upscale, in its own terms (`victory_hle::modules::fidelityfx` reads it).
#[derive(Clone, Copy, Debug)]
pub struct Upscale {
    /// The FidelityFX context.
    pub context: usize,
    /// The title's command list.
    pub list: *const Object,
    /// Colour, depth, motion vectors, exposure, reactive mask, transparency
    /// and composition mask, output: the title's resource (null if none) and
    /// the FidelityFX state it is in.
    pub resources: [(*const Object, u32); 7],
    pub camera: plan::Camera,
    pub pre_exposure: f32,
    pub frame_ms: f32,
    pub view_space_to_meters: f32,
}

pub struct Library(pub(crate) windows_sys::Win32::Foundation::HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owns the reference LoadLibraryExW took.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0) };
    }
}

/// The library's exported functions.
pub struct Sl {
    pub(super) _library: Library,
    pub(super) init: abi::SlInit,
    pub(super) is_feature_supported: abi::SlIsFeatureSupported,
    pub(super) evaluate_feature: abi::SlEvaluateFeature,
    pub(super) free_resources: abi::SlFreeResources,
    pub(super) set_tag_for_frame: abi::SlSetTagForFrame,
    pub(super) get_feature_requirements: abi::SlGetFeatureRequirements,
    pub(super) get_feature_version: abi::SlGetFeatureVersion,
    pub(super) upgrade_interface: abi::SlUpgradeInterface,
    pub(super) set_constants: abi::SlSetConstants,
    pub(super) get_native_interface: abi::SlGetNativeInterface,
    pub(super) get_feature_function: abi::SlGetFeatureFunction,
    pub(super) get_new_frame_token: abi::SlGetNewFrameToken,
    pub(super) set_d3d_device: abi::SlSetD3DDevice,
    pub(super) shutdown: abi::SlShutdown,
}

/// What is on once the library is in: the switches and the features found.
pub struct Plan {
    pub(super) asked: Asked,
    pub(super) dlss: bool,
    pub(super) framegen: bool,
}

/// The per-feature functions, once the device is set.
#[derive(Default)]
pub struct Functions {
    pub(super) dlss_optimal: Option<abi::SlDlssGetOptimalSettings>,
    pub(super) dlss_set_options: Option<abi::SlDlssSetOptions>,
    pub(super) dlssg_set_options: Option<abi::SlDlssgSetOptions>,
    pub(super) dlssg_get_state: Option<abi::SlDlssgGetState>,
    pub(super) reflex_set_options: Option<abi::SlReflexSetOptions>,
    pub(super) pcl_set_marker: Option<abi::SlPclSetMarker>,
}

/// Streamline's proxies kept for frame generation: the device that made the
/// direct queue and the queue the swap chain is made on.
pub struct Proxies {
    pub(super) _device: ID3D12Device,
    pub(super) queue: ID3D12CommandQueue,
}

/// Library calls that are not thread safe, and what the upscaling keeps
/// between frames, one caller at a time.
#[derive(Default)]
pub struct Calls {
    /// What DLSS answered by output size and mode: the optimal render size and the
    /// mode's minimum and maximum (none where it answered no size). Which size a scene
    /// gets is decided from these each frame, with that frame's render size.
    pub(super) optimal: Vec<([u32; 2], u32, Option<[[u32; 2]; 3]>)>,
    /// The mode, sizes and preset the last options named.
    pub(super) last: Option<(u32, [u32; 2], [u32; 2])>,
    /// Frame generation: on, the frames for each rendered one last asked of it (0 off), and
    /// the frame whose simulation began.
    pub(super) framegen_on: bool,
    pub(super) framegen_times: u32,
    pub(super) simulating: Option<u32>,
    /// Whether Reflex low latency is on ([`set_reflex`]).
    pub(super) reflex_on: bool,
}

/// What [`load_and_init`] found out: what is available, and why anything asked
/// for was declined.
#[derive(Default)]
pub struct InitOutcome {
    pub(super) available: Available,
    pub(super) no_dlss: Option<NoDlss>,
    pub(super) no_dlss_fg: Option<NoDlssFg>,
}

/// What the start found out about frame generation on this card ([`notice`]).
pub struct Facts {
    pub(super) adapter: String,
    /// Why DLSS upscaling is not running (`None`: it runs).
    pub(super) no_dlss: Option<NoDlss>,
    /// Why DLSS Frame Generation is not running (`None`: not asked or supported).
    pub(super) no_dlss_fg: Option<NoDlssFg>,
    pub(super) dlss_fg_asked: bool,
    pub(super) dlss_fg_supported: bool,
    /// MFG Unlocker loaded ([`mfg_loaded`]): it answers for DLSS Frame
    /// Generation itself, whatever the card's driver says.
    pub(super) mfg_loaded: bool,
    pub(super) fsr_asked: bool,
    pub(super) fsr_loaded: bool,
    /// FSR 3 frame generation was asked and stays off: DLSS upscaling is not running.
    pub(super) fsr_needs_dlss: bool,
}

/// Depth and motion as DLSS saw them, before another title pass can reuse the textures.
pub struct FgSnapshot {
    pub(super) descriptions: [D3D12_RESOURCE_DESC; 2],
    pub(super) textures: [ID3D12Resource; 2],
    pub(super) retire_after: AtomicU64,
}

/// The inputs of an upscaling for frame generation.
pub struct Noted {
    pub(super) id: u64,
    pub(super) depth: Source,
    pub(super) motion: Source,
    pub(super) camera: plan::Camera,
    pub(super) frame_ms: f32,
    pub(super) view_space_to_meters: f32,
    pub(super) pose: Option<fsr::camera::Pose>,
}

/// What FSR 3 frame generation reads at a present ([`fresh_inputs`]): depth
/// and motion vectors with the D3D12 states they are in then.
pub struct Inputs {
    pub(crate) depth: (ID3D12Resource, u32),
    pub(crate) motion: (ID3D12Resource, u32),
    pub(crate) camera: plan::Camera,
    pub(crate) frame_ms: f32,
    pub(crate) view_space_to_meters: f32,
    pub(crate) pose: Option<fsr::camera::Pose>,
}

/// What [`record`] recorded.
pub struct Recorded {
    pub(super) mode: u32,
    pub(super) optimal: Option<[u32; 2]>,
    /// Another mode or size than the last time.
    pub(super) changed: bool,
    pub(super) jitter: [f32; 2],
    pub(super) mvec_scale: [f32; 2],
    /// Recorded with the card's memory past its budget ([`evaluated`]).
    pub(super) over_budget: bool,
}

/// A copy of a presented texture taken in front of the interface composite.
pub struct Copied {
    pub(super) id: u64,
    /// The host texture copied (its address).
    pub(super) target: usize,
    pub(super) texture: ID3D12Resource,
}

/// The two textures the copies go to in turn (a present reads one while the
/// next frame's lists may already be recorded), with their size and format.
pub struct HudlessTextures {
    pub(super) size: [u32; 2],
    pub(super) format: i32,
    pub(super) textures: [ID3D12Resource; 2],
}

/// The planes a present shows (Series S: the scene and the interface over
/// it), the host states they are in, and the back buffer's size.
pub struct Planes<'a> {
    pub base: (&'a ID3D12Resource, u32),
    pub overlay: Option<(&'a ID3D12Resource, u32)>,
    pub size: [u32; 2],
}

/// What [`present_begins`] began, for [`present_ends`].
pub struct Presenting {
    pub(super) token: *mut abi::FrameToken,
    pub(super) frame: u32,
    pub(super) snapshot: Option<Arc<FgSnapshot>>,
}

/// The watch on frame generation showing one frame a present: presents in a row so far, and
/// switches in a row that did not bring the generated frames back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stuck {
    pub(super) count: u32,
    pub(super) tries: u32,
}


/// What became of an upscaling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// DLSS does it: the title's own must not run.
    Dlss,
    /// Only noted for frame generation: the title's own runs.
    Noted,
    /// Neither: the title's own runs. Why, for the log.
    No(&'static str),
}

/// Why DLSS upscaling is not running: the notice must not blame a card that
/// has DLSS when it was only turned off, its files were not found, or the
/// driver/OS is too old.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NoDlss {
    /// Not asked (F1 > DLSS > OFF, or VICTORY_DLSS unset).
    TurnedOff,
    /// Asked, but Streamline's files did not load.
    FilesMissing,
    /// Driver is too old (`sl::Result::eErrorDriverOutOfDate`).
    DriverOutOfDate,
    /// Windows version is too old (`sl::Result::eErrorOSOutOfDate`).
    OsOutOfDate,
    /// Asked and loaded, and the card does not support it.
    Card,
    /// Asked and loaded, and Streamline declined it for another reason.
    Other(i32),
}

/// Why DLSS Frame Generation is not running: the notice must not tell an RTX
/// 40/50 owner "not on this card" when Windows HAGS is off or the driver/OS
/// needs an update.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NoDlssFg {
    /// Streamline's files did not load.
    FilesMissing,
    /// Submission line (`VICTORY_THIN=1` or `VICTORY_ASYNC_SUBMIT=1`) is off.
    NeedsSubmissionLine,
    /// Windows Hardware-accelerated GPU Scheduling (HAGS) is off (`code 4`).
    HardwareSchedulingOff,
    /// NVIDIA driver is too old (`code 2`).
    DriverOutOfDate,
    /// Windows version is too old (`code 3`).
    OsOutOfDate,
    /// The GPU does not support DLSS Frame Generation (`codes 6, 7, 32`).
    Card,
    /// Another Streamline error (see log).
    Other(i32),
}

/// A texture frame generation reads at the present, and the state it is in
/// then: a title texture's host copy (in the state the lists submitted so
/// far left it in), or one of the check's ([`check`]) in a fixed state.
#[derive(Clone)]
pub enum Source {
    Host(Arc<crate::resource::HostTexture>),
    Snapshot(Arc<FgSnapshot>, usize),
    Fixed(ID3D12Resource, u32),
}

pub enum FramegenReading {
    Off,
    /// The latest count reported by Streamline after presenting.
    Dlss(Option<u32>),
    /// The FSR backend enables 2x but exposes no presented-frame counter.
    Fsr,
}


/// Colour, depth, motion vectors, exposure, reactive mask, (transparency),
/// output: the host textures DLSS is given and the states they are in.
pub type Textures = [Option<(ID3D12Resource, u32)>; 7];


/// Where `sl.interposer.dll` is looked for without `VICTORY_STREAMLINE_DIR`.
pub const DEFAULT_DIR: &str = r"nvidia-sdk\Streamline\bin\x64";

pub const INTERPOSER: &str = "sl.interposer.dll";

/// The project id NGX is given (engine "custom", no NVIDIA application id).
pub const PROJECT_ID: &CStr = c"6f0d7b2e-3a41-4c1e-9b57-2d8e4f1a9c30";

pub const ENGINE_VERSION: &CStr = c"VIctory 0.1";

/// The viewport of the upscaling; frame generation wants 0.
pub const VIEWPORT_DLSS: u32 = 1;

pub const VIEWPORT_FG: u32 = 0;

pub const COLOUR: usize = 0;

pub const DEPTH: usize = 1;

pub const MOTION: usize = 2;

pub const EXPOSURE: usize = 3;

pub const REACTIVE: usize = 4;

pub const OUTPUT: usize = 6;

/// Failed evaluations from which DLSS is given up, if they are nine in
/// ten of the evaluations recorded.
pub const NGX_FAILED_ENOUGH: u64 = 90;

/// The translated shaders' shader model (6.6, `ResourceDescriptorHeap[]`).
pub const SHADER_MODEL_NEEDED: (u32, u32) = (6, 6);

/// How many title presents after the last sign of a movie frame generation
/// stays off. A movie decoder can hold a plane for several presents, and the
/// upload can be recorded a list or two before the present that shows it.
/// The lease is in presents, not milliseconds: the title can present at 250
/// frames a second in the menu and at 12 in the world, and an async present
/// worker must not re-decide it after a wall-clock deadline has passed.
pub const MOVIE_PLANE_HOLD_FRAMES: u64 = 4;

/// A Bink handle can stay open long after its last frame (a looping background
/// movie decoded early, or a close that never reaches the wrapper). Classing
/// every present as a movie for the whole life of the handle retired FSR 3 at
/// the first movie in the fresh retest and never let it re-arm: log 13403 and
/// every line after, "0 presents with it on, 416 off", while two handles were
/// still open. Every Bink sign extends this lease instead; quiet handles stop
/// holding frame generation off.
///
/// The frame part keeps queued presents classed the same as when they were
/// taken (the worker must not re-decide a present after a wall-clock deadline).
/// It alone was 1,200 presents, which is ~5 s in the 250-present/s menu but
/// ~100 s in the measured 12-present/s gameplay: after the movie closed at
/// 00:46:33 there were 0 Bink signs and 0 plane notes, yet every line still
/// held 13-15 presents off. The wall-clock part caps that tail at 5 s from the
/// last Bink sign, matching the old menu behaviour, while every real movie
/// frame keeps renewing it. Both are checked at the title's Present, so the
/// answer still travels unchanged to the async worker and FSR.
pub const BINK_IDLE_HOLD_FRAMES: u64 = 1200;

pub const BINK_IDLE_HOLD_MS: u64 = 5000;

/// How recent an upscaling of the scene keeps the movie gate open ([`scene_upscaled_lately`]):
/// a few frames at the slowest rates the title plays at.
pub const SCENE_UPSCALED_MS: u64 = 250;

/// Streamline's "warning: out of VRAM" (`sl::Result::eWarnOutOfVRAM`).
pub const OUT_OF_VRAM: i32 = 39;

/// The title's interface composite where the interface is no plane of the
/// present (Series X): one triangle that blends the interface target
/// (3840x2160, premultiplied) over the frame's colour, with these vertex and
/// pixel shaders, the frame's last draw into the texture it presents. Seen
/// in every frame listing of 2026-11-26 (stock 3840x2160 output: once a
/// frame, after the scene's composite into the same texture) and bound from
/// frame 3 on in the 1440p runs with DLSS; `draw::State::native_frontend_viewport`
/// (DexNom's) names the same draw.
pub const INTERFACE_COMPOSITE: [&str; 2] = ["0602c2384acbb3b2", "a78d088fa55aa495"];

pub const HUD_COPIES: usize = 0;

pub const HUD_TAGGED: usize = 1;

pub const HUD_MISSING: usize = 2;

pub const HUD_COMPOSITES: usize = 3;

pub const HUD_AGAIN: usize = 4;

pub const HUD_OTHERS: usize = 5;

pub const T_BEFORE: usize = 0;

pub const T_MARKERS: usize = 1;

pub const T_PRESENT: usize = 2;

pub const T_PRESENT_LONGEST: usize = 3;

pub const T_AFTER: usize = 4;

pub const T_STATE: usize = 5;

pub const T_UPSCALE: usize = 6;

pub const T_UPSCALE_LOCK: usize = 7;

pub const T_COPY: usize = 8;

// The driver returns a u32. Two values outside that range distinguish an
// accepted change of mode from a measurement of zero or one shown frame.
pub const FG_DISABLED: u64 = u64::MAX;

pub const FG_AWAITING_SAMPLE: u64 = u64::MAX - 1;

/// Switches in a row that do not bring the generated frames back before it is left as it is:
/// with the title's window not in front it shows one frame a present until it is again, and a
/// switch does not change that (45 switches in one run of 2026-11-28, all without focus).
pub const REARM_TRIES: u32 = 3;

pub const SHADER_READ: u32 = 0xc0;

pub const UNORDERED: u32 = 0x8;

pub const COPY_DEST: u32 = 0x400;


pub static SL: OnceLock<Sl> = OnceLock::new();

pub static PLAN: OnceLock<Plan> = OnceLock::new();

pub static FUNCTIONS: OnceLock<Functions> = OnceLock::new();

pub static DLSS_READY: AtomicBool = AtomicBool::new(false);

pub static FG_READY: AtomicBool = AtomicBool::new(false);

pub static PROXIES: OnceLock<Proxies> = OnceLock::new();

/// Our present goes through Streamline's swap chain.
pub static SWAP_CHAIN_PROXIED: AtomicBool = AtomicBool::new(false);

/// Our swap chain is Streamline's proxy of it ([`present_hooked`]).
pub static PRESENT_HOOKED: AtomicBool = AtomicBool::new(false);

pub static CALLS: Mutex<Calls> = Mutex::new(Calls {
    optimal: Vec::new(),
    last: None,
    framegen_on: false,
    framegen_times: 0,
    simulating: None,
    reflex_on: false,
});

// Counters since the last frame-rate line: upscalings done by DLSS, failed,
// left to the title; presents with frame generation on and off, frames it
// reported shown; and in all.
pub static EVALUATED: AtomicU64 = AtomicU64::new(0);

pub static FAILED: AtomicU64 = AtomicU64::new(0);

pub static FORWARDED: AtomicU64 = AtomicU64::new(0);

pub static FG_ON: AtomicU64 = AtomicU64::new(0);

pub static FG_OFF: AtomicU64 = AtomicU64::new(0);

pub static FG_SHOWN: AtomicU64 = AtomicU64::new(0);

pub static EVALUATED_ALL: AtomicU64 = AtomicU64::new(0);

/// Of the upscalings done by DLSS, those Streamline recorded with the card's
/// memory past its budget ([`evaluated`]): since the last frame-rate line,
/// and in all.
pub static OVER_BUDGET: AtomicU64 = AtomicU64::new(0);

pub static OVER_BUDGET_ALL: AtomicU64 = AtomicU64::new(0);

/// The driver's DLSS refused the evaluations Streamline gave it ("NGX
/// evaluate feature failed", reported through [`log_message`]), and how
/// many. Once nearly every one fails ([`dlss_failing`]), DLSS is left alone
/// for the run and the title's own FidelityFX upscales again: a refused
/// evaluation leaves the output as it was, so the screen stayed black with
/// the sound and subtitles running (#449: an RTX 5060 Ti with the NVIDIA
/// App's DLSS override, which loads its own Streamline plugins and asked
/// every DLSS mode for a 2560x1440 render while the title rendered
/// 1280x720; 599 of about 600 evaluations failed with 0xbad00005).
pub static NGX_FAILED: AtomicU64 = AtomicU64::new(0);

pub static DLSS_GIVEN_UP: AtomicBool = AtomicBool::new(false);

pub static FG_STATUS: AtomicU32 = AtomicU32::new(0);

/// Presents with frame generation on, and frames it showed, in all.
pub static FG_ON_ALL: AtomicU64 = AtomicU64::new(0);

pub static FG_SHOWN_ALL: AtomicU64 = AtomicU64::new(0);

/// Upscalings noted so far (their ids).
pub static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// [`check`] presents from its one thread, with nothing else submitting.
pub static CHECKING: AtomicBool = AtomicBool::new(false);

/// MFG Unlocker is in this process: [`load_mod`] loaded it. Its wrapping of NVIDIA's frame
/// generation is what may make DLSS Frame Generation run on a card the driver says has none.
/// The launcher's variable alone proves nothing — the DLL can fail to load, and the launcher
/// only reports that on the console.
pub static MFG_LOADED: AtomicBool = AtomicBool::new(false);

/// Streamline's watchdog noticed that the combined diagnostic skipped its present hook.
pub static CHECK_PRESENT_MISSING: AtomicBool = AtomicBool::new(false);

pub static FACTS: OnceLock<Facts> = OnceLock::new();

/// Whether DLSS is to take the title's upscale dispatches (`VICTORY_DLSS=1`
/// and Streamline loaded).
/// The last frame DLSS upscaled: its mode, the scene's size, the output's,
/// the preset and when (for the F3 panel).
pub static LAST_UPSCALE: std::sync::Mutex<Option<(u32, [u32; 2], [u32; 2], u32, std::time::Instant)>> = std::sync::Mutex::new(None);

pub static FG_SNAPSHOT_FENCE: OnceLock<ID3D12Fence> = OnceLock::new();

pub static FG_SNAPSHOT_NEXT_PRESENT: AtomicU64 = AtomicU64::new(0);

pub static FG_SNAPSHOT_SIGNALLED: AtomicU64 = AtomicU64::new(0);

pub static MOVIE_PLANE_UNTIL_FRAME: AtomicU64 = AtomicU64::new(0);

pub static BINK_IDLE_UNTIL_FRAME: AtomicU64 = AtomicU64::new(0);

pub static BINK_IDLE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

/// Bink movies open in the title. Counted for diagnostics only: the gate uses
/// the bounded lease above, not this handle count.
pub static BINK_MOVIES_OPEN: AtomicUsize = AtomicUsize::new(0);

pub static BINK_MOVIES_OPENED: AtomicU64 = AtomicU64::new(0);

pub static BINK_MOVIES_CLOSED: AtomicU64 = AtomicU64::new(0);

pub static MOVIE_PLANE_NOTES: AtomicU64 = AtomicU64::new(0);

pub static MOVIE_BINK_NOTES: AtomicU64 = AtomicU64::new(0);

pub static MOVIE_PLANE_TAKES: AtomicU64 = AtomicU64::new(0);

pub static MOVIE_PLANE_MISSES: AtomicU64 = AtomicU64::new(0);

pub static PENDING: Mutex<Vec<Noted>> = Mutex::new(Vec::new());

/// The latest upscaling submitted, and the one the last present tagged.
pub static SUBMITTED: Mutex<Option<Noted>> = Mutex::new(None);

pub static PRESENTED_ID: AtomicU64 = AtomicU64::new(0);

pub static HUDLESS_WANTED: AtomicBool = AtomicBool::new(false);

/// The host textures of the last presents (their addresses): the textures
/// the title presents (it has two, in turn).
pub static SHOWN: [std::sync::atomic::AtomicUsize; 4] = [const { std::sync::atomic::AtomicUsize::new(0) }; 4];

pub static SHOWN_NEXT: AtomicU32 = AtomicU32::new(0);

/// The copies recorded in lists not submitted yet, and those submitted and
/// not presented yet, in submission order.
pub static HUD_PENDING: Mutex<Vec<Copied>> = Mutex::new(Vec::new());

pub static HUD_SUBMITTED: Mutex<Vec<Copied>> = Mutex::new(Vec::new());

pub static HUD_NEXT_ID: AtomicU64 = AtomicU64::new(0);

pub static HUD_TEXTURES: Mutex<Option<HudlessTextures>> = Mutex::new(None);

// Since the last line about it (every ten seconds): copies recorded, presents
// tagged with one, presents with frame generation on that had none, composite
// draws, those after a copy in their list, draws of other pipelines into a
// presented texture.
pub static HUD_COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

// Since the last frame-rate line, microseconds: on the presenting thread
// before the present (of them in the latency markers), in the present call
// (and the longest), after it (of them asking frame generation's state); on
// the threads that record upscalings, recording one (of them waiting for our
// lock); recording the copy of the colour without the interface.
pub static TIMES: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

/// Frames shown for each one rendered, as last given to frame generation.
pub static FG_TIMES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(2);

/// What is asked of frame generation now: 0 off, 2..6 frames shown for each one rendered;
/// `u32::MAX`: not asked yet (then [`framegen_times`], the start's).
pub static FG_WANTED: AtomicU32 = AtomicU32::new(u32::MAX);

pub static FG_PER: AtomicU64 = AtomicU64::new(FG_DISABLED);

/// Presents in a row in which DLSS Frame Generation, on and asked for 2 or more frames,
/// showed only the rendered one; at [`rearm_after`] of them it is switched off and on again.
/// Seen 2026-11-27 on an RTX 4070: after Streamline's "Couldn't lock the mutex on sync
/// present - will skip the present" it stayed on with status 0 and showed one frame a
/// present for minutes, until the next switch.
pub static FG_STUCK: AtomicU32 = AtomicU32::new(0);

/// Times frame generation was switched off and on again for that.
pub static FG_REARMS: AtomicU32 = AtomicU32::new(0);

/// Of them, in a row since frame generation last showed more than one frame a present.
pub static FG_TRIES: AtomicU32 = AtomicU32::new(0);

/// The host device was made for [`check`].
pub static CHECK_DEVICE: AtomicBool = AtomicBool::new(false);
