use super::*;

/// How often the separate F2 advisor updates.
pub(crate) const EVERY: Duration = Duration::from_millis(500);

/// A character's dots, and with the space beside and below it.
pub(crate) const GLYPH: (u32, u32) = (5, 7);
pub(crate) const CELL: (u32, u32) = (6, 9);
/// Characters in a line, lines, and the box's rim in dots.
pub(crate) const RIM: u32 = 3;
pub(crate) const LEFT_COLUMN: usize = 34;
pub(crate) const RIGHT_START: usize = LEFT_COLUMN + 2;
pub(crate) const COLUMNS: usize = 68;
pub(crate) const LINES: usize = 9;

/// The texts are put into one of these in turn: the card reads the others,
/// at most half a second old.
pub(crate) const UPLOADS: usize = 4;

pub(crate) fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PANEL"))
}

/// Whether it is shown now.
pub(crate) fn shown() -> &'static AtomicBool {
    static SHOWN: OnceLock<AtomicBool> = OnceLock::new();
    SHOWN.get_or_init(|| AtomicBool::new(asked()))
}

/// F8 or F7 was pressed since the last call, with one of our windows in
/// front: the flush it asks for (`crate::resource::ask_flush`).
pub(crate) fn check_flush_keys() {
    static DOWN: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];
    let mut asked = None;
    let keys = [
        (VK_F8, crate::resource::FLUSH_SOFT),
        (VK_F7, crate::resource::FLUSH_HARD),
    ];
    for (was, (key, kind)) in DOWN.iter().zip(keys) {
        // SAFETY: a plain query.
        let down = unsafe { GetAsyncKeyState(i32::from(key)) } < 0;
        if !was.swap(down, Ordering::Relaxed) && down {
            asked = Some(kind);
        }
    }
    let Some(kind) = asked else { return };
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    if process == std::process::id() {
        crate::resource::ask_flush(kind);
    }
}

/// A box's characters in a line, and lines.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Shape {
    pub(crate) columns: u32,
    pub(crate) lines: u32,
}

/// The numbers panel's box.
pub(crate) const PANEL: Shape = Shape { columns: COLUMNS as u32, lines: LINES as u32 };

/// The box's size in pixels, a dot being `scale` of them each way.
pub(crate) const fn size(shape: Shape, scale: u32) -> (u32, u32) {
    (
        (shape.columns * CELL.0 + 2 * RIM) * scale,
        (shape.lines * CELL.1 + 2 * RIM) * scale,
    )
}

/// Pixels to a dot for a picture that high: a 720-line screenshot of it
/// shows one and a third.
pub(crate) fn scale(height: u32) -> u32 {
    (height / 540).max(1)
}

/// Whether a dot of the picture of `lines` is white.
pub(crate) fn lit(lines: &[String], shape: Shape, x: u32, y: u32) -> bool {
    let (Some(x), Some(y)) = (x.checked_sub(RIM), y.checked_sub(RIM)) else {
        return false;
    };
    if x % CELL.0 >= GLYPH.0 || y % CELL.1 >= GLYPH.1 || x / CELL.0 >= shape.columns || y / CELL.1 >= shape.lines {
        return false;
    }
    let Some(&c) = lines.get((y / CELL.1) as usize).and_then(|l| l.as_bytes().get((x / CELL.0) as usize)) else {
        return false;
    };
    (glyph(c.to_ascii_uppercase())[(y % CELL.1) as usize] >> (GLYPH.0 - 1 - x % CELL.0)) & 1 != 0
}

/// The box as rows of `pitch` bytes.
pub(crate) fn painted(lines: &[String], shape: Shape, scale: u32, colours: [&[u8]; 2], pitch: usize) -> Vec<u8> {
    let (width, height) = size(shape, scale);
    let bytes = colours[0].len();
    let mut out = vec![0; pitch * height as usize];
    for y in 0..height / scale {
        let top = pitch * (y * scale) as usize;
        for x in 0..width / scale {
            let colour = colours[usize::from(lit(lines, shape, x, y))];
            for i in 0..scale {
                let at = top + (x * scale + i) as usize * bytes;
                out[at..at + bytes].copy_from_slice(colour);
            }
        }
        for i in 1..scale as usize {
            out.copy_within(top..top + pitch, top + i * pitch);
        }
    }
    out
}

/// The counters the F2 advisor samples between frame meter reports.
/// They grow, then go back to zero with the report.
#[derive(Clone, Copy, Default)]
pub(crate) struct Counters(pub(crate) [u64; 3]);

impl Counters {
pub(crate) fn now() -> Counters {
        use super::super::CARD_CLOCK_US;
        Counters([
            CARD_CLOCK_US[0].load(Ordering::Relaxed),
            CARD_CLOCK_US[2].load(Ordering::Relaxed),
            crate::draw::dropped_now(),
        ])
    }

    /// What came since `before`, per frame.
pub(crate) fn since(self, before: Counters, frames: f64) -> [f64; 3] {
        let mut out = [0.0; 3];
        for (i, out) in out.iter_mut().enumerate() {
            let (was, is) = (before.0[i], self.0[i]);
            *out = if is >= was { is - was } else { is } as f64 / frames;
        }
        out
    }
}

/// The process's memory in bytes: in physical memory, and committed
/// (private bytes).
pub(crate) fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.WorkingSetSize as u64, c.PagefileUsage as u64)
}

/// The PC's memory in bytes: physical free and in all, and what is left to
/// commit before the system's limit.
pub(crate) fn pc_memory() -> (u64, u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    unsafe { GlobalMemoryStatusEx(&mut m) };
    (m.ullAvailPhys, m.ullTotalPhys, m.ullAvailPageFile)
}

/// CPU time in 100 ns units: this process's (kernel and user), and the
/// whole PC's idle and busy-or-idle (kernel, which holds idle, and user).
pub(crate) fn cpu_times() -> (u64, u64, u64) {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, GetSystemTimes};
    let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    let z = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (z(), z(), z(), z());
    // SAFETY: our own process; room for the answers.
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    let (mut idle, mut sys_kernel, mut sys_user) = (z(), z(), z());
    // SAFETY: room for the answers.
    unsafe { GetSystemTimes(&mut idle, &mut sys_kernel, &mut sys_user) };
    (t(kernel) + t(user), t(idle), t(sys_kernel) + t(sys_user))
}

/// The game's and the PC's CPU use in percent between two [`cpu_times`]
/// `seconds` apart on `cores` logical processors.
pub(crate) fn cpu_percent(before: (u64, u64, u64), now: (u64, u64, u64), seconds: f64, cores: f64) -> (f64, f64) {
    let ours = now.0.saturating_sub(before.0) as f64 / 1e7;
    let game = 100.0 * ours / (seconds * cores).max(1e-9);
    let (idle, all) = (now.1.saturating_sub(before.1) as f64, now.2.saturating_sub(before.2) as f64);
    let pc = if all > 0.0 { 100.0 * (all - idle) / all } else { 0.0 };
    (game.clamp(0.0, 100.0), pc.clamp(0.0, 100.0))
}

/// A report the frame meter already computed for the log.
pub(crate) struct FrameStats {
    pub(crate) fps: f64,
    pub(crate) ms: f64,
    pub(crate) tail_ms: Option<[f32; 3]>,
    pub(crate) gpu_ms: f64,
    pub(crate) wait_ms: f64,
    pub(crate) draws: f64,
    pub(crate) dropped: f64,
    pub(crate) texture_ms: f64,
}

pub(crate) struct Pc {
    pub(crate) cpu: Option<(f64, f64)>,
    pub(crate) process: (u64, u64),
    pub(crate) system: (u64, u64, u64),
    /// Local and non-local DXGI budget and process usage, in bytes.
    pub(crate) video: Option<[[u64; 2]; 2]>,
}

pub(crate) fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1u64 << 30) as f64
}

/// The backend's latest present multiplier is instant, so multiplying it by
/// the rendered FPS in the meter's window is an estimate.
pub(crate) fn generated(fps: f64, reading: crate::streamline::FramegenReading) -> String {
    use crate::streamline::FramegenReading;
    match reading {
        FramegenReading::Off => "FRAME GEN OFF".to_owned(),
        FramegenReading::Dlss(None) => "DLSS FG WAITING FOR PRESENT".to_owned(),
        FramegenReading::Dlss(Some(per)) => {
            format!("DLSS FG {per}X  EST {:.1} FPS", fps * f64::from(per))
        }
        FramegenReading::Fsr => "FSR 3 FG TARGET 2X".to_owned(),
    }
}

/// The upscaling line: DLSS's mode and preset, or that the title's own
/// upscaling runs.
pub(crate) fn upscaler(dlss: Option<(&str, Option<char>)>) -> String {
    match dlss {
        Some((mode, Some(preset))) => format!("DLSS {mode}  PRESET {preset}").to_uppercase(),
        Some((mode, None)) => format!("DLSS {mode}").to_uppercase(),
        None => "DLSS OFF  THE TITLE UPSCALES".to_owned(),
    }
}

pub(crate) fn ray_tracing() -> &'static str {
    // Which ray tracing runs: the card's own (DXR, `VICTORY_HW_RT=1`), ours
    // in shaders (`VICTORY_BVH_BUILDER=1`), or none.
    if crate::hwrt::active() {
        "RT HARDWARE (DXR)"
    } else if crate::asked_for!("VICTORY_BVH_BUILDER") {
        "RT SOFTWARE"
    } else {
        "RT OFF"
    }
}

pub(crate) fn text(frame: FrameStats, pc: Pc, output: (u32, u32)) -> [String; LINES] {
    let console = match crate::console::current() {
        crate::console::Console::SeriesS => "SERIES S",
        crate::console::Console::SeriesX => "SERIES X",
    };
    let dlss = crate::streamline::upscaled_lately();
    let (w, h) = output;
    let picture = match dlss {
        Some((_, [in_w, in_h], _, _)) => format!("SCENE {in_w}X{in_h} > {w}X{h}"),
        None => format!("OUTPUT {w}X{h}"),
    };
    let tail = match frame.tail_ms {
        Some([p95, p99, max]) => format!("P95 {p95:.0} P99 {p99:.0} MAX {max:.0} MS"),
        None => "P95 - P99 - MAX -".to_owned(),
    };
    let cpu = match pc.cpu {
        Some((game, system)) => format!("CPU GAME {game:.0}%  SYSTEM {system:.0}%"),
        None => "CPU GAME -  SYSTEM -".to_owned(),
    };
    let video = |label: &str, group: usize| match pc.video {
        Some(groups) => {
            let [budget, used] = groups[group];
            format!("{label} {:.2}/{:.2} GIB", gib(used), gib(budget))
        }
        None => format!("{label} -"),
    };
    let (resident, committed) = pc.process;
    let (free, total, commit_left) = pc.system;
    let left = [
        format!("FPS {:.1}  FRAME {:.1} MS", frame.fps, frame.ms),
        tail,
        format!("GPU EST {:.1}  WAIT {:.1} MS", frame.gpu_ms, frame.wait_ms),
        format!("DRAWS/F {:.0}  DROP/F {:.0}", frame.draws, frame.dropped),
        format!("TEX PREP {:.1} MS/F", frame.texture_ms),
        picture,
        upscaler(dlss.map(|(mode, _, _, preset)| (mode, preset))),
        generated(frame.fps, crate::streamline::framegen_reading()),
        format!("{}  F3 HIDE", ray_tracing()),
    ];
    let right = [
        format!("{console}  BUILD {}", env!("VICTORY_BUILD")),
        cpu,
        video("VRAM", 0),
        video("SHARED GPU", 1),
        format!("GAME RAM {:.2} GIB", gib(resident)),
        format!("GAME COMMIT {:.2} GIB", gib(committed)),
        format!("SYSTEM RAM {:.1}/{:.1} GIB", gib(total.saturating_sub(free)), gib(total)),
        format!("COMMIT LEFT {:.1} GIB", gib(commit_left)),
        format!("PIPELINES IN FLIGHT {}", crate::pipeline::making()),
    ];
    const RIGHT_COLUMN: usize = COLUMNS - RIGHT_START;
    std::array::from_fn(|i| {
        let (left, right) = (&left[i], &right[i]);
        format!("{left:<RIGHT_START$.LEFT_COLUMN$}{right:.RIGHT_COLUMN$}")
    })
}
