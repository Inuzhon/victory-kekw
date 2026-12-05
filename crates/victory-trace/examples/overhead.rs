//! Paired CPU microbenchmark of the real producer. The writer runs normally.
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use victory_trace::{FrameCursor, Present, Recorder, Session, ShaderCount, Snapshot, Work};

const COMMANDS: usize = 4_000;
const FRAMES: usize = 32;
const PAIRS: usize = 21;

fn batch(
    active: Option<&Recorder>,
    stages: &[Arc<ShaderCount>],
    cursor: &mut FrameCursor,
    draws: &mut u64,
) -> u64 {
    let start = Instant::now();
    for _ in 0..FRAMES {
        for i in 0..COMMANDS {
            if let Some(trace) = black_box(active) {
                stages[i % 4].recorded(trace);
                stages[4].recorded(trace);
            }
            black_box(i);
        }
        if let Some(trace) = active {
            *draws += COMMANDS as u64;
            cursor.present(
                trace,
                Instant::now(),
                Some(Duration::from_micros(16_667)),
                *draws / COMMANDS as u64,
                Work {
                    draws: *draws,
                    ..Default::default()
                },
                Present::default(),
            );
        }
    }
    start.elapsed().as_nanos() as u64
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("usage: overhead <external output directory>")?,
    );
    let session = Session::start(
        &path,
        "synthetic-producer-benchmark",
        "synthetic",
        Snapshot::default,
    )?;
    let rec = session.recorder().unwrap();
    let stages: Vec<_> = (0..5)
        .map(|i| {
            rec.register(
                if i < 4 { "pixel" } else { "vertex" },
                &format!("synthetic-{i}"),
            )
            .unwrap()
        })
        .collect();
    let mut cursor = FrameCursor::default();
    let mut draws = 0;
    let mut pairs = Vec::new();
    for n in 0..=PAIRS {
        let mut run = |on| {
            batch(
                if on { Some(rec) } else { None },
                &stages,
                &mut cursor,
                &mut draws,
            )
        };
        let (off, on) = if n % 2 == 0 {
            let off = run(false);
            (off, run(true))
        } else {
            let on = run(true);
            (run(false), on)
        };
        if n > 0 {
            pairs.push((on as f64 - off as f64) / (FRAMES * COMMANDS) as f64);
        }
    }
    pairs.sort_by(f64::total_cmp);
    let median = pairs[PAIRS / 2];
    let p95 = pairs[(PAIRS * 95).div_ceil(100) - 1];
    if !session.finish(Duration::from_secs(5)) {
        return Err("writer did not finish".into());
    }
    println!(
        "{}",
        serde_json::json!({"scenario":"synthetic_cpu_recording", "pairs":PAIRS, "commands_per_frame":COMMANDS,
        "shader_stages_per_command":2, "median_added_ns_per_command":median, "p95_added_ns_per_command":p95,
        "median_added_ms_per_4000_commands":median*COMMANDS as f64/1e6,
        "p95_added_ms_per_4000_commands":p95*COMMANDS as f64/1e6, "session":session.directory})
    );
    Ok(())
}
