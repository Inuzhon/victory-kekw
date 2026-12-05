use super::*;
use serde::Serializer;
use serde::ser::SerializeSeq;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};

pub(super) fn sample_ids<S: Serializer>(
    ids: &[u32; LANES],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut list = serializer.serialize_seq(None)?;
    for &id in ids.iter().filter(|&&id| id != 0) {
        list.serialize_element(&id)?;
    }
    list.end()
}

#[derive(Default)]
struct Distribution {
    // At most 128 bins per binary order of magnitude; exact for sub-256 us
    // values. Each key is the upper edge, with relative error below 0.8%.
    bins: BTreeMap<u64, u64>,
    count: u64,
    sum: u128,
    max: u64,
    over_50: u64,
    over_100: u64,
}

impl Distribution {
    fn add(&mut self, us: u64) {
        let step = 1u64 << us.max(1).ilog2().saturating_sub(7);
        let edge = us.div_ceil(step).saturating_mul(step);
        *self.bins.entry(edge).or_default() += 1;
        self.count += 1;
        self.sum += u128::from(us);
        self.max = self.max.max(us);
        self.over_50 += u64::from(us >= 50_000);
        self.over_100 += u64::from(us >= 100_000);
    }

    fn percentile(&self, n: u64) -> Option<u64> {
        let mut rank = (u128::from(self.count) * u128::from(n)).div_ceil(100) as u64;
        for (&edge, &count) in &self.bins {
            if rank <= count {
                return Some(edge.min(self.max));
            }
            rank -= count;
        }
        None
    }

    fn json(&self) -> Value {
        json!({"intervals": self.count, "p50_us": self.percentile(50), "p95_us": self.percentile(95),
            "p99_us": self.percentile(99), "max_us": (self.count != 0).then_some(self.max),
            "mean_fps": (self.sum != 0).then(|| self.count as f64 * 1e6 / self.sum as f64),
            "at_least_50ms": self.over_50, "at_least_100ms": self.over_100})
    }
}

fn top<T>(items: &mut Vec<T>, item: T, key: impl Fn(&T) -> u64) {
    let score = key(&item);
    if items.len() == 12 && score <= key(&items[11]) {
        return;
    }
    let at = items.partition_point(|x| key(x) >= score);
    items.insert(at, item);
    items.truncate(12);
}

#[derive(Serialize)]
struct Record<T> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    data: T,
}

fn line(out: &mut impl Write, kind: &'static str, data: impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, &Record { kind, data }).map_err(io::Error::other)?;
    out.write_all(b"\n")
}

fn replace(
    dir: &Path,
    name: &str,
    write: impl FnOnce(&mut BufWriter<&mut File>) -> io::Result<()>,
) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    {
        let mut out = BufWriter::new(tmp.as_file_mut());
        write(&mut out)?;
        out.flush()?;
    }
    tmp.persist(dir.join(name)).map_err(|e| e.error)?;
    Ok(())
}

pub(super) struct Writer {
    dir: PathBuf,
    events: BufWriter<File>,
    meta: Value,
    shaders: Vec<Arc<ShaderCount>>,
    previous: Vec<u64>,
    window_start_us: u64,
    first_activity: Option<(u64, Activity)>,
    last_activity: Activity,
    frames: u64,
    distribution: Distribution,
    worst: Vec<WorstFrame>,
    slow_preparations: Vec<Prepare>,
    gpu_totals_us: [u64; 3],
    gpu_samples: u64,
    gpu_pipelines: Vec<GpuPipeline>,
    memory: Memory,
    peaks: BTreeMap<String, (u64, u64)>,
}

#[derive(Clone, Copy, Serialize)]
struct NearbyMemory {
    elapsed_us: u64,
    local_used_bytes: Option<u64>,
    shared_used_bytes: Option<u64>,
    process_private_bytes: Option<u64>,
}

#[derive(Serialize)]
struct WorstFrame {
    #[serde(flatten)]
    frame: Frame,
    preceding_memory: Option<NearbyMemory>,
}

impl Writer {
    pub(super) fn open(dir: &Path, epoch_ms: u64, build: &str, console: &str) -> io::Result<Self> {
        let mut events =
            BufWriter::with_capacity(64 * 1024, File::create_new(dir.join("events.jsonl"))?);
        let meta = json!({"schema_version": SCHEMA, "started_unix_ms": epoch_ms, "pid": std::process::id(),
            "build": build, "console": console, "time_unit":"us", "memory_unit":"bytes",
            "clock":"monotonic_since_trace_start", "shader_metric":"stage_uses_in_recorded_title_commands",
            "queue_capacity":CAPACITY, "shader_limit":MAX_SHADERS,
            "frame_interval":"between_game_present_calls_including_unsuccessful", "frame_shader_sample":"at_most_one_per_stage_lane",
            "gpu_time":"completed_timestamp_windows", "memory_attribution":"overlapping_engine_counters"});
        line(&mut events, "session", &meta)?;
        events.flush()?;
        Ok(Self {
            dir: dir.into(),
            events,
            meta,
            shaders: Vec::new(),
            previous: Vec::new(),
            window_start_us: 0,
            first_activity: None,
            last_activity: Activity::default(),
            frames: 0,
            distribution: Distribution::default(),
            worst: Vec::new(),
            slow_preparations: Vec::new(),
            gpu_totals_us: [0; 3],
            gpu_samples: 0,
            gpu_pipelines: Vec::new(),
            memory: Memory::default(),
            peaks: BTreeMap::new(),
        })
    }

    fn event(&mut self, event: Event) -> io::Result<()> {
        match event {
            Event::Frame(frame) => {
                self.frames += 1;
                if let Some(us) = frame.interval_us {
                    self.distribution.add(us);
                    let preceding_memory = (self.window_start_us != 0
                        && self.window_start_us <= frame.elapsed_us)
                        .then_some(NearbyMemory {
                            elapsed_us: self.window_start_us,
                            local_used_bytes: self.memory.local_used_bytes,
                            shared_used_bytes: self.memory.shared_used_bytes,
                            process_private_bytes: self.memory.process_private_bytes,
                        });
                    top(
                        &mut self.worst,
                        WorstFrame {
                            frame,
                            preceding_memory,
                        },
                        |f| f.frame.interval_us.unwrap_or(0),
                    );
                }
                line(&mut self.events, "frame", frame)
            }
            Event::Prepare(item) => {
                top(&mut self.slow_preparations, item, |p| p.duration_us);
                line(&mut self.events, "shader_prepare", item)
            }
            Event::Gpu(window) => {
                self.gpu_samples +=
                    window.title_and_present_lists + window.sync_lists + window.compare_lists;
                for (sum, us) in self.gpu_totals_us.iter_mut().zip([
                    window.title_and_present_us,
                    window.sync_us,
                    window.compare_us,
                ]) {
                    *sum += us;
                }
                line(&mut self.events, "gpu_window", window)
            }
            Event::Pipeline(item) => {
                line(&mut self.events, "gpu_pipeline_window", &item)?;
                top(&mut self.gpu_pipelines, item, |p| p.gpu_us);
                Ok(())
            }
        }
    }

    fn sample(&mut self, trace: &Recorder, snapshot: Snapshot) -> io::Result<()> {
        let now = trace.elapsed(Instant::now());
        let Snapshot { memory, activity } = snapshot;
        // Only copy new handles under the registry lock. Counts and I/O are read outside it.
        let old = self.shaders.len();
        {
            let r = trace.registry.lock().unwrap_or_else(|e| e.into_inner());
            self.shaders.extend_from_slice(&r.rows[old..]);
        }
        for row in &self.shaders[old..] {
            line(
                &mut self.events,
                "shader",
                json!({"id":row.id,"stage":row.stage,"hash":row.hash}),
            )?;
        }
        self.previous.resize(self.shaders.len(), 0);
        let mut changed = Vec::new();
        for (row, last) in self.shaders.iter().zip(&mut self.previous) {
            let count = row.commands.load(Relaxed);
            if count > *last {
                changed.push((row.id, count - *last));
            }
            *last = count;
        }
        line(
            &mut self.events,
            "shader_window",
            json!({"start_us":self.window_start_us,"end_us":now,"id_count_deltas":changed}),
        )?;
        if self.first_activity.is_some() {
            line(
                &mut self.events,
                "process_window",
                json!({
                    "start_us":self.window_start_us, "end_us":now, "delta":activity.since(self.last_activity)
                }),
            )?;
        } else {
            self.first_activity = Some((now, activity));
        }
        self.last_activity = activity;
        self.window_start_us = now;
        self.memory = memory;
        let values = serde_json::to_value(memory).map_err(io::Error::other)?;
        if let Some(fields) = values.as_object() {
            for (name, value) in fields {
                if let Some(bytes) = value.as_u64() {
                    let peak = self.peaks.entry(name.clone()).or_insert((bytes, now));
                    if bytes > peak.0 {
                        *peak = (bytes, now);
                    }
                }
            }
        }
        line(
            &mut self.events,
            "memory",
            json!({"elapsed_us":now,"bytes":memory}),
        )?;
        self.events.flush()
    }

    fn checkpoint(&self, trace: &Recorder, status: &str) -> io::Result<()> {
        let mut used: Vec<_> = self
            .shaders
            .iter()
            .zip(&self.previous)
            .filter(|(_, hits)| **hits > 0)
            .collect();
        let distinct = used.len();
        if used.len() > 20 {
            used.select_nth_unstable_by_key(20, |(shader, hits)| {
                (std::cmp::Reverse(**hits), shader.id)
            });
            used.truncate(20);
        }
        used.sort_unstable_by_key(|(shader, hits)| (std::cmp::Reverse(**hits), shader.id));
        let ranked: Vec<_> = used
            .iter()
            .map(|(s, n)| json!({"id":s.id,"stage":s.stage,"hash":s.hash,"commands":n}))
            .collect();
        let shader = |id: u32| id.checked_sub(1).and_then(|i| self.shaders.get(i as usize));
        let worst: Vec<_> = self
            .worst
            .iter()
            .map(|item| {
                let mut row = serde_json::to_value(item).map_err(io::Error::other)?;
                row["sampled_shaders"] = json!(
                    item.frame
                        .sampled_shader_ids
                        .iter()
                        .filter_map(|&id| shader(id))
                        .map(|s| json!({"id":s.id,"stage":s.stage,"hash":s.hash}))
                        .collect::<Vec<_>>()
                );
                Ok::<_, io::Error>(row)
            })
            .collect::<io::Result<_>>()?;
        let preparations: Vec<_> = self
            .slow_preparations
            .iter()
            .map(|p| {
                let mut row = serde_json::to_value(p).map_err(io::Error::other)?;
                if let Some(s) = shader(p.shader_id) {
                    row["stage"] = json!(s.stage);
                    row["hash"] = json!(s.hash);
                }
                Ok::<_, io::Error>(row)
            })
            .collect::<io::Result<_>>()?;
        let peaks: BTreeMap<_, _> = self
            .peaks
            .iter()
            .map(|(k, &(bytes, at))| (k, json!({"bytes":bytes, "elapsed_us":at})))
            .collect();
        let lost = trace.lost_frames.load(Relaxed);
        let lost_preps = trace.lost_preparations.load(Relaxed);
        let refused = trace.refused_registrations.load(Relaxed);
        let activity = self.first_activity.and_then(|(first_us, first)| {
            let wall_us = self
                .window_start_us
                .checked_sub(first_us)
                .filter(|n| *n > 0)?;
            let delta = self.last_activity.since(first);
            let writer_pct = delta
                .writer_cpu_us
                .map(|cpu| 100.0 * cpu as f64 / wall_us as f64);
            Some((wall_us, delta, writer_pct))
        });
        let summary = json!({"session":self.meta, "status":status, "checkpoint_us":self.window_start_us,
            "frames_written":self.frames, "frames_observed":trace.frames.load(Relaxed), "frames_dropped_by_trace":lost,
            "shader_prepare_events_dropped":lost_preps, "shader_registrations_refused":refused,
            "gpu_events_dropped":trace.lost_gpu_events.load(Relaxed), "gpu_timestamp_samples":self.gpu_samples,
            "gpu_measured_us":(self.gpu_samples != 0).then(|| json!({"title_and_present":self.gpu_totals_us[0],
                "sync":self.gpu_totals_us[1], "compare":self.gpu_totals_us[2]})),
            "top_gpu_pipeline_windows":self.gpu_pipelines,
            "frame_time":self.distribution.json(), "worst_frames":worst, "distinct_used_shaders":distinct,
            "shader_stage_commands":self.previous.iter().sum::<u64>(),
            "top_shaders":ranked, "slow_shader_preparations":preparations,
            "process_activity":activity.map(|(wall_us, delta, writer_pct)| json!({
                "wall_us":wall_us, "delta":delta, "writer_pct_one_core":writer_pct})),
            "memory_last":self.memory, "memory_peaks":peaks});
        replace(&self.dir, "summary.json", |w| {
            serde_json::to_writer_pretty(&mut *w, &summary).map_err(io::Error::other)?;
            writeln!(w)
        })?;
        replace(&self.dir, "summary.md", |w| {
            writeln!(w, "# Трасса VIctory\n")?;
            writeln!(
                w,
                "Состояние `{status}`. Кадров записано **{}**, потеряно при сборе **{lost}**. Использовано шейдеров **{distinct}**. Потеряно событий подготовки **{lost_preps}**, отказов регистрации **{refused}**.\n",
                self.frames
            )?;
            let ms = |v: Option<u64>| {
                v.map_or_else(|| "—".into(), |v| format!("{:.2}", v as f64 / 1000.0))
            };
            if let Some((wall, delta, Some(pct))) = activity {
                writeln!(
                    w,
                    "За {:.2} с поток записи использовал {} мс CPU ({pct:.3}% одного логического ядра). Все потоки процесса вместе — {} мс CPU.\n",
                    wall as f64 / 1e6,
                    ms(delta.writer_cpu_us),
                    ms(delta.process_cpu_us)
                )?;
            }
            writeln!(
                w,
                "| Медиана, мс | p95, мс | p99, мс | Максимум, мс | От 50 мс | От 100 мс |\n| ---: | ---: | ---: | ---: | ---: | ---: |"
            )?;
            writeln!(
                w,
                "| {} | {} | {} | {} | {} | {} |",
                ms(self.distribution.percentile(50)),
                ms(self.distribution.percentile(95)),
                ms(self.distribution.percentile(99)),
                ms((self.distribution.count > 0).then_some(self.distribution.max)),
                self.distribution.over_50,
                self.distribution.over_100
            )?;
            writeln!(
                w,
                "\n## Самые долгие кадры\n\n| Кадр | От старта, с | Интервал, мс | Ожидание очереди CPU, мс | Рисование / вычисления | PSO в очереди | Замеченные шейдеры |\n| ---: | ---: | ---: | ---: | ---: | ---: | --- |"
            )?;
            for item in &self.worst {
                let f = &item.frame;
                let ops = f
                    .work
                    .map_or_else(|| "—".into(), |v| format!("{} / {}", v.draws, v.dispatches));
                let ids = f
                    .sampled_shader_ids
                    .iter()
                    .filter_map(|&id| shader(id))
                    .map(|s| format!("{} `{}`", s.stage, s.hash))
                    .collect::<Vec<_>>()
                    .join(", ");
                writeln!(
                    w,
                    "| {} | {:.2} | {} | {} | {} | {} | {} |",
                    f.frame,
                    f.elapsed_us as f64 / 1e6,
                    ms(f.interval_us),
                    ms(f.work.map(|v| v.queue_wait_us)),
                    ops,
                    f.present.pending_pipelines,
                    if ids.is_empty() { "—" } else { &ids }
                )?;
            }
            writeln!(
                w,
                "\n## Пики памяти\n\n| Счётчик | МиБ | От старта, с |\n| --- | ---: | ---: |"
            )?;
            for (name, &(n, at)) in &self.peaks {
                writeln!(
                    w,
                    "| `{name}` | {:.1} | {:.2} |",
                    n as f64 / 1048576.0,
                    at as f64 / 1e6
                )?;
            }
            writeln!(
                w,
                "\n## Часто использованные шейдеры\n\n| Стадия | Хеш | Записано команд со стадией |\n| --- | --- | ---: |"
            )?;
            for (s, n) in &used {
                writeln!(w, "| {} | `{}` | {} |", s.stage, s.hash, n)?;
            }
            if !self.slow_preparations.is_empty() {
                writeln!(
                    w,
                    "\n## Долгая подготовка шейдеров на CPU\n\n| От старта, с | Стадия и хеш | Длительность, мс | Результат |\n| ---: | --- | ---: | --- |"
                )?;
                for p in &self.slow_preparations {
                    let name = shader(p.shader_id).map_or_else(
                        || format!("#{}", p.shader_id),
                        |s| format!("{} `{}`", s.stage, s.hash),
                    );
                    writeln!(
                        w,
                        "| {:.2} | {} | {} | {} |",
                        p.start_us as f64 / 1e6,
                        name,
                        ms(Some(p.duration_us)),
                        if p.ok { "готов" } else { "ошибка" }
                    )?;
                }
            }
            if self.gpu_samples > 0 {
                writeln!(
                    w,
                    "\n## Время GPU по меткам D3D12\n\nЗа {} измеренных списков команд. Игра и вывод — {:.1} мс, синхронизация копий — {:.1} мс, сравнение — {:.1} мс.",
                    self.gpu_samples,
                    self.gpu_totals_us[0] as f64 / 1000.0,
                    self.gpu_totals_us[1] as f64 / 1000.0,
                    self.gpu_totals_us[2] as f64 / 1000.0
                )?;
            }
            if !self.gpu_pipelines.is_empty() {
                writeln!(
                    w,
                    "\n| Конвейер | Кадров в окне | Привязок | Время GPU в окне, мс |\n| --- | ---: | ---: | ---: |"
                )?;
                for p in &self.gpu_pipelines {
                    writeln!(
                        w,
                        "| `{}` | {} | {} | {:.2} |",
                        p.pipeline,
                        p.report_frames,
                        p.bindings,
                        p.gpu_us as f64 / 1000.0
                    )?;
                }
            }
            writeln!(
                w,
                "\nИнтервал измерен между вызовами показа игры, включая неудачные попытки. Шейдеры учитываются при записи команд. Ожидание очереди измерено на CPU. Полные ряды и словарь идентификаторов находятся в [events.jsonl](events.jsonl), числовая сводка — в [summary.json](summary.json)."
            )
        })
    }

    pub(super) fn run(&mut self, trace: &Recorder, probe: fn() -> Snapshot) -> io::Result<()> {
        self.sample(trace, probe())?;
        self.checkpoint(trace, "running")?;
        let mut sampled = Instant::now();
        let mut checkpoint = sampled;
        loop {
            let closing = trace.closing.load(std::sync::atomic::Ordering::SeqCst);
            for _ in 0..CAPACITY {
                let Some(event) = trace.events.pop() else {
                    break;
                };
                self.event(event)?;
            }
            if closing
                && trace.producers.load(std::sync::atomic::Ordering::SeqCst) == 0
                && trace.events.is_empty()
            {
                self.sample(trace, probe())?;
                line(
                    &mut self.events,
                    "end",
                    json!({"elapsed_us":self.window_start_us, "frames_written":self.frames}),
                )?;
                self.events.flush()?;
                return self.checkpoint(trace, "complete");
            }
            if sampled.elapsed() >= Duration::from_secs(1) {
                self.sample(trace, probe())?;
                sampled = Instant::now();
                if checkpoint.elapsed() >= Duration::from_secs(5) {
                    self.checkpoint(trace, "running")?;
                    checkpoint = sampled;
                }
            }
            if trace.events.is_empty() {
                thread::park_timeout(Duration::from_millis(32));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_edges_are_bounded_and_slow_frames_keep_their_ids() {
        let mut dist = Distribution::default();
        assert_eq!(dist.percentile(95), None);
        for n in 1..=100 {
            dist.add(n * 1000);
        }
        for n in [50, 95, 99] {
            let got = dist.percentile(n).unwrap();
            assert!(got >= n * 1000 && got <= n * 1000 + n * 1000 / 128);
        }
        assert_eq!(dist.over_50, 51);
        assert_eq!(dist.over_100, 1);
        let mut worst = Vec::new();
        for n in 0..90 {
            top(&mut worst, (n, n % 15), |x| x.1);
        }
        assert_eq!(worst.len(), 12);
        assert_eq!(worst[0], (14, 14));
    }
}
