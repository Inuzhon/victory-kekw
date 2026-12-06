//! Session telemetry. Rendering updates pre-registered counters and offers fixed-size records
//! to a bounded queue. The writer owns sampling, aggregation, JSON encoding and disk I/O.

mod report;
pub mod tracy;

use crossbeam_queue::ArrayQueue;
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CAPACITY: usize = 2048;
const MAX_SHADERS: usize = 65_536;
const LANES: usize = 8;
const SCHEMA: u32 = 1;

#[derive(Clone, Copy, Default, Serialize)]
pub struct Memory {
    pub local_used_bytes: Option<u64>,
    pub local_budget_bytes: Option<u64>,
    pub shared_used_bytes: Option<u64>,
    pub shared_budget_bytes: Option<u64>,
    pub process_working_set_bytes: Option<u64>,
    pub process_private_bytes: Option<u64>,
    pub system_available_bytes: Option<u64>,
    pub host_texture_bytes: u64,
    pub aliased_target_heap_bytes: u64,
    pub texture_staging_bytes: u64,
    pub list_upload_bytes: u64,
    pub host_buffer_copies_bytes: u64,
    pub xmem_heap_bytes: u64,
    pub gpu_buffer_mirrors_bytes: u64,
    pub system_fallback_bytes: u64,
    pub shader_container_bytes: u64,
    pub translated_dxil_bytes: u64,
    pub pipeline_library_bytes: u64,
}

/// Cumulative operating-system counters read only on the writer thread.
#[derive(Clone, Copy, Default, Serialize)]
pub struct Activity {
    pub process_cpu_us: Option<u64>,
    pub writer_cpu_us: Option<u64>,
    pub io_read_bytes: Option<u64>,
    pub io_write_bytes: Option<u64>,
}

impl Activity {
    fn since(self, old: Self) -> Self {
        let delta = |now: Option<u64>, before: Option<u64>| now?.checked_sub(before?);
        Self {
            process_cpu_us: delta(self.process_cpu_us, old.process_cpu_us),
            writer_cpu_us: delta(self.writer_cpu_us, old.writer_cpu_us),
            io_read_bytes: delta(self.io_read_bytes, old.io_read_bytes),
            io_write_bytes: delta(self.io_write_bytes, old.io_write_bytes),
        }
    }
}

#[derive(Default)]
pub struct Snapshot {
    pub memory: Memory,
    pub activity: Activity,
}

/// Monotonic engine counters. A new presenter establishes its own baseline.
#[derive(Clone, Copy, Default, Serialize)]
pub struct Work {
    pub draws: u64,
    pub dispatches: u64,
    pub dropped_commands: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub submit_work_us: u64,
    pub queue_wait_us: u64,
}

impl Work {
    fn since(self, old: Self) -> Self {
        Self {
            draws: self.draws.saturating_sub(old.draws),
            dispatches: self.dispatches.saturating_sub(old.dispatches),
            dropped_commands: self.dropped_commands.saturating_sub(old.dropped_commands),
            cache_hits: self.cache_hits.saturating_sub(old.cache_hits),
            cache_misses: self.cache_misses.saturating_sub(old.cache_misses),
            submit_work_us: self.submit_work_us.saturating_sub(old.submit_work_us),
            queue_wait_us: self.queue_wait_us.saturating_sub(old.queue_wait_us),
        }
    }
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct Present {
    pub pending_pipelines: u64,
    pub first_hresult: i32,
    pub retry_hresult: Option<i32>,
}

#[derive(Clone, Copy, Serialize)]
struct Frame {
    frame: u64,
    game_token: u64,
    elapsed_us: u64,
    interval_us: Option<u64>,
    work: Option<Work>,
    #[serde(flatten)]
    present: Present,
    #[serde(serialize_with = "report::sample_ids")]
    sampled_shader_ids: [u32; LANES],
}

#[derive(Clone, Copy, Serialize)]
struct Prepare {
    shader_id: u32,
    start_us: u64,
    duration_us: u64,
    ok: bool,
}

#[derive(Clone, Copy, Serialize)]
struct GpuWindow {
    reported_us: u64,
    report_frames: u64,
    title_and_present_us: u64,
    title_and_present_lists: u64,
    sync_us: u64,
    sync_lists: u64,
    compare_us: u64,
    compare_lists: u64,
}

#[derive(Serialize)]
struct GpuPipeline {
    reported_us: u64,
    report_frames: u64,
    pipeline: String,
    bindings: u64,
    gpu_us: u64,
}

enum Event {
    Frame(Frame),
    Prepare(Prepare),
    Gpu(GpuWindow),
    Pipeline(GpuPipeline),
}

pub struct ShaderCount {
    id: u32,
    stage: &'static str,
    hash: String,
    lane: usize,
    commands: AtomicU64,
}

impl ShaderCount {
    /// Count a recorded title command. One representative per stage is retained
    /// between presents, on the first and then every 64th hit of that shader.
    #[inline]
    pub fn recorded(&self, trace: &Recorder) {
        if self.commands.fetch_add(1, Relaxed).is_multiple_of(64) {
            trace.recent[self.lane].store(self.id, Relaxed);
        }
    }
}

#[derive(Default)]
struct Registry {
    by_stage: HashMap<&'static str, HashMap<String, Arc<ShaderCount>>>,
    rows: Vec<Arc<ShaderCount>>,
}

pub struct Recorder {
    start: Instant,
    events: ArrayQueue<Event>,
    registry: Mutex<Registry>,
    recent: [AtomicU32; LANES],
    waited_us: AtomicU64,
    frames: AtomicU64,
    lost_frames: AtomicU64,
    lost_preparations: AtomicU64,
    lost_gpu_events: AtomicU64,
    producers: AtomicU64,
    refused_registrations: AtomicU64,
    closing: AtomicBool,
}

impl Recorder {
    fn new(capacity: usize) -> Self {
        Self {
            start: Instant::now(),
            events: ArrayQueue::new(capacity),
            registry: Mutex::default(),
            recent: Default::default(),
            waited_us: 0.into(),
            frames: 0.into(),
            lost_frames: 0.into(),
            lost_preparations: 0.into(),
            lost_gpu_events: 0.into(),
            producers: 0.into(),
            refused_registrations: 0.into(),
            closing: false.into(),
        }
    }

    /// Called while building a pipeline, outside the per-command loop.
    pub fn register(&self, stage: &'static str, hash: &str) -> Option<Arc<ShaderCount>> {
        let mut r = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(row) = r.by_stage.get(stage).and_then(|entries| entries.get(hash)) {
            return Some(row.clone());
        }
        if r.rows.len() >= MAX_SHADERS {
            self.refused_registrations.fetch_add(1, Relaxed);
            return None;
        }
        let lane = [
            "vertex", "pixel", "compute", "mesh", "geometry", "hull", "domain",
        ]
        .iter()
        .position(|&s| s == stage)
        .unwrap_or(LANES - 1);
        let row = Arc::new(ShaderCount {
            id: r.rows.len() as u32 + 1,
            stage,
            hash: hash.to_owned(),
            lane,
            commands: 0.into(),
        });
        r.rows.push(row.clone());
        r.by_stage
            .entry(stage)
            .or_default()
            .insert(hash.to_owned(), row.clone());
        Some(row)
    }

    pub fn waited(&self, us: u64) {
        self.waited_us.fetch_add(us, Relaxed);
    }

    fn enter(&self) -> Option<Producer<'_>> {
        use std::sync::atomic::Ordering::SeqCst;
        self.producers.fetch_add(1, SeqCst);
        let producer = Producer(&self.producers);
        (!self.closing.load(SeqCst)).then_some(producer)
    }

    /// Completed D3D12 timestamp queries already collected by the engine.
    pub fn gpu_window(&self, frames: u64, totals: [u64; 6]) {
        let Some(_producer) = self.enter() else {
            return;
        };
        let [
            sync_us,
            sync_lists,
            compare_us,
            compare_lists,
            title_and_present_us,
            title_and_present_lists,
        ] = totals;
        let window = GpuWindow {
            reported_us: self.elapsed(Instant::now()),
            report_frames: frames,
            sync_us,
            sync_lists,
            compare_us,
            compare_lists,
            title_and_present_us,
            title_and_present_lists,
        };
        if self.events.push(Event::Gpu(window)).is_err() {
            self.lost_gpu_events.fetch_add(1, Relaxed);
        }
    }

    pub fn gpu_pipeline(&self, frames: u64, pipeline: String, bindings: u64, gpu_us: u64) {
        let Some(_producer) = self.enter() else {
            return;
        };
        let window = GpuPipeline {
            reported_us: self.elapsed(Instant::now()),
            report_frames: frames,
            pipeline,
            bindings,
            gpu_us,
        };
        if self.events.push(Event::Pipeline(window)).is_err() {
            self.lost_gpu_events.fetch_add(1, Relaxed);
        }
    }

    /// Record the existing measurement of a slow shader preparation (cache access
    /// and translation combined). Fast preparations do not enter the event queue.
    pub fn preparation(
        &self,
        stage: &'static str,
        hash: &str,
        began: Instant,
        took: Duration,
        ok: bool,
    ) {
        if ok && took < Duration::from_millis(2) {
            return;
        }
        let Some(_producer) = self.enter() else {
            return;
        };
        if let Some(shader) = self.register(stage, hash) {
            let item = Prepare {
                shader_id: shader.id,
                start_us: self.elapsed(began),
                duration_us: micros(took),
                ok,
            };
            if self.events.push(Event::Prepare(item)).is_err() {
                self.lost_preparations.fetch_add(1, Relaxed);
            }
        }
    }

    fn elapsed(&self, at: Instant) -> u64 {
        micros(at.saturating_duration_since(self.start))
    }
}

struct Producer<'a>(&'a AtomicU64);
impl Drop for Producer<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

#[derive(Default)]
pub struct FrameCursor {
    previous: Option<Work>,
}

impl FrameCursor {
    pub fn present(
        &mut self,
        trace: &Recorder,
        now: Instant,
        interval: Option<Duration>,
        token: u64,
        mut totals: Work,
        present: Present,
    ) {
        let Some(_producer) = trace.enter() else {
            return;
        };
        totals.queue_wait_us = trace.waited_us.load(Relaxed);
        let work = self.previous.replace(totals).map(|p| totals.since(p));
        let frame = Frame {
            frame: trace.frames.fetch_add(1, Relaxed) + 1,
            game_token: token,
            elapsed_us: trace.elapsed(now),
            interval_us: interval.map(micros),
            work,
            present,
            sampled_shader_ids: std::array::from_fn(|i| trace.recent[i].swap(0, Relaxed)),
        };
        if trace.events.push(Event::Frame(frame)).is_err() {
            trace.lost_frames.fetch_add(1, Relaxed);
        }
    }
}

pub struct Session {
    pub directory: PathBuf,
    recorder: Arc<Recorder>,
    worker: thread::Thread,
    completed: Arc<(Mutex<Option<bool>>, Condvar)>,
}

impl Session {
    pub fn start(
        root: &Path,
        build: &str,
        console: &str,
        sample: fn() -> Snapshot,
    ) -> io::Result<Self> {
        victory_core::ensure_outside_repo(root).map_err(io::Error::other)?;
        fs::create_dir_all(root)?;
        let root = root.canonicalize()?;
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let pid = std::process::id();
        let mut suffix = 0u32;
        let directory = loop {
            let path = root.join(format!("{epoch}-{pid}-{suffix}"));
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => suffix += 1,
                Err(e) => return Err(e),
            }
        };
        let recorder = Arc::new(Recorder::new(CAPACITY));
        let completed = Arc::new((Mutex::new(None), Condvar::new()));
        let mut writer = report::Writer::open(&directory, epoch as u64, build, console)?;
        let output = recorder.clone();
        let done = completed.clone();
        let thread = thread::Builder::new()
            .name("victory-trace".into())
            .spawn(move || {
                let result = writer.run(&output, sample);
                output.closing.store(true, Relaxed);
                if let Err(e) = &result {
                    tracing::warn!(%e, "session trace writer stopped");
                }
                *done.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(result.is_ok());
                done.1.notify_all();
            })?;
        Ok(Self {
            directory,
            recorder,
            worker: thread.thread().clone(),
            completed,
        })
    }

    #[inline]
    pub fn recorder(&self) -> Option<&Recorder> {
        (!self.recorder.closing.load(Relaxed)).then_some(&self.recorder)
    }

    /// Exit hooks can arrive from more than one thread. Never wait indefinitely
    /// on the graphics driver or a slow volume at process exit.
    pub fn finish(&self, timeout: Duration) -> bool {
        self.recorder
            .closing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.worker.unpark();
        let guard = self.completed.0.lock().unwrap_or_else(|e| e.into_inner());
        let (done, _) = self
            .completed
            .1
            .wait_timeout_while(guard, timeout, |d| d.is_none())
            .unwrap_or_else(|e| e.into_inner());
        *done == Some(true)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.finish(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_queue_reports_loss_without_merging_work_into_next_frame() {
        let rec = Recorder::new(1);
        let mut cursor = FrameCursor::default();
        let now = Instant::now();
        let work = |draws| Work {
            draws,
            ..Default::default()
        };
        cursor.present(&rec, now, None, 1, work(10), Present::default());
        cursor.present(
            &rec,
            now,
            Some(Duration::from_millis(17)),
            2,
            work(19),
            Present::default(),
        );
        rec.preparation("pixel", "abc", now, Duration::from_millis(3), true);
        assert_eq!(rec.lost_frames.load(Relaxed), 1);
        assert_eq!(rec.lost_preparations.load(Relaxed), 1);
        assert!(matches!(rec.events.pop(), Some(Event::Frame(_))));
        cursor.present(
            &rec,
            now,
            Some(Duration::from_millis(20)),
            3,
            work(22),
            Present::default(),
        );
        let Some(Event::Frame(last)) = rec.events.pop() else {
            panic!("missing frame")
        };
        assert_eq!(last.frame, 3);
        assert_eq!(last.work.unwrap().draws, 3);
    }
}
