use std::sync::{Condvar, Mutex, OnceLock};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING, IDXGISwapChain3};
use windows::core::Interface;

/// What the thread copies into the back buffer before it presents (`VICTORY_PRESENT_QUEUE`).
struct Copy {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// What `queue` has run: `at` once this frame's copy has.
    ran: ID3D12Fence,
    /// At `at` once the main queue has drawn the frame into `from`.
    drawn: ID3D12Fence,
    at: u64,
    from: ID3D12Resource,
}

struct Job {
    chain: IDXGISwapChain3,
    tearing: bool,
    frame: u64,
    copy: Option<Copy>,
    /// For the trace ([`trace_to`]): when it was handed over, and how long the wait for
    /// the present before it took.
    handed: u64,
    waited: u64,
    /// A frame of the scene, not of a menu or a loading screen (for the pace).
    scene: bool,
}
// SAFETY: the swap chain, the queue of its own and that queue's list are used by one
// thread at a time: whoever hands a present over waits for it (`wait`) before using them.
unsafe impl Send for Job {}

#[derive(Default)]
struct State {
    job: Option<Job>,
    busy: bool,
    /// A present that may tear was refused: the rest of the run presents at the next refresh.
    refused: bool,
}

static STATE: (Mutex<Option<State>>, Condvar) = (Mutex::new(None), Condvar::new());

/// `VICTORY_PRESENT_ASIDE=1`, or a queue of the swap chain's own ([`own_queue`]).
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRESENT_ASIDE").is_some_and(|v| v == "1")) || own_queue()
}

/// `VICTORY_PRESENT_QUEUE=1`.
pub(super) fn own_queue() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRESENT_QUEUE").is_some_and(|v| v == "1"))
}

/// `VICTORY_PRESENT_TRACE=<file>`: a line a present for frame pacing, in microseconds since
/// the first: the frame, when it was handed over, how long the submitting thread waited for
/// the present before it, when the copy began, when `Present` was called and when it
/// returned, and the swap chain's count of presents and of refreshes at the last one shown.
fn trace_to() -> Option<&'static std::path::Path> {
    static TO: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    TO.get_or_init(|| std::env::var_os("VICTORY_PRESENT_TRACE").filter(|v| !v.is_empty()).map(Into::into)).as_deref()
}

/// Microseconds since the first call.
fn stamp() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

/// How long the last [`wait`] took, for the trace.
static WAITED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn traced(row: [u64; 8]) {
    static ROWS: Mutex<Vec<[u64; 8]>> = Mutex::new(Vec::new());
    let Some(to) = trace_to() else { return };
    let mut rows = ROWS.lock().unwrap_or_else(|e| e.into_inner());
    rows.push(row);
    if rows.len() >= 128 {
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(to) {
            let mut text = String::with_capacity(rows.len() * 64);
            for r in rows.iter() {
                text.push_str(&format!("{},{},{},{},{},{},{},{}\n", r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]));
            }
            let _ = file.write_all(text.as_bytes());
        }
        rows.clear();
    }
}

/// `VICTORY_PACE=<n>`: every frame of the scene is shown for `n` refreshes of the display,
/// on the thread that presents; `VICTORY_PACE=auto`: for as few refreshes as the frames
/// keep up with (0 or unset: each as soon as it is there).
///
/// Frames come out of the card at uneven times (an RTX 5090, 3840x2160: every 28.2 ms at
/// the median, 24.3 at the fifth percentile, 34.8 at the ninety-fifth), and a display
/// without variable refresh shows each for as many refreshes as that happens to take: at
/// 240 Hz five to nine of them, which reads as judder. With a pace the thread waits for
/// the card to have drawn the frame, then presents it right after the refresh `n` after
/// the one of the present before, with no tearing; a frame that is late is presented at
/// once and the count goes on from it. At 240 Hz 8 is 30 frames a second, 7 is 34.3 and
/// 6 is 40. The thread that submits waits for the present before (as without a pace), so
/// the title is held to that rate. Measured there, 100 s of the opening: with 8, 94 % of
/// the frames stayed for exactly 8 refreshes (33.1 to 33.7 ms from the fifth to the
/// ninety-fifth percentile); with 7, which the card does not quite keep up with, 69 %.
///
/// `auto` starts at the count nearest 30 frames a second and looks every 192 frames: more
/// than a quarter of them late, one refresh more (the stutters at a change of scene are
/// fewer than that); now and then it tries one refresh fewer, keeps it if no more than a
/// sixth of the frames are late, and otherwise goes back and waits twice as long before
/// the next try. There (100 s of the opening each): 7 refreshes at DLSS Quality, 85 % of
/// the frames on the screen for exactly 7. Frames of fewer than 200 draws (menus,
/// loading) are not paced.
fn pace_asked() -> i32 {
    static PACE: OnceLock<i32> = OnceLock::new();
    *PACE.get_or_init(|| match std::env::var("VICTORY_PACE").as_deref().map(str::trim) {
        Ok("auto") => -1,
        Ok(n) => n.parse().ok().filter(|n| (0..=64).contains(n)).unwrap_or(0),
        Err(_) => 0,
    })
}

/// The pace's state, the presenting thread's own.
#[derive(Default)]
struct Pace {
    /// The swap chain the output and the period were asked of.
    chain: usize,
    output: Option<windows::Win32::Graphics::Dxgi::IDXGIOutput>,
    /// One refresh.
    period: std::time::Duration,
    /// The refresh the last present was made after.
    shown: Option<std::time::Instant>,
    /// Refreshes a frame now.
    refreshes: u32,
    /// Since the last look: frames, and late ones.
    counts: [u32; 2],
    /// Frames until one refresh fewer may be tried, and how long that wait is after a
    /// try that did not hold.
    hold: u32,
    again: u32,
    /// One refresh fewer is being tried.
    trying: bool,
}

impl Pace {
    /// Waits for the refresh this frame is due after. Whether a pace is kept (the present
    /// is then one that cannot tear).
    fn wait(&mut self, chain: &IDXGISwapChain3, scene: bool) -> bool {
        let asked = pace_asked();
        if asked == 0 {
            return false;
        }
        let key = chain.as_raw() as usize;
        if self.chain != key {
            // SAFETY: plain queries of the swap chain this thread uses now.
            *self = Pace { chain: key, output: unsafe { chain.GetContainingOutput() }.ok(), again: 2048, hold: 1024, ..Default::default() };
            // One refresh: the shortest of a few waits for the next.
            if let Some(output) = &self.output {
                let mut last = std::time::Instant::now();
                let mut shortest = std::time::Duration::MAX;
                for i in 0..6 {
                    // SAFETY: a wait on a live output.
                    if unsafe { output.WaitForVBlank() }.is_err() {
                        shortest = std::time::Duration::MAX;
                        break;
                    }
                    let now = std::time::Instant::now();
                    if i > 0 && now - last > std::time::Duration::from_micros(500) {
                        shortest = shortest.min(now - last);
                    }
                    last = now;
                }
                if shortest == std::time::Duration::MAX {
                    self.output = None;
                } else {
                    self.period = shortest;
                    // (auto: the count nearest 30 frames a second.)
                    let thirty = (1.0 / 30.0 / shortest.as_secs_f64()).round().max(1.0) as u32;
                    self.refreshes = if asked < 0 { thirty } else { asked as u32 };
                    tracing::info!(
                        refreshes = self.refreshes,
                        refresh_us = shortest.as_micros() as u64,
                        auto = asked < 0,
                        "frames are paced: each is shown for that many refreshes (VICTORY_PACE)"
                    );
                }
            }
        }
        let Some(output) = &self.output else { return true };
        let (Some(shown), true) = (self.shown, scene) else {
            // The first frame, and menus and loading screens: at once.
            self.shown = scene.then(std::time::Instant::now);
            return true;
        };
        let due = shown + self.period * self.refreshes;
        let ready = std::time::Instant::now();
        let mut waits = 0;
        // (Right after the due refresh: within half a refresh of it.)
        while std::time::Instant::now() + self.period / 2 < due && waits < self.refreshes + 2 {
            // SAFETY: as above.
            if unsafe { output.WaitForVBlank() }.is_err() {
                self.output = None;
                return true;
            }
            waits += 1;
        }
        self.shown = Some(std::time::Instant::now());
        self.counts[0] += 1;
        self.counts[1] += u32::from(ready > due + self.period / 2);
        self.hold = self.hold.saturating_sub(1);
        if asked < 0 {
            let [frames, late] = self.counts;
            let before = self.refreshes;
            if self.trying && frames >= 48 && late * 3 > frames {
                // One refresh fewer does not hold: back, and longer until the next try.
                self.refreshes += 1;
                self.trying = false;
                self.again = (self.again * 2).min(16384);
                self.hold = self.again;
            } else if frames >= 192 {
                if self.trying && late * 6 > frames {
                    self.refreshes += 1;
                    self.again = (self.again * 2).min(16384);
                    self.hold = self.again;
                } else if self.trying {
                    // It holds: the next try soon.
                    (self.again, self.hold) = (2048, 384);
                } else if late * 4 > frames && self.refreshes < 64 {
                    // Lasting lateness (stutters at a change of scene are fewer than these).
                    self.refreshes += 1;
                    (self.again, self.hold) = (2048, 384);
                } else if self.hold == 0 && self.refreshes > 1 {
                    self.refreshes -= 1;
                    self.trying = true;
                    self.counts = [0; 2];
                }
                if !(self.trying && self.refreshes < before) {
                    self.trying = false;
                }
            }
            if self.refreshes != before {
                self.counts = [0; 2];
                tracing::info!(
                    refreshes = self.refreshes,
                    a_second = format!("{:.1}", 1.0 / (self.period.as_secs_f64() * f64::from(self.refreshes))),
                    late,
                    frames,
                    trying = self.trying,
                    "the pace changed (VICTORY_PACE=auto)"
                );
            }
        }
        if self.counts[0] >= 192 {
            if self.counts[1] > 0 {
                tracing::info!(refreshes = self.refreshes, late = self.counts[1], frames = self.counts[0], "paced frames that were late since the last line (VICTORY_PACE)");
            }
            self.counts = [0; 2];
        }
        true
    }

    /// The present returned: one the driver held past its refresh moves the count on.
    fn presented(&mut self) {
        if let Some(shown) = self.shown {
            let now = std::time::Instant::now();
            if !self.period.is_zero() && now > shown + self.period {
                self.shown = Some(now);
            }
        }
    }
}

/// Waits until the present handed over last has returned. Whether a present that may tear
/// was refused since the last call.
pub(super) fn wait() -> bool {
    let began = trace_to().map(|_| stamp());
    let mut s = STATE.0.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let state = s.get_or_insert_with(State::default);
        if !state.busy {
            if let Some(began) = began {
                WAITED.fetch_add(stamp() - began, std::sync::atomic::Ordering::Relaxed);
            }
            return std::mem::take(&mut state.refused);
        }
        s = STATE.1.wait(s).unwrap_or_else(|e| e.into_inner());
    }
}

/// Hands a present of `chain` to the thread (after [`wait`]: none is under way).
pub(super) fn hand(chain: IDXGISwapChain3, tearing: bool, frame: u64) {
    hand_job(Job { chain, tearing, frame, copy: None, handed: 0, waited: 0, scene: false });
}

fn hand_job(mut job: Job) {
    // (The draws since the frame handed over before: a menu or a loading screen has few.)
    static DRAWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let drawn = crate::draw::drawn();
    job.scene = drawn.saturating_sub(DRAWN.swap(drawn, std::sync::atomic::Ordering::Relaxed)) >= 200;
    if trace_to().is_some() {
        job.handed = stamp();
        job.waited = WAITED.swap(0, std::sync::atomic::Ordering::Relaxed);
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    static THREAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    STARTED.call_once(|| {
        let made = std::thread::Builder::new().name("victory-present".into()).spawn(run);
        THREAD.store(made.is_ok(), std::sync::atomic::Ordering::Release);
    });
    if !THREAD.load(std::sync::atomic::Ordering::Acquire) {
        present(&job, &mut Pace::default());
        return;
    }
    let mut s = STATE.0.lock().unwrap_or_else(|e| e.into_inner());
    let state = s.get_or_insert_with(State::default);
    state.job = Some(job);
    state.busy = true;
    drop(s);
    STATE.1.notify_all();
}

/// The stand-in's bytes into the back buffer, on the swap chain's queue, once the main
/// queue has drawn them.
fn copy_in(chain: &IDXGISwapChain3, c: &Copy) -> windows::core::Result<()> {
    // SAFETY: the queue, its allocator and list are this thread's now; the stand-in is not
    // drawn into again before this present has returned.
    unsafe {
        // (The card waits, not this thread.)
        c.queue.Wait(&c.drawn, c.at)?;
        // The list before this one has run: its allocator can be used again. (No handle:
        // the call returns when the value is reached.)
        if c.at > 1 {
            c.ran.SetEventOnCompletion(c.at - 1, HANDLE::default())?;
        }
        c.allocator.Reset()?;
        c.list.Reset(&c.allocator, None)?;
        let back: ID3D12Resource = chain.GetBuffer(chain.GetCurrentBackBufferIndex())?;
        c.list.ResourceBarrier(&[
            super::transition(&c.from, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_SOURCE),
            super::transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_DEST),
        ]);
        c.list.CopyResource(&back, &c.from);
        c.list.ResourceBarrier(&[
            super::transition(&c.from, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_PRESENT),
            super::transition(&back, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PRESENT),
        ]);
        c.list.Close()?;
        c.queue.ExecuteCommandLists(&[Some(c.list.cast::<ID3D12CommandList>()?)]);
    }
    Ok(())
}

/// The present itself; whether one that may tear was refused (and made again without).
fn present(job: &Job, pace: &mut Pace) -> bool {
    let began = trace_to().map(|_| stamp());
    if let Some(c) = &job.copy {
        let copied = copy_in(&job.chain, c);
        if let Err(e) = &copied {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| tracing::warn!(error = %e, frame = job.frame, "a frame could not be copied to the back buffer on the swap chain's queue (logged once)"));
        }
    }
    // (A paced present waits for its refresh and cannot tear.)
    if pace_asked() != 0 && let Some(c) = &job.copy {
        // The card has drawn the frame when this returns (no handle: the call waits), so
        // that the pace counts from when it is there and the present does not wait for it.
        // SAFETY: a fence of ours.
        let _ = unsafe { c.drawn.SetEventOnCompletion(c.at, HANDLE::default()) };
    }
    let paced = pace.wait(&job.chain, job.scene);
    let called = began.map(|_| stamp());
    // SAFETY: the swap chain's own call, by the one thread that uses it now.
    let shown = unsafe { job.chain.Present(0, if job.tearing && !paced { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) }) };
    pace.presented();
    if let (Some(began), Some(called)) = (began, called) {
        let returned = stamp();
        let mut statistics = windows::Win32::Graphics::Dxgi::DXGI_FRAME_STATISTICS::default();
        // SAFETY: a plain query of the swap chain this thread uses now.
        let _ = unsafe { job.chain.GetFrameStatistics(&mut statistics) };
        traced([
            job.frame,
            job.handed,
            job.waited,
            began,
            called,
            returned,
            u64::from(statistics.PresentCount),
            u64::from(statistics.PresentRefreshCount),
        ]);
    }
    let mut refused = false;
    if shown.is_err() && job.tearing {
        tracing::warn!(code = %shown, frame = job.frame, "a present shown at once was refused; presenting at the next refresh for the rest of the run");
        // SAFETY: as above.
        let _ = unsafe { job.chain.Present(0, DXGI_PRESENT(0)) };
        refused = true;
    } else if shown.is_err() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!(code = %shown, frame = job.frame, "a present was refused (logged once)"));
    }
    if let Some(c) = &job.copy {
        // SAFETY: the queue's own fence; the copy and the present are before it.
        let _ = unsafe { c.queue.Signal(&c.ran, c.at) };
    }
    refused
}

fn run() {
    crate::cores::keep_on_fast_cores("victory-present");
    let mut pace = Pace::default();
    loop {
        let job = {
            let mut s = STATE.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = s.get_or_insert_with(State::default).job.take() {
                    break job;
                }
                s = STATE.1.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        };
        let refused = {
            let _showing = crate::timeline::span("the host's Present, on its own thread");
            present(&job, &mut pace)
        };
        drop(job);
        let mut s = STATE.0.lock().unwrap_or_else(|e| e.into_inner());
        let state = s.get_or_insert_with(State::default);
        state.busy = false;
        state.refused |= refused;
        drop(s);
        STATE.1.notify_all();
    }
}

/// The swap chain's own queue, and the textures frames are drawn into in place of its back
/// buffers (`VICTORY_PRESENT_QUEUE=1`).
pub(super) struct Own {
    pub(super) queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    ran: ID3D12Fence,
    drawn: ID3D12Fence,
    at: u64,
    /// Two, taken in turn: the one a present is copying from is not the one drawn into.
    stand_ins: Vec<ID3D12Resource>,
    made_for: (u32, u32, DXGI_FORMAT),
    turn: usize,
}

impl Own {
    pub(super) fn new(device: &ID3D12Device) -> windows::core::Result<Own> {
        // SAFETY: plain object creation.
        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            Ok(Own {
                queue,
                allocator,
                list,
                ran: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                drawn: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                at: 0,
                stand_ins: Vec::new(),
                made_for: (0, 0, DXGI_FORMAT(0)),
                turn: 0,
            })
        }
    }

    /// The texture this frame is drawn into (after [`wait`]), in the state a back buffer
    /// has between presents.
    pub(super) fn stand_in(&mut self, device: &ID3D12Device, width: u32, height: u32, format: DXGI_FORMAT) -> Option<ID3D12Resource> {
        if self.made_for != (width, height, format) || self.stand_ins.len() != 2 {
            self.stand_ins.clear();
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(width),
                Height: height,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            for _ in 0..2 {
                let mut made: Option<ID3D12Resource> = None;
                // SAFETY: a description of ours and a place for the answer.
                let done = unsafe {
                    device.CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_PRESENT,
                        None,
                        &mut made,
                    )
                };
                match (done, made) {
                    (Ok(()), Some(texture)) => self.stand_ins.push(texture),
                    (e, _) => {
                        tracing::warn!(error = ?e.err(), width, height, format = format.0, "no stand-in for the back buffer");
                        self.stand_ins.clear();
                        return None;
                    }
                }
            }
            self.made_for = (width, height, format);
            tracing::info!(width, height, format = format.0, "the swap chain has a queue of its own: frames are drawn into stand-ins and copied to it there (VICTORY_PRESENT_QUEUE=1)");
        }
        self.turn = (self.turn + 1) % 2;
        Some(self.stand_ins[self.turn].clone())
    }

    /// The frame's stand-in `from` has been sent to `main` to be drawn: when it is, it is
    /// copied to `chain`'s back buffer and presented, by the thread.
    pub(super) fn hand(&mut self, main: &ID3D12CommandQueue, chain: &IDXGISwapChain3, from: &ID3D12Resource, tearing: bool, frame: u64) {
        self.at += 1;
        // SAFETY: a fence of ours, after the frame's lists on the main queue.
        let _ = unsafe { main.Signal(&self.drawn, self.at) };
        hand_job(Job {
            chain: chain.clone(),
            tearing,
            frame,
            copy: Some(Copy {
                queue: self.queue.clone(),
                allocator: self.allocator.clone(),
                list: self.list.clone(),
                ran: self.ran.clone(),
                drawn: self.drawn.clone(),
                at: self.at,
                from: from.clone(),
            }),
            handed: 0,
            waited: 0,
            scene: false,
        });
    }
}
