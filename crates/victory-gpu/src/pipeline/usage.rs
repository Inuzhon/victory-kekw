//! Title requests, including a pipeline still compiling. Offline warm never calls ready().
use std::collections::HashMap;
use std::fmt::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::Shader;

pub(super) struct Record {
    shaders: Vec<(&'static str, String)>,
    first_frame: u64,
    skipped: bool,
    requests: AtomicU64,
}

impl Record {
    pub(super) fn request(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
    }
}

struct Session {
    path: PathBuf,
    records: Mutex<HashMap<String, Arc<Record>>>,
    last_written: Mutex<u64>,
}

static SESSION: OnceLock<Option<Session>> = OnceLock::new();

pub(super) fn register(key: &str, shaders: &[Arc<Shader>], skipped: bool) -> Option<Arc<Record>> {
    let session = SESSION
        .get_or_init(|| {
            if std::env::var_os("VICTORY_SHADER_USAGE").is_some_and(|v| v == "0") {
                return None;
            }
            let dir = super::library::folder()?.join("shader-usage");
            if let Err(error) = std::fs::create_dir_all(&dir) {
                tracing::warn!(%error, "cannot create shader usage directory");
                return None;
            }
            let time = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let path = dir.join(format!("{time}-{}.tsv", std::process::id()));
            tracing::info!(path = %path.display(), "recording shader requests");
            if let Err(error) = std::thread::Builder::new()
                .name("victory-shader-usage".into())
                .spawn(|| {
                    loop {
                        std::thread::sleep(Duration::from_secs(10));
                        save();
                    }
                })
            {
                tracing::warn!(%error, "shader usage will be saved on exit");
            }
            Some(Session {
                path,
                records: Mutex::default(),
                last_written: Mutex::new(0),
            })
        })
        .as_ref()?;
    let mut records = session.records.lock().unwrap_or_else(|e| e.into_inner());
    Some(
        records
            .entry(key.to_owned())
            .or_insert_with(|| {
                Arc::new(Record {
                    shaders: shaders.iter().map(|s| (s.stage, s.hash.clone())).collect(),
                    first_frame: crate::frame::current(),
                    skipped,
                    requests: AtomicU64::new(0),
                })
            })
            .clone(),
    )
}

fn report(records: &[Arc<Record>]) -> (u64, String) {
    let mut counts = HashMap::new();
    let mut total = 0;
    for record in records {
        let requests = record.requests.load(Ordering::Relaxed);
        if requests == 0 {
            continue;
        }
        total += requests;
        for (stage, hash) in &record.shaders {
            let row =
                counts
                    .entry((stage, hash))
                    .or_insert((0u64, 0u64, 0usize, record.first_frame));
            row.0 += requests;
            if record.skipped {
                row.1 += requests;
            }
            row.2 += 1;
            row.3 = row.3.min(record.first_frame);
        }
    }
    let mut rows: Vec<_> = counts.into_iter().collect();
    rows.sort_unstable_by_key(|(id, row)| (std::cmp::Reverse(row.0), *id));
    let mut text = String::from(
        "stage\thash\tpipeline_requests\tpolicy_skipped\tdistinct_pipelines\tfirst_frame\n",
    );
    for ((stage, hash), (requests, skipped, pipelines, first)) in rows {
        writeln!(
            text,
            "{stage}\t{hash}\t{requests}\t{skipped}\t{pipelines}\t{first}"
        )
        .unwrap();
    }
    (total, text)
}

pub(super) fn save() {
    let Some(Some(session)) = SESSION.get() else {
        return;
    };
    let mut last = session
        .last_written
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let records: Vec<_> = session
        .records
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect();
    let (total, text) = report(&records);
    if total != *last {
        match super::library::write_atomically(&session.path, text.as_bytes()) {
            Ok(()) => *last = total,
            Err(error) => tracing::warn!(%error, "shader usage report not saved"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_shared_stages_and_skipped_requests() {
        let row = |first_frame, skipped, n| {
            Arc::new(Record {
                shaders: vec![("pixel", "abc".into())],
                first_frame,
                skipped,
                requests: AtomicU64::new(n),
            })
        };
        let (total, text) = report(&[row(4, false, 9), row(2, true, 3), row(1, false, 0)]);
        assert_eq!(total, 12);
        assert!(text.ends_with("pixel\tabc\t12\t3\t2\t2\n"));
    }
}
