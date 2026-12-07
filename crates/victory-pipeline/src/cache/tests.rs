use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Upper {
    version: u32,
    runs: AtomicUsize,
}

impl Converter for Upper {
    fn id(&self) -> &'static str {
        "test.upper"
    }
    fn version(&self) -> u32 {
        self.version
    }
    fn convert(&self, input: &[u8]) -> Result<Vec<u8>> {
        self.runs.fetch_add(1, Ordering::Relaxed);
        Ok(input.to_ascii_uppercase())
    }
}

#[test]
fn converts_once_then_hits() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = Cache::open(tmp.path().join("cache")).unwrap();
    let conv = Upper {
        version: 1,
        runs: AtomicUsize::new(0),
    };
    let a = cache.get_or_convert(&conv, b"abc").unwrap();
    let b = cache.get_or_convert(&conv, b"abc").unwrap();
    assert_eq!(a, b);
    assert_eq!(std::fs::read(&a).unwrap(), b"ABC");
    assert_eq!(conv.runs.load(Ordering::Relaxed), 1);
}

#[test]
fn chunks_hash_matches_concatenation_and_skips_concat_on_hit() {
    use std::cell::Cell;

    // A converter that records how many bytes its `convert` saw. Its
    // key hash still matches whatever `CacheKey::new` produces on the
    // concatenated bytes.
    struct Recording {
        seen: Cell<usize>,
    }
    // SAFETY: not actually sent between threads in this test.
    unsafe impl Send for Recording {}
    unsafe impl Sync for Recording {}
    impl Converter for Recording {
        fn id(&self) -> &'static str {
            "test.recording"
        }
        fn version(&self) -> u32 {
            1
        }
        fn convert(&self, input: &[u8]) -> Result<Vec<u8>> {
            self.seen.set(input.len());
            Ok(input.to_vec())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let cache = Cache::open(tmp.path().join("cache")).unwrap();
    let conv = Recording { seen: Cell::new(0) };
    let prefix: &[u8] = b"build-prefix";
    let body: &[u8] = b"container-body-xyz";

    // The chunked key matches the key of the joined bytes.
    let joined: Vec<u8> = [prefix, body].concat();
    assert_eq!(
        CacheKey::from_chunks(&conv, &[prefix, body]),
        CacheKey::new(&conv, &joined),
    );

    // First call misses: convert runs with the concatenated bytes.
    let path = cache.get_or_convert_chunks(&conv, &[prefix, body]).unwrap();
    assert_eq!(conv.seen.get(), prefix.len() + body.len());
    assert_eq!(std::fs::read(&path).unwrap(), joined);

    // Second call hits: convert is not called.
    conv.seen.set(usize::MAX);
    let again = cache.get_or_convert_chunks(&conv, &[prefix, body]).unwrap();
    assert_eq!(path, again);
    assert_eq!(conv.seen.get(), usize::MAX, "convert must not run on hit");
}

#[test]
fn peek_finds_only_entries_that_exist() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = Cache::open(tmp.path().join("cache")).unwrap();
    let conv = Upper {
        version: 1,
        runs: AtomicUsize::new(0),
    };
    let key = CacheKey::new(&conv, b"abc");
    assert!(cache.peek(&key).is_none());
    cache.get_or_convert(&conv, b"abc").unwrap();
    assert_eq!(cache.peek(&key), Some(cache.path_for(&key)));
}

#[test]
fn concurrent_identical_misses_share_one_conversion() {
    struct SlowUpper(AtomicUsize);
    impl Converter for SlowUpper {
        fn id(&self) -> &'static str { "test.slow-upper" }
        fn version(&self) -> u32 { 1 }
        fn convert(&self, input: &[u8]) -> Result<Vec<u8>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(40));
            Ok(input.to_ascii_uppercase())
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cache");
    let cache = Cache::open(&root).unwrap();
    let converter = SlowUpper(AtomicUsize::new(0));
    let input = vec![b'a'; 1 << 20];
    const WORKERS: usize = 32;
    let start = std::sync::Barrier::new(WORKERS);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS).map(|_| {
            let cache = Cache::open(&root).unwrap();
            let (start, converter, input) = (&start, &converter, &input);
            scope.spawn(move || {
                start.wait();
                cache.get_or_convert(converter, input).unwrap()
            })
        }).collect();
        let expected = cache.path_for(&CacheKey::new(&converter, &input));
        for worker in workers {
            assert_eq!(worker.join().unwrap(), expected);
        }
        assert_eq!(std::fs::read(&expected).unwrap(), vec![b'A'; input.len()]);
        let gate_path = std::fs::canonicalize(&root).unwrap().join(expected.strip_prefix(&root).unwrap());
        assert!(!gates().lock().unwrap().contains_key(&gate_path));
    });
    assert_eq!(converter.0.load(Ordering::Relaxed), 1);
}

#[test]
fn independent_keys_do_not_share_a_gate_and_registry_drains() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let first = Flight::acquire(&a);
    let same = Flight::acquire(&a);
    let other = Flight::acquire(&b);
    assert!(Arc::ptr_eq(first.gate.as_ref().unwrap(), same.gate.as_ref().unwrap()));
    assert!(!Arc::ptr_eq(first.gate.as_ref().unwrap(), other.gate.as_ref().unwrap()));
    let held = first.lock();
    assert!(other.gate.as_ref().unwrap().try_lock().is_ok());
    assert!(same.gate.as_ref().unwrap().try_lock().is_err());
    drop(held);
    drop(first);
    drop(same);
    drop(other);
    let entries = gates().lock().unwrap();
    assert!(!entries.contains_key(&a));
    assert!(!entries.contains_key(&b));
}

#[test]
fn failed_conversion_releases_gate_for_retry() {
    struct Retry(AtomicUsize);
    impl Converter for Retry {
        fn id(&self) -> &'static str { "test.retry" }
        fn version(&self) -> u32 { 1 }
        fn convert(&self, input: &[u8]) -> Result<Vec<u8>> {
            if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                anyhow::bail!("first conversion failed");
            }
            Ok(input.to_vec())
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let cache = Cache::open(tmp.path().join("cache")).unwrap();
    let converter = Retry(AtomicUsize::new(0));
    assert!(cache.get_or_convert(&converter, b"retry").is_err());
    let path = cache.get_or_convert(&converter, b"retry").unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"retry");
    assert_eq!(converter.0.load(Ordering::Relaxed), 2);
}

#[test]
fn failed_publication_removes_the_staging_file() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = Cache::open(tmp.path().join("cache")).unwrap();
    let conv = Upper {
        version: 1,
        runs: AtomicUsize::new(0),
    };
    let path = cache.path_for(&CacheKey::new(&conv, b"abc"));
    std::fs::create_dir_all(&path).unwrap();

    assert!(cache.get_or_convert(&conv, b"abc").is_err());
    assert!(path.is_dir());
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        1
    );
}

#[cfg(windows)]
#[test]
fn accepts_entry_published_concurrently_while_open() {
    use std::os::windows::fs::OpenOptionsExt;

    struct RacingUpper {
        cache: Cache,
        held: std::sync::Mutex<Option<std::fs::File>>,
    }

    impl Converter for RacingUpper {
        fn id(&self) -> &'static str {
            "test.upper"
        }
        fn version(&self) -> u32 {
            1
        }
        fn convert(&self, input: &[u8]) -> Result<Vec<u8>> {
            let output = input.to_ascii_uppercase();
            let key = CacheKey::new(self, input);
            let path = self.cache.path_for(&key);
            let dir = path.parent().unwrap();
            std::fs::create_dir_all(dir)?;
            std::fs::write(&path, &output)?;
            // FILE_SHARE_READ permits readers but prevents replacement while held.
            *self.held.lock().unwrap() = Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(1)
                    .open(&path)?,
            );
            let (probe, mut probe_file) = tempfile_in(dir)?;
            probe_file.write_all(&output)?;
            drop(probe_file);
            assert!(
                std::fs::rename(&probe, &path).is_err(),
                "the open reader must prevent replacing the published entry"
            );
            std::fs::remove_file(probe)?;
            Ok(output)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let cache = Cache::open(tmp.path().join("cache")).unwrap();
    let conv = RacingUpper {
        cache: cache.clone(),
        held: std::sync::Mutex::new(None),
    };
    let path = cache.get_or_convert(&conv, b"abc").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"ABC");
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        1
    );
}

#[test]
fn rename_race_returns_the_other_publishers_file() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging");
    let destination = dir.path().join("destination");
    std::fs::write(&staging, b"local output").unwrap();

    publish_staging(remove_staging_on_drop(staging.clone()), &destination, |_, _| {
        std::fs::write(&destination, b"other publisher output").unwrap();
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "destination was published first",
        ))
    })
    .unwrap();

    assert_eq!(
        std::fs::read(&destination).unwrap(),
        b"other publisher output"
    );
    assert!(!staging.exists());
}

#[test]
fn failed_rename_without_a_destination_returns_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging");
    let destination = dir.path().join("destination");
    std::fs::write(&staging, b"local output").unwrap();

    let error = publish_staging(remove_staging_on_drop(staging.clone()), &destination, |_, _| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "rename failed",
        ))
    })
    .unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(!destination.exists());
    assert!(!staging.exists());
}

#[test]
fn concurrent_callers_share_one_conversion() {
    use std::thread;
    use std::time::Duration;

    struct Slow {
        runs: AtomicUsize,
    }
    impl Converter for Slow {
        fn id(&self) -> &'static str {
            "test.slow"
        }
        fn version(&self) -> u32 {
            1
        }
        fn convert(&self, input: &[u8]) -> Result<Vec<u8>> {
            // Sleep so later arrivals pile up on the slot behind us.
            thread::sleep(Duration::from_millis(80));
            self.runs.fetch_add(1, Ordering::Relaxed);
            Ok(input.to_vec())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let cache = Cache::open(tmp.path().join("cache")).unwrap();
    let slow = Arc::new(Slow {
        runs: AtomicUsize::new(0),
    });

    let threads: Vec<_> = (0..8)
        .map(|i| {
            let cache = cache.clone();
            let slow = Arc::clone(&slow);
            thread::spawn(move || {
                // Stagger starts a hair so one arrives first.
                if i > 0 {
                    thread::sleep(Duration::from_millis(5));
                }
                cache.get_or_convert(&*slow, b"payload").unwrap()
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(slow.runs.load(Ordering::Relaxed), 1);
}

#[test]
fn staging_retries_collisions_without_changing_existing_files() {
    let dir = tempfile::tempdir().unwrap();
    let counter = AtomicU64::new(0);
    for n in 0..2 {
        std::fs::write(
            dir.path().join(format!(".tmp-{}-{n}", std::process::id())),
            b"stale",
        )
        .unwrap();
    }

    let (path, mut file) = create_tempfile_in(dir.path(), &counter).unwrap();
    file.write_all(b"fresh").unwrap();
    drop(file);
    assert_eq!(
        path.file_name().unwrap(),
        format!(".tmp-{}-2", std::process::id()).as_str()
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"fresh");
    for n in 0..2 {
        assert_eq!(
            std::fs::read(dir.path().join(format!(".tmp-{}-{n}", std::process::id()))).unwrap(),
            b"stale"
        );
    }
    assert_eq!(counter.load(Ordering::Relaxed), 3);
}

#[test]
fn staging_collision_retries_are_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let counter = AtomicU64::new(0);
    for n in 0..128 {
        std::fs::write(
            dir.path().join(format!(".tmp-{}-{n}", std::process::id())),
            b"stale",
        )
        .unwrap();
    }

    let error = create_tempfile_in(dir.path(), &counter).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(counter.load(Ordering::Relaxed), 128);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 128);
}

#[test]
fn staging_does_not_retry_other_io_errors() {
    let dir = tempfile::tempdir().unwrap();
    let counter = AtomicU64::new(0);
    let missing = dir.path().join("missing");

    let error = create_tempfile_in(&missing, &counter).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert_eq!(counter.load(Ordering::Relaxed), 1);
    assert!(!missing.exists());
}

#[test]
fn prune_removes_old_entries_only_once_hits_are_marked() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = Cache::open(tmp.path()).unwrap();
    let conv = Upper {
        version: 1,
        runs: AtomicUsize::new(0),
    };
    let entry = cache.get_or_convert(&conv, b"old").unwrap();
    let staging = entry.with_file_name(".tmp-1-0");
    std::fs::write(&staging, b"").unwrap();
    let hour = Duration::from_secs(3600);
    let past = SystemTime::now() - 2 * hour;
    for path in [&entry, &staging] {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(past)
            .unwrap();
    }
    assert_eq!(cache.prune(hour), (2, 0), "hits not marked for an hour yet");
    let since = tmp.path().join(TOUCHED_SINCE);
    File::options()
        .write(true)
        .open(&since)
        .unwrap()
        .set_modified(past)
        .unwrap();
    assert_eq!(cache.prune(hour), (1, 1));
    assert!(!entry.exists() && staging.exists());
}

#[test]
fn a_hit_marks_an_old_entry_used() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = Cache::open(tmp.path()).unwrap();
    let conv = Upper {
        version: 1,
        runs: AtomicUsize::new(0),
    };
    let entry = cache.get_or_convert(&conv, b"used").unwrap();
    let past = SystemTime::now() - Duration::from_secs(3 * 24 * 3600);
    File::options()
        .write(true)
        .open(&entry)
        .unwrap()
        .set_modified(past)
        .unwrap();
    cache.get_or_convert(&conv, b"used").unwrap();
    let age = std::fs::metadata(&entry)
        .unwrap()
        .modified()
        .unwrap()
        .elapsed()
        .unwrap();
    assert!(age < Duration::from_secs(3600));
}

#[test]
fn version_bump_invalidates() {
    let v1 = Upper {
        version: 1,
        runs: AtomicUsize::new(0),
    };
    let v2 = Upper {
        version: 2,
        runs: AtomicUsize::new(0),
    };
    assert_ne!(CacheKey::new(&v1, b"x"), CacheKey::new(&v2, b"x"));
}

#[test]
fn refuses_cache_inside_repo() {
    let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("cache");
    assert!(Cache::open(inside).is_err());
}
