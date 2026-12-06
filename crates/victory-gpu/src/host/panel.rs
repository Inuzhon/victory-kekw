//! The run's numbers on the picture, in every build (`VICTORY_PANEL=1`; off
//! by default; F3 or the settings menu shows and hides it while our window
//! has the focus). The panel takes the frame meter's existing one-second
//! readings, and only while visible it samples CPU and memory. It paints a
//! small text box once per reading, then copies that cached box onto each
//! presented back buffer. Saved title frames and the frame recorder don't
//! include it.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F7, VK_F8};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::font::{colours, glyph};
use super::{Host, HostList, transition};

/// How often the separate F2 advisor updates.
const EVERY: Duration = Duration::from_millis(500);

/// A character's dots, and with the space beside and below it.
const GLYPH: (u32, u32) = (5, 7);
const CELL: (u32, u32) = (6, 9);
/// Characters in a line, lines, and the box's rim in dots.
const RIM: u32 = 3;
const LEFT_COLUMN: usize = 34;
const RIGHT_START: usize = LEFT_COLUMN + 2;
const COLUMNS: usize = 68;
const LINES: usize = 9;

/// The texts are put into one of these in turn: the card reads the others,
/// at most half a second old.
const UPLOADS: usize = 4;

fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PANEL"))
}

/// Whether it is shown now.
pub(super) fn shown() -> &'static AtomicBool {
    static SHOWN: OnceLock<AtomicBool> = OnceLock::new();
    SHOWN.get_or_init(|| AtomicBool::new(asked()))
}

/// F8 or F7 was pressed since the last call, with one of our windows in
/// front: the flush it asks for (`crate::resource::ask_flush`).
pub(super) fn check_flush_keys() {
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
struct Shape {
    columns: u32,
    lines: u32,
}

/// The numbers panel's box.
const PANEL: Shape = Shape { columns: COLUMNS as u32, lines: LINES as u32 };

/// The box's size in pixels, a dot being `scale` of them each way.
const fn size(shape: Shape, scale: u32) -> (u32, u32) {
    (
        (shape.columns * CELL.0 + 2 * RIM) * scale,
        (shape.lines * CELL.1 + 2 * RIM) * scale,
    )
}

/// Pixels to a dot for a picture that high: a 720-line screenshot of it
/// shows one and a third.
fn scale(height: u32) -> u32 {
    (height / 540).max(1)
}

/// Whether a dot of the picture of `lines` is white.
fn lit(lines: &[String], shape: Shape, x: u32, y: u32) -> bool {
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
fn painted(lines: &[String], shape: Shape, scale: u32, colours: [&[u8]; 2], pitch: usize) -> Vec<u8> {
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
struct Counters([u64; 3]);

impl Counters {
    fn now() -> Counters {
        use super::CARD_CLOCK_US;
        Counters([
            CARD_CLOCK_US[0].load(Ordering::Relaxed),
            CARD_CLOCK_US[2].load(Ordering::Relaxed),
            crate::draw::dropped_now(),
        ])
    }

    /// What came since `before`, per frame.
    fn since(self, before: Counters, frames: f64) -> [f64; 3] {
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
pub(super) fn process_memory() -> (u64, u64) {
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
fn pc_memory() -> (u64, u64, u64) {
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
fn cpu_times() -> (u64, u64, u64) {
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
fn cpu_percent(before: (u64, u64, u64), now: (u64, u64, u64), seconds: f64, cores: f64) -> (f64, f64) {
    let ours = now.0.saturating_sub(before.0) as f64 / 1e7;
    let game = 100.0 * ours / (seconds * cores).max(1e-9);
    let (idle, all) = (now.1.saturating_sub(before.1) as f64, now.2.saturating_sub(before.2) as f64);
    let pc = if all > 0.0 { 100.0 * (all - idle) / all } else { 0.0 };
    (game.clamp(0.0, 100.0), pc.clamp(0.0, 100.0))
}

/// A report the frame meter already computed for the log.
pub(super) struct FrameStats {
    pub(super) fps: f64,
    pub(super) ms: f64,
    pub(super) tail_ms: Option<[f32; 3]>,
    pub(super) gpu_ms: f64,
    pub(super) wait_ms: f64,
    pub(super) draws: f64,
    pub(super) dropped: f64,
    pub(super) texture_ms: f64,
}

struct Pc {
    cpu: Option<(f64, f64)>,
    process: (u64, u64),
    system: (u64, u64, u64),
    /// Local and non-local DXGI budget and process usage, in bytes.
    video: Option<[[u64; 2]; 2]>,
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1u64 << 30) as f64
}

/// The backend's latest present multiplier is instant, so multiplying it by
/// the rendered FPS in the meter's window is an estimate.
fn generated(fps: f64, reading: crate::streamline::FramegenReading) -> String {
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
fn upscaler(dlss: Option<(&str, Option<char>)>) -> String {
    match dlss {
        Some((mode, Some(preset))) => format!("DLSS {mode}  PRESET {preset}").to_uppercase(),
        Some((mode, None)) => format!("DLSS {mode}").to_uppercase(),
        None => "DLSS OFF  THE TITLE UPSCALES".to_owned(),
    }
}

fn ray_tracing() -> &'static str {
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

fn text(frame: FrameStats, pc: Pc, output: (u32, u32)) -> [String; LINES] {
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

/// The buffers of a box that size and format.
struct Buffers {
    shape: Shape,
    format: DXGI_FORMAT,
    scale: u32,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    card: ID3D12Resource,
    /// The upload written last.
    turn: usize,
    /// It is not in the card's buffer yet.
    fresh: bool,
}

// SAFETY: free-threaded resources, and memory only written under the presenter's lock.
unsafe impl Send for Buffers {}

impl Buffers {
    fn new(host: &Host, shape: Shape, format: DXGI_FORMAT, scale: u32) -> Option<Buffers> {
        let (width, height) = size(shape, scale);
        let pitch = (width * colours(format)?[0].len() as u32).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let uploads = (0..UPLOADS).map(|_| host.upload_buffer(bytes)).collect::<Option<Vec<_>>>()?;
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut card: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a buffer.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut card)
                .ok()?;
        }
        Some(Buffers { shape, format, scale, pitch, uploads, card: card?, turn: 0, fresh: false })
    }

    fn write(&mut self, lines: &[String]) {
        let Some(colours) = colours(self.format) else { return };
        let picture = painted(lines, self.shape, self.scale, colours, self.pitch as usize);
        self.turn = (self.turn + 1) % UPLOADS;
        // SAFETY: a mapped upload buffer of the picture's size, which the card read a second or more ago.
        unsafe { std::ptr::copy_nonoverlapping(picture.as_ptr(), self.uploads[self.turn].1, picture.len()) };
        self.fresh = true;
    }

    /// Records the copy of the box onto `back` (of `width` x `height`, in the
    /// state to be copied into), its upper left corner at `at`.
    fn copy(&mut self, list: &ID3D12GraphicsCommandList, back: &ID3D12Resource, at: (u32, u32), (width, height): (u32, u32)) {
        let (w, h) = size(self.shape, self.scale);
        if at.0 >= width || at.1 >= height {
            return;
        }
        // SAFETY: an open list and live resources; the box lies within both.
        unsafe {
            if std::mem::take(&mut self.fresh) {
                list.CopyResource(&self.card, &self.uploads[self.turn].0);
                crate::barstat::rb(list, &[transition(&self.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            }
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&self.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: self.format,
                            Width: w,
                            Height: h,
                            Depth: 1,
                            RowPitch: self.pitch,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let part = D3D12_BOX { left: 0, top: 0, front: 0, right: w.min(width - at.0), bottom: h.min(height - at.1), back: 1 };
            list.CopyTextureRegion(&to, at.0, at.1, 0, &from, Some(&part));
        }
    }
}

/// The panel of a presenter.
pub(super) struct Panel {
    lines: Option<[String; LINES]>,
    changed: bool,
    buffers: Option<Buffers>,
    /// The picture the failed buffers were for: a change of it tries again.
    failed_at: Option<(DXGI_FORMAT, u32)>,
    /// [`cpu_times`] at the last text, and when.
    cpu: Option<((u64, u64, u64), Instant)>,
}

impl Panel {
    pub(super) fn new() -> Panel {
        Panel { lines: None, changed: false, buffers: None, failed_at: None, cpu: None }
    }

    /// The existing one-second meter report is ready. Read the PC once for
    /// that report; the draw path just draws the same reading until the next.
    pub(super) fn refresh(&mut self, frame: FrameStats, output: (u32, u32)) {
        if !shown().load(Ordering::Relaxed) {
            self.cpu = None;
            self.lines = None;
            return;
        }
        let now = (cpu_times(), Instant::now());
        let cpu = self.cpu.replace(now).map(|(before, at)| {
            static CORES: OnceLock<f64> = OnceLock::new();
            let cores = *CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()) as f64);
            cpu_percent(before, now.0, (now.1 - at).as_secs_f64(), cores)
        });
        let pc = Pc {
            cpu,
            process: process_memory(),
            system: pc_memory(),
            video: super::made_host().and_then(Host::video_memory_groups)
                .map(|groups| groups.map(|[budget, used, ..]| [budget, used])),
        };
        self.lines = Some(text(frame, pc, output));
        self.changed = true;
    }

    /// Records the copy of the box onto `back`, a buffer of the swap chain of
    /// that size and format in the state to be copied into.
    pub(super) fn draw(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        middle: Option<(u32, u32)>,
    ) {
        if !shown().load(Ordering::Relaxed) {
            return;
        }
        let Some(lines) = &self.lines else { return };
        // A failed making of the buffers gives up on this picture only: a
        // resize (or a format change) tries again.
        let scale = scale(height).min((width / size(PANEL, 1).0).max(1));
        if self.failed_at == Some((format, scale)) {
            return;
        }
        // Not the title's: the frame recorder leaves it out.
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.scale) != (format, scale)) {
            if let Some(old) = self.buffers.take() {
                super::retire(old);
            }
            self.buffers = Buffers::new(host, PANEL, format, scale);
            self.failed_at = self.buffers.is_none().then_some((format, scale));
            self.changed = true;
        }
        let Some(buffers) = &mut self.buffers else { return };
        if std::mem::take(&mut self.changed) {
            buffers.write(lines);
        }
        let (w, h) = size(PANEL, scale);
        let y = middle.filter(|&(left, bottom)| left < w && bottom + h <= height)
            .map_or(0, |(_, bottom)| bottom);
        buffers.copy(&list.list, back, (0, y), (width, height));
    }
}

/// How long the start's notice stays.
const NOTICE_FOR: Duration = Duration::from_secs(30);
/// The longest notice line, in characters.
const NOTICE_COLUMNS: u32 = 52;

/// What this card does for frame generation, said at the top of the picture
/// for the first [`NOTICE_FOR`] of a run (`crate::streamline::notice`); in
/// every build, nothing without a notice.
pub(super) struct Notice {
    lines: Vec<String>,
    shape: Shape,
    since: Option<Instant>,
    buffers: Option<Buffers>,
    written: bool,
    done: bool,
}

impl Notice {
    pub(super) fn new() -> Notice {
        // The first start of a new victory.exe says first that it restarts by itself (menu.rs).
        let warmup = super::menu::warmup_seconds().map(super::menu::warmup_notice).unwrap_or_default();
        // What the start itself has to say comes before both, with an empty line after it.
        let mut start = crate::start_notice::lines();
        if !start.is_empty() {
            start.push(String::new());
        }
        let lines: Vec<String> =
            start.into_iter().chain(warmup).chain(crate::streamline::notice()).map(|l| l.to_ascii_uppercase()).collect();
        let columns = lines.iter().map(|l| l.len() as u32).max().unwrap_or(0).min(NOTICE_COLUMNS);
        let shape = Shape { columns, lines: lines.len() as u32 };
        Notice { done: lines.is_empty(), lines, shape, since: None, buffers: None, written: false }
    }

    /// Records the copy of the notice onto `back` (as [`Panel::draw`]), at
    /// the top in the middle, while it is due. Returns its left and bottom.
    pub(super) fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, (width, height): (u32, u32), format: DXGI_FORMAT) -> Option<(u32, u32)> {
        if self.done {
            return None;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        if since.elapsed() > NOTICE_FOR {
            // (Its buffers stay: the card may still read them.)
            std::mem::forget(self.buffers.take());
            self.done = true;
            return None;
        }
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let scale = scale(height);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.scale) != (format, scale)) {
            std::mem::forget(self.buffers.take());
            self.buffers = Buffers::new(host, self.shape, format, scale);
            self.written = false;
            if self.buffers.is_none() {
                self.done = true;
                return None;
            }
        }
        let buffers = self.buffers.as_mut()?;
        if !std::mem::replace(&mut self.written, true) {
            buffers.write(&self.lines);
        }
        let (w, h) = size(self.shape, scale);
        let at = (width.saturating_sub(w) / 2, 24 * scale);
        buffers.copy(&list.list, back, at, (width, height));
        Some((at.0, at.1 + h))
    }
}

/// Whether the performance explainer is shown (`VICTORY_ADVISOR=1`; the settings menu's
/// "WHAT LIMITS FPS" changes it).
pub(super) fn advisor_shown() -> &'static AtomicBool {
    static SHOWN: OnceLock<AtomicBool> = OnceLock::new();
    SHOWN.get_or_init(|| AtomicBool::new(crate::switch::on("VICTORY_ADVISOR")))
}

/// The explainer's box: what holds the frame rate back now, and what helps.
const ADVISOR: Shape = Shape { columns: 68, lines: 9 };
/// The lines [`advice`] may fill; the last two are the first start's ([`FIRST_START`]).
const ADVICE_LINES: usize = 7;

/// F2 was pressed since the last call, with one of our windows in front: the explainer is
/// shown or hidden.
fn f2_pressed() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_F2;
    static DOWN: AtomicBool = AtomicBool::new(false);
    // SAFETY: a plain query.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F2)) } < 0;
    if DOWN.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

/// How long the explainer is shown on the first start of a build, whether it is asked for.
const FIRST_START_FOR: Duration = Duration::from_secs(60);
/// What it says then, below the advice.
const FIRST_START: [&str; 2] = [
    "SHOWN FOR 1 MINUTE ON THE FIRST START OF A NEW BUILD, TO SAY WHAT",
    "THE GAME IS DOING. KEEP IT ON: F2, OR F1 > WHAT LIMITS FPS (F2)",
];

/// Whether this is the first start of this build here: its mark in the VIctory home
/// (`advisor-shown\<build>`) is written now, so the next start is not.
/// `VICTORY_ADVISOR_FIRST=0`: never shown by itself.
fn first_start_of_build() -> bool {
    if std::env::var_os("VICTORY_ADVISOR_FIRST").is_some_and(|v| v == "0") {
        return false;
    }
    let Some(home) = super::menu::victory_home() else { return false };
    let build: String = env!("VICTORY_BUILD").chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
    let mark = home.join("advisor-shown").join(build);
    if mark.exists() {
        return false;
    }
    let _ = std::fs::create_dir_all(mark.parent().unwrap_or(&mark));
    // (Unwritten, it is shown again at the next start: no harm.)
    let _ = std::fs::write(&mark, "the performance explainer was shown on this build's first start\r\n");
    true
}

/// What a half second of play said, for [`advice`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Sample {
    fps: f64,
    /// A frame's time, the card's busy part of it and the submitting thread's wait for the card.
    ms: f64,
    gpu_ms: f64,
    wait_ms: f64,
    /// Pipelines being made, and draws a frame skipped for want of one.
    making: u64,
    dropped: f64,
    /// Video memory in use and the budget, in GB.
    vram: f64,
    budget: f64,
    /// The frame rate cap (0: none), ray tracing, the upscaler's mode, frame generation's factor.
    cap: f64,
    rays: bool,
    dlss: Option<&'static str>,
    framegen: u32,
}

/// The explainer's lines for `s`: a headline, then each cause with what helps.
fn advice(s: &Sample) -> Vec<String> {
    let mut out = vec![format!("{:.0} FPS  ({:.1} MS PER FRAME)", s.fps, s.ms)];
    let mut add = |what: String, help: &str| {
        if out.len() + 2 <= ADVICE_LINES {
            out.push(what);
            out.push(format!("  TRY: {help}"));
        }
    };
    let capped = s.cap > 0.0 && s.fps >= s.cap * 0.95;
    let gpu = s.gpu_ms >= s.ms * 0.85 || s.wait_ms >= s.ms * 0.25;
    let gpu_help = if s.rays {
        "TURN OFF RAY TRACING IN F1, OR PICK A LOWER DLSS MODE"
    } else if matches!(s.dlss, Some("quality" | "dlaa") | None) {
        "SET DLSS TO BALANCED OR PERFORMANCE IN F1"
    } else if s.framegen < 2 {
        "TURN ON FRAME GENERATION IN F1"
    } else {
        "PICK A LOWER DLSS MODE OR A SMALLER RESOLUTION"
    };
    let gpu_line = |lead: &str| format!("{lead}: YOUR GPU IS FULLY BUSY ({:.0} OF EVERY {:.0} MS)", s.gpu_ms, s.ms);
    if s.making > 0 {
        // The processor is making them: what it says of the CPU then is the compiling.
        add(
            format!("LIMIT: {} SHADERS STILL COMPILING (STUTTER, MISSING OBJECTS)", s.making),
            "WAIT, IT CLEARS BY ITSELF. RUN THE PRELOAD BEFORE PLAYING",
        );
        if gpu {
            add(gpu_line("ALSO"), gpu_help);
        }
    } else if capped {
        add(format!("LIMIT: THE FRAME RATE CAP ({:.0} FPS)", s.cap), "RAISE FRAME RATE CAP IN F1");
    } else if gpu {
        add(gpu_line("LIMIT"), gpu_help);
    } else {
        let help = if s.framegen < 2 {
            "TURN ON FRAME GENERATION IN F1. LOWER GRAPHICS WILL NOT HELP"
        } else {
            "CLOSE BACKGROUND APPS. LOWER GRAPHICS WILL NOT HELP"
        };
        let idle = (s.ms - s.gpu_ms).max(0.0);
        add(format!("LIMIT: YOUR CPU (THE GPU WAITS {idle:.0} OF EVERY {:.0} MS)", s.ms), help);
    }
    if s.budget > 0.0 && s.vram >= s.budget * 0.97 {
        add(
            format!("ALSO: VIDEO MEMORY IS FULL ({:.1} OF {:.1} GB)", s.vram, s.budget),
            "A LOWER DLSS MODE, OR CLOSE APPS THAT USE THE GPU",
        );
    }
    if s.making == 0 && s.dropped >= 1.0 {
        add(
            format!("NOTE: {:.0} DRAWS SKIPPED, THEIR SHADERS CANNOT BE CONVERTED YET", s.dropped),
            "NOTHING ON YOUR SIDE. A LATER BUILD FIXES THESE",
        );
    }
    out
}

/// The explainer at the top in the middle (`VICTORY_ADVISOR=1`, or F1): what limits the frame
/// rate now (shaders being made, video memory, the card, the processor or the cap) and what
/// helps, made again twice a second from the stats panel's counters.
pub(super) struct Advisor {
    since: Instant,
    frames: u32,
    before: Counters,
    lines: Vec<String>,
    changed: bool,
    buffers: Option<Buffers>,
    failed: bool,
    /// The first start of this build ([`first_start_of_build`]): shown for [`FIRST_START_FOR`]
    /// from when it is first drawn, whether it is asked for.
    first: bool,
    first_since: Option<Instant>,
}

impl Advisor {
    /// Whether it is shown now: asked for, or the first start's minute.
    fn on(&self) -> bool {
        advisor_shown().load(Ordering::Relaxed) || self.first
    }

    pub(super) fn new() -> Advisor {
        Advisor {
            since: Instant::now(),
            frames: 0,
            before: Counters::default(),
            lines: Vec::new(),
            changed: false,
            buffers: None,
            failed: false,
            first: first_start_of_build(),
            first_since: None,
        }
    }

    /// A frame was presented.
    pub(super) fn frame(&mut self) {
        if f2_pressed() {
            // On during the first start's minute: kept on. Off: off, that minute too.
            let on = !self.on();
            advisor_shown().store(on, Ordering::Relaxed);
            self.first = false;
            self.changed = true;
        }
        if self.first_since.is_some_and(|at| at.elapsed() >= FIRST_START_FOR) {
            self.first = false;
            self.changed = true;
        }
        if !self.on() {
            self.frames = 0;
            return;
        }
        let now = Instant::now();
        if self.frames == 0 {
            (self.since, self.before) = (now, Counters::now());
        }
        self.frames += 1;
        let elapsed = now - self.since;
        if elapsed < EVERY || self.frames < 2 {
            return;
        }
        let Some(host) = super::host() else { return };
        let frames = f64::from(self.frames - 1);
        let counters = Counters::now();
        let c = counters.since(self.before, frames);
        self.before = counters;
        let ms = elapsed.as_secs_f64() * 1e3 / frames;
        let [budget, used, _, _] = host.video_memory().unwrap_or_default();
        let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
        let dlss = crate::streamline::upscaled_lately().map(|(mode, ..)| mode);
        let dlss = dlss.and_then(|m| {
            ["quality", "balanced", "performance", "ultraperformance", "dlaa"].into_iter().find(|k| m.eq_ignore_ascii_case(k))
        });
        let cap = std::env::var("VICTORY_MENU_FPS").ok().and_then(|v| v.parse::<f64>().ok()).filter(|&c| c < 1000.0);
        let sample = Sample {
            fps: 1e3 / ms.max(0.001),
            ms,
            gpu_ms: ms - (c[0] / 1e3).min(ms),
            wait_ms: c[1] / 1e3,
            making: crate::pipeline::making(),
            dropped: c[2],
            vram: gb(used),
            budget: gb(budget),
            cap: cap.unwrap_or(0.0),
            rays: std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1"),
            dlss,
            framegen: crate::streamline::shown_per_frame(),
        };
        self.lines = advice(&sample);
        self.changed = true;
        (self.since, self.frames) = (now, 1);
    }

    /// Records the copy of the box onto `back` (as [`Panel::draw`]), at the
    /// top in the middle. Returns its left and bottom.
    pub(super) fn draw(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
    ) -> Option<(u32, u32)> {
        if !self.on() || self.lines.is_empty() || self.failed {
            return None;
        }
        if self.first && self.first_since.is_none() {
            self.first_since = Some(Instant::now());
        }
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let scale = scale(height);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.scale) != (format, scale)) {
            std::mem::forget(self.buffers.take());
            self.buffers = Buffers::new(host, ADVISOR, format, scale);
            self.failed = self.buffers.is_none();
            self.changed = true;
        }
        let buffers = self.buffers.as_mut()?;
        if std::mem::take(&mut self.changed) {
            let mut lines = self.lines.clone();
            lines.resize(ADVICE_LINES, String::new());
            if self.first && !advisor_shown().load(Ordering::Relaxed) {
                lines.extend(FIRST_START.map(str::to_owned));
            }
            lines.resize(ADVISOR.lines as usize, String::new());
            buffers.write(&lines);
        }
        let (w, h) = size(ADVISOR, scale);
        let left = width.saturating_sub(w) / 2;
        buffers.copy(&list.list, back, (left, 0), (width, height));
        Some((left, h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character the lines use has its own picture, and no two look
    /// alike.
    #[test]
    fn characters_differ() {
        let used: Vec<u8> = (b'0'..=b'9').chain(b'A'..=b'Z').chain(*b"./- %:").collect();
        for (i, a) in used.iter().enumerate() {
            assert_ne!(glyph(*a), glyph(b'#'), "{} has a picture", *a as char);
            assert!(glyph(*a).iter().all(|row| row >> GLYPH.0 == 0));
            for b in &used[i + 1..] {
                assert_ne!(glyph(*a), glyph(*b), "{} {}", *a as char, *b as char);
            }
        }
    }

    /// The frame generation line fits the box and says what is shown.
    #[test]
    fn generated_frames_are_told() {
        use crate::streamline::FramegenReading::*;
        assert_eq!(generated(27.5, Off), "FRAME GEN OFF");
        assert_eq!(generated(27.5, Dlss(None)), "DLSS FG WAITING FOR PRESENT");
        assert_eq!(generated(27.5, Dlss(Some(0))), "DLSS FG 0X  EST 0.0 FPS");
        assert_eq!(generated(27.5, Dlss(Some(1))), "DLSS FG 1X  EST 27.5 FPS");
        assert_eq!(generated(27.5, Dlss(Some(2))), "DLSS FG 2X  EST 55.0 FPS");
        assert_eq!(generated(27.5, Fsr), "FSR 3 FG TARGET 2X");
        assert!(generated(999.9, Dlss(Some(6))).len() <= LEFT_COLUMN);
    }

    /// The upscaling line names DLSS's mode and preset, and fits the box.
    #[test]
    fn the_upscaler_is_told() {
        assert_eq!(upscaler(Some(("quality", Some('K')))), "DLSS QUALITY  PRESET K");
        assert_eq!(upscaler(Some(("ultra performance", None))), "DLSS ULTRA PERFORMANCE");
        assert_eq!(upscaler(None), "DLSS OFF  THE TITLE UPSCALES");
        assert!(upscaler(Some(("ultra performance", Some('M')))).len() <= LEFT_COLUMN);
    }

    #[test]
    fn a_box_is_painted() {
        let lines = vec!["I".to_owned(), " i".to_owned()];
        for scale in [1, 2, 4] {
            let (width, height) = size(PANEL, scale);
            let pitch = (width * 4).next_multiple_of(256) as usize;
            let colours = colours(DXGI_FORMAT_R10G10B10A2_UNORM).unwrap();
            let picture = painted(&lines, PANEL, scale, colours, pitch);
            assert_eq!(picture.len(), pitch * height as usize);
            let at = |x: u32, y: u32| &picture[y as usize * pitch + x as usize * 4..][..4];
            // The rim is black, the first letter's top row lit in its middle.
            assert_eq!(at(0, 0), colours[0]);
            assert_eq!(at((RIM + 2) * scale, RIM * scale), colours[1]);
            assert_eq!(at((RIM + 2) * scale + scale - 1, RIM * scale + scale - 1), colours[1]);
            assert_eq!(at(RIM * scale, RIM * scale), colours[0]);
            // Small letters are shown as capitals, a line and a cell on.
            assert_eq!(at((RIM + CELL.0 + 2) * scale, (RIM + CELL.1) * scale), colours[1]);
            // Nothing past a line's end.
            assert_eq!(at((RIM + CELL.0 * 2 + 2) * scale, (RIM + CELL.1) * scale), colours[0]);
        }
    }

    #[test]
    fn the_table_shows_the_meter_tail_and_both_memory_segments() {
        let frame = FrameStats {
            fps: 28.4, ms: 35.3, gpu_ms: 20.0, wait_ms: 2.0, draws: 12_361.0,
            dropped: 7_008.0, texture_ms: 0.8,
            tail_ms: super::super::frame_times_line(&mut (1..=100).rev().map(|i| i as f32).collect()),
        };
        let pc = Pc {
            cpu: Some((35.0, 100.0)),
            process: (3 << 30, 4 << 30),
            system: (40 << 30, 64 << 30, 128 << 30),
            video: Some([[12 << 30, 10 << 30], [32 << 30, 2 << 30]]),
        };
        let lines = text(frame, pc, (3840, 2160));
        for line in &lines {
            assert!(line.chars().count() <= COLUMNS, "{line}");
            assert_eq!(line.chars().skip(LEFT_COLUMN).take(2).collect::<String>(), "  ");
        }
        assert!(lines[0].starts_with("FPS 28.4  FRAME 35.3 MS"));
        assert!(lines[1].starts_with("P95 95 P99 99 MAX 100 MS"));
        assert_eq!(&lines[2][RIGHT_START..], "VRAM 10.00/12.00 GIB");
        assert_eq!(&lines[3][RIGHT_START..], "SHARED GPU 2.00/32.00 GIB");
        assert_eq!(&lines[4][RIGHT_START..], "GAME RAM 3.00 GIB");
        assert_eq!(&lines[5][RIGHT_START..], "GAME COMMIT 4.00 GIB");
        assert!(lines[8].contains("F3 HIDE"));
    }

    /// CPU use in percent: the game's of all processors, the PC's of its
    /// busy time.
    #[test]
    fn cpu_use_is_told_in_percent() {
        // One second on 4 processors; the game used 2 s of CPU; the PC was
        // idle 1 s of 4.
        let (game, pc) = cpu_percent((0, 0, 0), (20_000_000, 10_000_000, 40_000_000), 1.0, 4.0);
        assert!((game - 50.0).abs() < 1e-6);
        assert!((pc - 75.0).abs() < 1e-6);
        assert_eq!(cpu_percent((5, 5, 5), (5, 5, 5), 1.0, 4.0), (0.0, 0.0));
    }

    #[test]
    fn counters_that_went_back_to_nothing_count_from_there() {
        let (mut a, mut b) = (Counters::default(), Counters::default());
        (a.0[0], b.0[0]) = (10, 30);
        (a.0[1], b.0[1]) = (50, 20);
        let c = b.since(a, 10.0);
        assert_eq!((c[0], c[1]), (2.0, 2.0));
    }

    #[test]
    fn the_advisor_names_what_limits_the_frame_rate() {
        let base = Sample {
            fps: 20.0,
            ms: 50.0,
            gpu_ms: 46.0,
            wait_ms: 1.0,
            budget: 10.0,
            vram: 6.0,
            rays: true,
            dlss: Some("quality"),
            ..Sample::default()
        };
        let lines = advice(&base);
        assert!(lines[1].starts_with("LIMIT: YOUR GPU"), "{lines:?}");
        assert!(lines[2].contains("TURN OFF RAY TRACING"), "{lines:?}");
        let cpu = advice(&Sample { gpu_ms: 20.0, ..base });
        assert!(cpu[1].starts_with("LIMIT: YOUR CPU") && cpu[1].contains("WAITS 30"), "{cpu:?}");
        let busy = advice(&Sample { making: 40, dropped: 12.0, vram: 10.0, ..base });
        assert!(busy[1].starts_with("LIMIT: 40 SHADERS") && busy[3].starts_with("ALSO: YOUR GPU") && busy[5].starts_with("ALSO: VIDEO MEMORY"), "{busy:?}");
        assert_eq!(busy.len(), ADVICE_LINES);
        let skipped = advice(&Sample { dropped: 47.0, ..base });
        assert!(skipped[3].starts_with("NOTE: 47 DRAWS SKIPPED"), "{skipped:?}");
        let capped = advice(&Sample { fps: 60.0, ms: 16.7, cap: 60.0, ..base });
        assert!(capped[1].contains("CAP"), "{capped:?}");
        let compiling = advice(&Sample { making: 247, gpu_ms: 39.0, ..base });
        assert!(compiling[1].starts_with("LIMIT: 247 SHADERS") && !compiling.iter().any(|l| l.contains("CPU")), "{compiling:?}");
        let first = FIRST_START.map(str::to_owned);
        for line in lines.iter().chain(&cpu).chain(&busy).chain(&skipped).chain(&capped).chain(&compiling).chain(&first) {
            assert!(line.len() <= ADVISOR.columns as usize, "{line}");
            assert!(line.bytes().all(|b| b == b' ' || glyph(b) != glyph(b'~')), "{line}");
        }
    }
}
