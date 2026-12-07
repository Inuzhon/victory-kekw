use super::*;

/// One file at a time. A single worker cannot overlap another file here,
/// so use the caller rather than spawning a thread and immediately joining it.
pub(crate) fn for_sources<T: Sync>(jobs: &[T], threads: usize, work: impl Fn(&T) + Sync) {
    match threads.min(jobs.len()) {
        0 => (),
        1 => jobs.iter().for_each(work),
        n => {
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..n {
                    s.spawn(|| {
                        while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                            work(job);
                        }
                    });
                }
            });
        }
    }
}

#[test]
pub(crate) fn precompile_visits_each_source_once_and_singletons_stay_on_the_caller() {
    let caller = std::thread::current().id();
    for (n, threads) in [(0, 8), (1, 8), (7, 1), (137, 6)] {
        let jobs: Vec<_> = (0..n).map(|_| AtomicUsize::new(0)).collect();
        for_sources(&jobs, threads, |seen| {
            if n.min(threads) == 1 { assert_eq!(caller, std::thread::current().id()); }
            seen.fetch_add(1, Ordering::Relaxed);
        });
        assert!(jobs.into_iter().all(|s| s.into_inner() == 1));
    }
}

/// `precompile`'s progress: the file being worked on out of all of them, and the bytes of
/// the files before it out of all their bytes.
pub(crate) fn progress_line(shaders: usize, at: (usize, usize, u64, u64), secs: f64) -> String {
    let (file, files, bytes_before, total_bytes) = at;
    format!(
        "{shaders} shaders in the cache, file {file} of {files} ({} %, {} % of bytes), {secs:.0} s",
        file * 100 / files.max(1),
        bytes_before * 100 / total_bytes.max(1),
    )
}

/// Every shader found into the cache runs translate from.
pub fn precompile(paths: Vec<PathBuf>, jobs: Option<usize>) -> Result<()> {
    compile_sources(paths, jobs, false, None)
}

pub(crate) fn compile_sources(
    paths: Vec<PathBuf>, jobs: Option<usize>, strict: bool, notice: Option<&crate::preload_progress::Notice>,
) -> Result<()> {
    use crate::preload_progress::{Notice, Stage};
    let cfg = victory_core::Config::load()?;
    victory_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?);
    let paths = crate::default_paths(paths)?;
    let threads =
        jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    let started = std::time::Instant::now();
    let seen = Mutex::new(HashSet::new());
    let done = AtomicUsize::new(0);
    let failed = Mutex::new(BTreeMap::<String, (usize, String)>::new());
    Notice::update(notice, Stage::Scanning, 0, 0);
    // Counted first, from metadata alone, so progress has a total to print against.
    let mut files = Vec::new();
    for root in &paths {
        for entry in walkdir::WalkDir::new(root) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if strict => return Err(e.into()),
                Err(_) => continue,
            };
            if !entry.file_type().is_file() || !may_hold_shaders(entry.path()) {
                continue;
            }
            let len = match entry.metadata() {
                Ok(meta) => meta.len(),
                Err(e) if strict => return Err(e.into()),
                Err(_) => 0,
            };
            if len <= MAX_FILE {
                files.push((entry.into_path(), len));
            }
        }
    }
    let total_bytes: u64 = files.iter().map(|f| f.1).sum();
    let mut bytes_before = 0;
    for (index, (path, len)) in files.iter().enumerate() {
        let at = (index + 1, files.len(), bytes_before, total_bytes);
        bytes_before += len;
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(e) if strict => return Err(e).with_context(|| path.display().to_string()),
            Err(_) => continue,
        };
        let jobs = sources(&data);
        let stage = Stage::Shaders { file: index + 1, files: files.len() };
        Notice::update(notice, stage, 0, jobs.len());
        let checked = AtomicUsize::new(0);
        let compile = |job: &Source<'_>| {
            let Some(bytes) = job.bytes() else { return };
            let hash = blake3::hash(&bytes);
            if !lock(&seen).insert(hash) {
                return;
            }
            match contain_panic(|| victory_hle::modules::d3d12x::precompile(&bytes)) {
                Ok(_) => {
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if n.is_multiple_of(1000) {
                        println!("{}", progress_line(n, at, started.elapsed().as_secs_f64()));
                    }
                }
                Err(why) => {
                    let mut failed = lock(&failed);
                    failed.entry(why).or_insert_with(|| (0, hash.to_hex()[..16].to_owned())).0 += 1;
                }
            }
        };
        for_sources(&jobs, threads, |job| {
            compile(job);
            if notice.is_some() {
                let n = checked.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_multiple_of(32) || n == jobs.len() {
                    Notice::update(notice, stage, n, jobs.len());
                }
            }
        });
    }
    let failed = failed.into_inner().unwrap_or_else(|e| e.into_inner());
    println!(
        "{} shaders in the cache, {} do not translate, {:.0} s",
        done.load(Ordering::Relaxed),
        failed.values().map(|f| f.0).sum::<usize>(),
        started.elapsed().as_secs_f64()
    );
    for (why, (n, hash)) in failed {
        println!("  {n:>5}  {why}  (e.g. {hash})");
    }
    Ok(())
}
