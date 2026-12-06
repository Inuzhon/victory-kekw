use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::mem::DropGuard;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

use crate::Converter;

/// Identifies one conversion result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey(blake3::Hash);

impl CacheKey {
    pub fn new(converter: &dyn Converter, input: &[u8]) -> Self {
        Self::from_chunks(converter, &[input])
    }

    /// Like [`CacheKey::new`] but hashes a sequence of chunks in order
    /// without concatenating them first. The result matches what `new`
    /// would produce on the same bytes joined end-to-end.
    pub fn from_chunks(converter: &dyn Converter, chunks: &[&[u8]]) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(converter.id().as_bytes());
        h.update(&[0]);
        h.update(&converter.version().to_le_bytes());
        for c in chunks {
            h.update(c);
        }
        CacheKey(h.finalize())
    }

    pub fn to_hex(&self) -> String {
        self.0.to_hex().to_string()
    }
}

// Only in-flight keys occupy the registry. A hit never takes this lock.
type Gate = Mutex<()>;
type Gates = HashMap<PathBuf, Weak<Gate>>;

fn gates() -> &'static Mutex<Gates> {
    static GATES: OnceLock<Mutex<Gates>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

/// A lease keeps the per-output gate alive while the caller is working or
/// waiting. The registry lock is never held during conversion or file I/O.
struct Flight {
    path: PathBuf,
    gate: Option<Arc<Gate>>,
}

impl Flight {
    fn acquire(path: &Path) -> Self {
        let mut entries = gates().lock().unwrap_or_else(|e| e.into_inner());
        let gate = entries.get(path).and_then(Weak::upgrade).unwrap_or_else(|| {
            let gate = Arc::new(Mutex::new(()));
            entries.insert(path.to_owned(), Arc::downgrade(&gate));
            gate
        });
        Self { path: path.to_owned(), gate: Some(gate) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.gate.as_ref().expect("live lease").lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        // Drop the strong reference while the registry is locked. Otherwise
        // two simultaneous final drops could both observe another owner and
        // leave a dead entry behind.
        let mut entries = gates().lock().unwrap_or_else(|e| e.into_inner());
        drop(self.gate.take());
        if entries.get(&self.path).is_some_and(|gate| gate.strong_count() == 0) {
            entries.remove(&self.path);
        }
    }
}

/// Content-addressed store under the user's cache directory.
///
/// Cheap to clone (reference-counted inside). Within one process,
/// concurrent callers asking for the same key share one conversion: the
/// first thread does the work, the rest wait and read the published file.
/// Across processes two workers may still race; both outputs are
/// byte-identical (the key covers converter + input), so the publish
/// side treats a file already on disk as success rather than an error.
#[derive(Debug, Clone)]
pub struct Cache {
    root: PathBuf,
}

impl Cache {
    /// Opens (creating) a cache at `root`. Refuses locations inside the repo.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        victory_core::ensure_outside_repo(&root)?;
        std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
        let _ = File::create_new(root.join(TOUCHED_SINCE));
        Ok(Cache { root })
    }

    /// Marks an entry read without [`Cache::get_or_convert`] used, for
    /// [`Cache::prune`].
    pub fn mark_used(path: &Path) {
        if let Ok(meta) = std::fs::metadata(path) {
            touch(path, &meta);
        }
    }

    pub fn path_for(&self, key: &CacheKey) -> PathBuf {
        let hex = key.to_hex();
        self.root.join(&hex[..2]).join(&hex[2..])
    }

    /// Path of a cached entry, if one is on disk. No conversion is run.
    pub fn peek(&self, key: &CacheKey) -> Option<PathBuf> {
        let path = self.path_for(key);
        path.is_file().then_some(path)
    }
    /// Returns the cached output for `input`, converting it first if needed.
    ///
    /// Concurrent callers of this `Cache` with the same key share the
    /// work: only one `Converter::convert` runs, and the rest wait and
    /// read the published path.
    pub fn get_or_convert(&self, converter: &dyn Converter, input: &[u8]) -> Result<PathBuf> {
        self.get_or_convert_chunks(converter, &[input])
    }

    /// As [`get_or_convert`], but hashes a sequence of chunks in order
    /// without concatenating them. On a miss the converter receives the chunks
    /// directly and can read them without allocating a contiguous copy.
    ///
    /// Useful when the cache input is naturally built from a fixed prefix
    /// (a build fingerprint, settings) plus one large payload: concatenating
    /// those on every call allocates and memcpys bytes that never need to
    /// exist together in memory unless there is a cache miss.
    pub fn get_or_convert_chunks(
        &self,
        converter: &dyn Converter,
        chunks: &[&[u8]],
    ) -> Result<PathBuf> {
        self.get_or_convert_checked_chunks(converter, chunks, |_| true)
    }

    /// Like [`Self::get_or_convert_chunks`], with validation of existing
    /// entries before reuse. An invalid entry is converted and replaced.
    pub fn get_or_convert_checked_chunks(
        &self,
        converter: &dyn Converter,
        chunks: &[&[u8]],
        mut valid: impl FnMut(&Path) -> bool,
    ) -> Result<PathBuf> {
        let key = CacheKey::from_chunks(converter, chunks);
        let path = self.path_for(&key);
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.is_file()
            && valid(&path)
        {
            tracing::trace!(converter = converter.id(), key = %key.to_hex(), "cache hit");
            touch(&path, &meta);
            return Ok(path);
        }
        // Hash-identical misses in the same cache share one conversion.
        // Canonicalize the existing root so independent Cache instances and
        // root aliases converge, without changing the returned path.
        let gate_path = std::fs::canonicalize(&self.root)?
            .join(path.strip_prefix(&self.root).expect("cache key is under root"));
        let flight = Flight::acquire(&gate_path);
        let _guard = flight.lock();
        // A preceding converter may have published while we were waiting.
        if path.is_file() && valid(&path) {
            return Ok(path);
        }
        Self::publish(&path, converter, chunks)?;
        Ok(path)
    }

    /// Convert and atomically publish without looking for an existing entry.
    pub fn convert_and_store(&self, key: &CacheKey, converter: &dyn Converter, input: &[u8]) -> Result<()> {
        Self::publish(&self.path_for(key), converter, &[input])
    }

    fn publish(path: &Path, converter: &dyn Converter, chunks: &[&[u8]]) -> Result<()> {
        let output = converter
            .convert_chunks(chunks)
            .with_context(|| format!("converter {} v{}", converter.id(), converter.version()))?;
        let dir = path.parent().expect("hashed path has a parent");
        std::fs::create_dir_all(dir)?;
        // Write-then-rename so readers never see partial output.
        let (tmp, file) = tempfile_in(dir)?;
        let tmp = remove_staging_on_drop(tmp);
        {
            // Close before renaming, or before removing a failed write on Windows.
            let mut file = file;
            file.write_all(&output)?;
        }
        publish_staging(tmp, path, |staging, destination| {
            std::fs::rename(staging, destination)
        })?;
        Ok(())
    }
    /// Removes the entries not used for `max_age`, and returns how many
    /// were kept and removed. Hits mark an entry used ([`touch`]) only since
    /// [`TOUCHED_SINCE`] was made, so nothing goes before that is `max_age`
    /// old. An entry whose age is not known, a staging file, and one that
    /// cannot be removed are kept.
    pub fn prune(&self, max_age: Duration) -> (u64, u64) {
        let (mut kept, mut pruned) = (0, 0);
        let since = self.root.join(TOUCHED_SINCE);
        let age = |path: &Path| {
            std::fs::metadata(path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
        };
        if age(&since).is_none() {
            let _ = File::create_new(&since);
        }
        let ready = age(&since).is_some_and(|a| a >= max_age);
        for dir in std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
        {
            if !dir.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            for entry in std::fs::read_dir(dir.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let staging = entry.file_name().to_string_lossy().starts_with(".tmp-");
                let old = !staging && ready && age(&entry.path()).is_some_and(|a| a > max_age);
                if old && std::fs::remove_file(entry.path()).is_ok() {
                    pruned += 1;
                } else {
                    kept += 1;
                }
            }
        }
        tracing::info!(cache = "<path>", kept, pruned, "cache pruned");
        (kept, pruned)
    }
}

/// Made in a cache's folder when a build that marks hits ([`touch`]) first
/// opens it.
const TOUCHED_SINCE: &str = "touched-since";

/// Marks a hit entry used, for [`Cache::prune`]. Once a day at most.
fn touch(path: &Path, meta: &std::fs::Metadata) {
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    if meta
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|a| a > DAY)
        && let Ok(file) = File::options().write(true).open(path)
    {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn remove_staging_on_drop(path: PathBuf) -> DropGuard<PathBuf, impl FnOnce(PathBuf)> {
    DropGuard::new(path, |path| {
        let _ = std::fs::remove_file(path);
    })
}

fn publish_staging(
    staging: DropGuard<PathBuf, impl FnOnce(PathBuf)>,
    destination: &Path,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    if let Err(error) = rename(&staging, destination) {
        // Another publisher may have won the rename race (notably on Windows).
        // Return its file to the existing decode validation, but do not hide
        // the rename error when no regular file was published.
        if destination.is_file() {
            return Ok(());
        }
        return Err(error);
    }
    drop(DropGuard::dismiss(staging));
    Ok(())
}

fn tempfile_in(dir: &Path) -> io::Result<(PathBuf, File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    create_tempfile_in(dir, &COUNTER)
}

fn create_tempfile_in(dir: &Path, counter: &AtomicU64) -> io::Result<(PathBuf, File)> {
    // An interrupted writer can leave a file behind, and process IDs are
    // reused. Keep it intact and try a new name rather than failing a miss.
    for _ in 0..128 {
        let n = counter.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".tmp-{}-{n}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique cache staging file after 128 attempts",
    ))
}

#[cfg(test)]
mod tests {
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
}
