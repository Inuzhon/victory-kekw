use serde_json::Value;
use std::fs;
use std::time::{Duration, Instant};
use victory_trace::{Activity, FrameCursor, Memory, Present, Session, Snapshot, Work};

fn snapshot() -> Snapshot {
    static CPU: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let counter = CPU.fetch_add(50, std::sync::atomic::Ordering::Relaxed);
    Snapshot {
        activity: Activity {
            writer_cpu_us: Some(counter),
            ..Default::default()
        },
        memory: Memory {
            local_used_bytes: Some(12 << 20),
            shared_used_bytes: Some(3 << 20),
            translated_dxil_bytes: 4096,
            ..Default::default()
        },
    }
}

#[test]
fn recorded_session_can_be_read_while_running_and_after_exit() {
    let dir = tempfile::tempdir().unwrap();
    let session = Session::start(dir.path(), "quoted \"build\"", "test", snapshot).unwrap();
    let checkpoint = session.directory.join("summary.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !checkpoint.is_file() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let initial: Value = serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
    assert_eq!(initial["status"], "running");
    assert!(initial["frame_time"]["p99_us"].is_null());
    assert!(initial["gpu_measured_us"].is_null());
    let trace = session.recorder().unwrap();
    let shader = trace.register("compute", "hash-mask").unwrap();
    let alias = trace.register("compute", "hash-mask").unwrap();
    assert!(std::sync::Arc::ptr_eq(&shader, &alias));
    let unused = trace.register("pixel", "compiled-only").unwrap();
    let mut frames = FrameCursor::default();
    let start = Instant::now();
    frames.present(trace, start, None, 10, Work::default(), Present::default());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for _ in 0..40 {
                    shader.recorded(trace);
                }
            });
        }
    });
    drop(unused);
    trace.waited(320);
    let elapsed = Duration::from_millis(80);
    frames.present(
        trace,
        start + elapsed,
        Some(elapsed),
        11,
        Work {
            dispatches: 160,
            cache_misses: 3,
            ..Default::default()
        },
        Present {
            pending_pipelines: 7,
            first_hresult: -1,
            retry_hresult: Some(0),
        },
    );
    trace.preparation(
        "compute",
        "hash-mask",
        start,
        Duration::from_millis(12),
        true,
    );
    trace.gpu_window(2, [100, 1, 200, 1, 350, 2]);
    trace.gpu_pipeline(256, "compute \"hash\"".into(), 4, 600);
    assert!(session.finish(Duration::from_secs(5)));
    assert!(session.finish(Duration::from_secs(1)));
    assert!(session.recorder().is_none());
    let report: Value = serde_json::from_slice(&fs::read(checkpoint).unwrap()).unwrap();
    assert_eq!(report["status"], "complete");
    assert_eq!(report["frames_written"], 2);
    assert_eq!(report["frame_time"]["intervals"], 1);
    assert_eq!(report["frame_time"]["p99_us"], 80000);
    assert_eq!(report["frame_time"]["at_least_50ms"], 1);
    assert_eq!(report["distinct_used_shaders"], 1);
    assert_eq!(report["top_shaders"][0]["commands"], 160);
    assert_eq!(report["worst_frames"][0]["work"]["queue_wait_us"], 320);
    assert_eq!(
        report["worst_frames"][0]["sampled_shader_ids"][0],
        report["top_shaders"][0]["id"]
    );
    assert_eq!(
        report["worst_frames"][0]["sampled_shaders"][0]["hash"],
        "hash-mask"
    );
    assert_eq!(
        report["worst_frames"][0]["preceding_memory"]["local_used_bytes"],
        12 << 20
    );
    assert_eq!(report["slow_shader_preparations"][0]["stage"], "compute");
    assert_eq!(report["shader_stage_commands"], 160);
    assert_eq!(report["worst_frames"][0]["first_hresult"], -1);
    assert_eq!(report["worst_frames"][0]["retry_hresult"], 0);
    assert!(
        report["process_activity"]["delta"]["writer_cpu_us"]
            .as_u64()
            .unwrap()
            >= 50
    );
    assert!(report["process_activity"]["delta"]["io_read_bytes"].is_null());
    assert_eq!(
        report["memory_peaks"]["local_used_bytes"]["bytes"],
        12 << 20
    );
    assert_eq!(report["memory_last"]["shared_used_bytes"], 3 << 20);
    assert_eq!(report["gpu_timestamp_samples"], 4);
    assert_eq!(report["gpu_measured_us"]["title_and_present"], 350);
    assert_eq!(
        report["top_gpu_pipeline_windows"][0]["pipeline"],
        "compute \"hash\""
    );
    assert_eq!(report["frames_dropped_by_trace"], 0);
    let data = fs::read_to_string(session.directory.join("events.jsonl")).unwrap();
    let rows: Vec<Value> = data
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.first().unwrap()["build"], "quoted \"build\"");
    assert_eq!(rows.last().unwrap()["type"], "end");
    assert_eq!(rows.iter().filter(|v| v["type"] == "shader").count(), 2);
    let total: u64 = rows
        .iter()
        .filter(|v| v["type"] == "shader_window")
        .flat_map(|v| v["id_count_deltas"].as_array().unwrap())
        .map(|r| r[1].as_u64().unwrap())
        .sum();
    assert_eq!(total, 160);
    assert!(
        fs::read_to_string(session.directory.join("summary.md"))
            .unwrap()
            .contains("hash-mask")
    );
    let other = Session::start(dir.path(), "next", "test", snapshot).unwrap();
    assert_ne!(other.directory, session.directory);
    assert!(other.finish(Duration::from_secs(5)));
}

#[test]
fn trace_directory_obeys_asset_policy() {
    let bad = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("forbidden-trace-output");
    assert!(Session::start(&bad, "test", "test", snapshot).is_err());
    assert!(!bad.exists());
}
