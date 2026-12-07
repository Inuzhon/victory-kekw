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
mod tests;
