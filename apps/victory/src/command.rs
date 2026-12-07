use super::*;

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub(crate) enum Command {
    /// Summarise one PE image: headers, sections, imports, TLS, build id.
    Inspect {
        file: PathBuf,
        /// List every imported function.
        #[arg(long)]
        imports: bool,
        /// List every exported function.
        #[arg(long)]
        exports: bool,
    },
    /// Aggregate the imports of every PE image under the given paths and
    /// show which ones our runtime covers. Defaults to the configured
    /// game and test-title directories.
    Census {
        paths: Vec<PathBuf>,
        /// Do not count host pass-through as covered.
        #[arg(long)]
        strict: bool,
        /// List every missing `dll!function`, most used first.
        #[arg(long)]
        missing: bool,
    },
    /// List the `dll!export` pairs an import library describes.
    LibExports {
        lib: PathBuf,
        /// List every export, not just per-DLL counts.
        #[arg(long)]
        list: bool,
    },
    /// Find shader containers in files or directories (also inside engine
    /// archives, if uncompressed) and report their layout.
    ShaderInfo {
        paths: Vec<PathBuf>,
        /// Print one line per container found.
        #[arg(long)]
        verbose: bool,
        /// Also list the decoded native instructions (implies --verbose).
        #[arg(long)]
        disasm: bool,
    },
    /// Compare a DXIL replacement's interface with a VIctory host translation.
    #[cfg(windows)]
    ShaderReplacementCheck {
        original: PathBuf,
        replacement: PathBuf,
    },
    /// Run every shader found (containers, SGD5 files) through the
    /// translator and report what it cannot handle yet.
    Translate {
        paths: Vec<PathBuf>,
        /// Check emitted DXIL with dxil.dll's validator (`VICTORY_DXIL`,
        /// else the newest Windows SDK's).
        #[arg(long)]
        validate: bool,
        /// Also create a host D3D12 pipeline for each emitted shader.
        #[arg(long)]
        pipelines: bool,
        /// Print one line per program and outcome.
        #[arg(long)]
        list: bool,
        /// List resource declarations that could not be tied to a traced use, by shader hash.
        #[arg(long, conflicts_with = "warm")]
        resource_audit: bool,
        /// Positive worker count (defaults to every logical core).
        #[arg(long)]
        jobs: Option<NonZeroUsize>,
        /// Warm the run's shader cache: a file of shader hashes (the 16
        /// hex digits a run's log names a shader by, anywhere in a line);
        /// the containers with those hashes are translated into the
        /// cache and nothing else is done. Set `VICTORY_HOST_WAVE` and
        /// `VICTORY_VIEW_LIMIT` to what the run's log says of the host.
        #[arg(long)]
        warm: Option<PathBuf>,
    },
    /// Translate every shader found (as `translate` finds them) into the
    /// shader cache, so that no run has to: a few minutes, once per change
    /// of the translator.
    Shaders {
        paths: Vec<PathBuf>,
        /// Positive worker count (defaults to every logical core).
        #[arg(long)]
        jobs: Option<NonZeroUsize>,
    },
    /// Make the host pipelines of every pipeline the title ever created
    /// (runs with `VICTORY_PIPELINE_BOOK=1` write them down), so that the
    /// driver's cache on disk has them before a run needs one: once per change
    /// of the translator or the driver. Goes on where it was stopped. One that
    /// ended a process is left out (`warm-bad.txt`) until the translator, the
    /// driver or the card changes; `VICTORY_WARM_BAD=0` tries those again too.
    #[cfg(windows)]
    Warm {
        /// Processes at once (default: two thirds of the logical cores).
        #[arg(long)]
        jobs: Option<usize>,
        /// At most this many pipelines.
        #[arg(long)]
        limit: Option<usize>,
        /// Those made before too, and those that ended a process.
        #[arg(long)]
        again: bool,
        /// Only the pipelines requested or slow to build in earlier runs.
        #[arg(long)]
        used: bool,
        /// (What the processes it starts are given.)
        #[arg(long, hide = true)]
        these: Option<String>,
    },
    /// Preload: `shaders` and then `warm` over the title's folder, and the
    /// pipelines a run makes while it loads stored in the pipeline library
    /// the runs start with; what they say is shown as they go (the F1 menu's "PRELOAD SHADERS" has the
    /// launcher do this before the title starts). A while, maybe long on
    /// slower hardware; an update of the translator or the driver needs it
    /// again. Stopped, it goes on where it was the next time.
    #[cfg(windows)]
    Preload {
        /// Incrementally prepare title shaders and the recorded loading/slow pipelines.
        #[arg(long)]
        startup: bool,
        /// Show progress in a small desktop notification.
        #[arg(long)]
        notify: bool,
        /// The title's folder (default: the configured game folder).
        paths: Vec<PathBuf>,
        /// Threads and processes for each of its steps, to leave the rest of
        /// the PC free (default: `VICTORY_PRELOAD_JOBS`, else each step's
        /// own: every core to translate, two thirds of them to make).
        #[arg(long)]
        jobs: Option<usize>,
        /// Only the pipelines earlier runs drew with. This is also the
        /// default when an earlier run has written a used-pipeline list.
        #[arg(long, conflicts_with = "all")]
        used: bool,
        /// Warm every known pipeline, even when a used-pipeline list exists.
        #[arg(long)]
        all: bool,
    },
    /// Delete the shaders and pipelines made so far from the cache (the F1
    /// menu's "CLEAR SHADER CACHE" has the launcher do this before the title
    /// starts again). The translated title, settings, saves and logs stay;
    /// shaders are made again as the game goes, or with `preload`.
    #[cfg(windows)]
    ClearShaders,
    /// Play: the title with this fork's settings, as a start with no
    /// command at all does (a double click on the program beside the
    /// title's `game_scarlett_master.exe`). F1 in the game is the settings
    /// menu, F3 the stats panel.
    #[cfg(windows)]
    Play(play::Play),
    /// Rank shaders requested in recorded play sessions.
    #[cfg(windows)]
    ShaderUsage {
        #[arg(long, default_value_t = 25)]
        top: usize,
    },
    /// Fetch NVIDIA's DLSS and frame generation files from NVIDIA's GitHub
    /// (about 70 MB) to where `play` looks for them.
    #[cfg(windows)]
    GetDlss,
    /// Fetch AMD's FSR 3 frame generation files from AMD's GitHub (about
    /// 30 MB) to where `play` looks for them: frame generation on cards
    /// without DLSS frame generation.
    #[cfg(windows)]
    GetFsr,
    /// Fetch Microsoft's newer Direct3D 12 runtime (D3D12Core.dll, about
    /// 22 MB from nuget.org) into `D3D12` beside this program: Windows 10,
    /// whose own Direct3D 12 does not run the translated shaders. `play`
    /// does it by itself where it is needed.
    #[cfg(windows)]
    GetD3d12,
    /// Fetch MFG Unlocker (someone else's mod, github.com/dashdogy/MFG-Unlocker,
    /// about 5 MB): DLSS frame generation on RTX 20 and 30 cards, which NVIDIA
    /// does not support. `play` loads it with F1's MFG UNLOCKER on, and fetches
    /// it by itself then.
    #[cfg(windows)]
    GetMfg,
    /// Inspect or set the NVIDIA shader heap for this executable.
    #[cfg(windows)]
    NvProfile {
        /// Set the heap to 1024 or 2048 MiB from an Administrator terminal.
        #[arg(long, value_name = "MIB", conflicts_with = "remove")]
        mb: Option<u32>,
        /// Remove the shader-heap override from this executable's profile.
        #[arg(long)]
        remove: bool,
    },
    /// Show the pads the game would read and, live, what each generic HID
    /// pad (a no-name USB pad and the like) sends: its button numbers, for
    /// `VICTORY_PAD_BUTTONS` in `victory-settings.txt`, its sticks and hat,
    /// and the console pad's buttons they make.
    #[cfg(windows)]
    Pads {
        /// How long to watch, in seconds.
        #[arg(long, default_value_t = 60)]
        seconds: u64,
    },
    /// Print the highest shader model the card the game runs on runs here
    /// (`play` asks it in a process of its own).
    #[cfg(windows)]
    #[command(hide = true)]
    ShaderModel,
    /// Prepare, map and bind a title executable; with --execute, run it.
    Run {
        exe: PathBuf,
        /// What unimplemented imports do when called.
        #[arg(long, value_enum, default_value_t = Unimplemented::Trap)]
        unimplemented: Unimplemented,
        /// Disable host pass-through (everything must be implemented by us).
        #[arg(long)]
        strict: bool,
        /// Actually start the title. Without it, stop after binding.
        #[arg(long)]
        execute: bool,
        /// The console model the title sees (device type, memory).
        #[arg(long, value_enum, default_value_t = Console::SeriesX)]
        console: Console,
        /// Arguments for the title, after `--` (it reads the whole command
        /// line; a title that relaunches itself passes some).
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Run a captured frame's GPU work again (diagnostics builds; see
    /// docs/replay.md).
    #[cfg(all(windows, feature = "diagnostics"))]
    Replay(replay::Replay),
    /// Show the resolved configuration and check it.
    Config,
    /// Check NVIDIA Streamline, DLSS and DLSS Frame Generation on this PC
    /// without the title (`VICTORY_STREAMLINE_DIR`, `VICTORY_DLSS_MODE`,
    /// `VICTORY_DLSS_PRESET`): what loads and what this GPU supports; with
    /// --device, the host device handed over and DLSS run three times on
    /// stand-in textures; with --present too, three seconds of presents with
    /// frame generation in a window of ours.
    #[cfg(windows)]
    UpscalerCheck {
        /// Validate deterministic SR input/output and measure synchronized host latency.
        #[arg(long, conflicts_with_all = ["present", "validate_framegen"])]
        validate: bool,
        /// Strict initialized FG probe; checks SDK frame counts, not physical scanout.
        #[arg(long, conflicts_with = "present")]
        validate_framegen: bool,
        /// Feed actual SR output into the FG probe (static synthetic fixture).
        #[arg(long, requires = "validate_framegen")]
        combined: bool,
        /// Exercise off/on, resize and swap-chain recreation in the FG probe.
        #[arg(long, requires = "validate_framegen")]
        lifecycle: bool,
        /// Base presents per FG phase, including 10 warm-up frames.
        #[arg(long, default_value_t = 90, requires = "validate_framegen", value_parser = clap::value_parser!(u32).range(30..=18000))]
        frames: u32,
        /// Seconds the FG probe keeps warming up for its window to be focused
        /// (DLSS-G makes no frames otherwise; click the window if Windows keeps it behind).
        #[arg(long, default_value_t = 20, requires = "validate_framegen", value_parser = clap::value_parser!(u32).range(0..=300))]
        focus_wait: u32,
        /// Evaluation count for --validate (3 warm-up evaluations, then measurements).
        #[arg(long, default_value_t = 12, requires = "validate", value_parser = clap::value_parser!(u32).range(4..=48))]
        iterations: u32,
        /// The output size, `<width>x<height>`.
        #[arg(long, default_value = "2560x1440")]
        output: String,
        /// Make the host device and run DLSS on it.
        #[arg(long)]
        device: bool,
        /// Present for three seconds with frame generation (with --device).
        #[arg(long)]
        present: bool,
    },
}
