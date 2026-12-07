use super::*;

/// Deduplicated set of live pipelines keyed by library name.
///
/// Keeping at most one entry per unique name bounds memory and COM reference
/// counts to the number of unique pipelines used in the run, avoids duplicate
/// work during [`compact`], and makes [`compacts`] count unique pipelines
/// rather than repeated loads of the same ones.
pub(crate) struct LivePipelines<T> {
    pub(crate) by_name: std::collections::BTreeMap<HSTRING, T>,
    pub(crate) again: usize,
}

impl<T> LivePipelines<T> {
    pub(crate) const fn new() -> Self {
        Self { by_name: std::collections::BTreeMap::new(), again: 0 }
    }

    /// Records `make()` under `name` if `name` has not been recorded yet.
    /// Returns `true` when inserted and `false` when `name` was already seen.
    pub(crate) fn record(&mut self, name: &HSTRING, make: impl FnOnce() -> T) -> bool {
        if self.by_name.contains_key(name) {
            self.again += 1;
            return false;
        }
        self.by_name.insert(name.clone(), make());
        true
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_name.len()
    }

    #[cfg(test)]
    pub(crate) fn again(&self) -> usize {
        self.again
    }

    pub(crate) fn take(&mut self) -> (Vec<(HSTRING, T)>, usize) {
        let entries = std::mem::take(&mut self.by_name).into_iter().collect();
        let again = std::mem::take(&mut self.again);
        (entries, again)
    }
}

/// The pipelines this run loaded from the library or stored in it, by
/// name ([`compact`] keeps those).
pub(crate) static LIVE: Mutex<LivePipelines<Later>> = Mutex::new(LivePipelines::new());
/// The library was rebuilt at the end of the run ([`compact`]).
pub(crate) static COMPACTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn note_live(name: &HSTRING, pso: &ID3D12PipelineState) {
    if keep_bytes() != 0 {
        LIVE.lock().unwrap_or_else(|e| e.into_inner()).record(name, || Later(pso.clone()));
    }
}

/// The library is rebuilt at the end of a title's run once it is larger
/// than this (`VICTORY_LIBRARY_KEEP_MB`, 1024; 0: never, it grows as
/// before). The host's library has no way to take a pipeline out, and
/// every change of a translation stores its pipelines under new names
/// beside the old ones: the library of an RTX run of 2026-11-28 held
/// 80,703 pipelines in 4.78 GB, of which the run loaded 986.
pub(crate) fn keep_bytes() -> u64 {
    static BYTES: OnceLock<u64> = OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("VICTORY_LIBRARY_KEEP_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(1024) << 20
    })
}

/// A run that used fewer pipelines than this (one that ended at the menu)
/// leaves the library as it is: rebuilt from those, it would lose the
/// world's. That RTX run used about 2,700.
pub(crate) const COMPACT_LEAST: usize = 1000;

/// Whether a library of `bytes`, at the end of a run that used `used`
/// pipelines, is rebuilt from those alone.
pub(crate) fn compacts(bytes: u64, used: usize, keep: u64) -> bool {
    keep != 0 && bytes > keep && used >= COMPACT_LEAST
}

/// What [`rebuild`] put in the new library: pipelines kept, names that
/// came again (a pipeline the title made twice is loaded twice), and
/// pipelines the new library refused.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Rebuilt {
    pub(crate) kept: usize,
    pub(crate) again: usize,
    pub(crate) refused: usize,
}

/// A new library holding `live` alone (each name once), and what it holds.
pub(crate) fn rebuild(
    device: &ID3D12Device1,
    live: &[(HSTRING, Later)],
) -> windows::core::Result<(ID3D12PipelineLibrary1, Rebuilt)> {
    // SAFETY: an empty library reads no bytes.
    let fresh: ID3D12PipelineLibrary1 = unsafe { device.CreatePipelineLibrary::<ID3D12PipelineLibrary>(&[])?.cast()? };
    let mut seen = HashSet::new();
    let mut rebuilt = Rebuilt::default();
    for (name, Later(pso)) in live {
        if !seen.insert(name.to_string()) {
            rebuilt.again += 1;
            continue;
        }
        // SAFETY: a live pipeline; a name stored twice is refused.
        if unsafe { fresh.StorePipeline(PCWSTR(name.as_ptr()), pso) }.is_ok() {
            rebuilt.kept += 1;
        } else {
            rebuilt.refused += 1;
        }
    }
    Ok((fresh, rebuilt))
}

/// Outcome of trying to write a rebuilt library under a directory's [`writer`]
/// lock.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CompactWrite<T> {
    /// Rebuilt library written and installed under the lock.
    Written(T),
    /// Another run held [`LOCK_FILE`] past the wait window; nothing was written.
    Locked,
}

/// Ensures `target` exists, acquires [`writer`] for up to `wait`, populates
/// `host-pipelines.tmp` via `write_tmp`, and installs it with
/// [`replace_library`] while holding the lock. Marks `compacted` true only
/// when the replacement succeeds.
pub(crate) fn compact_to_dir<T>(
    target: &std::path::Path,
    wait: std::time::Duration,
    compacted: &AtomicBool,
    write_tmp: impl FnOnce(&std::path::Path) -> std::io::Result<T>,
) -> std::io::Result<CompactWrite<T>> {
    std::fs::create_dir_all(target)?;
    let Some(_lock) = writer(target, wait) else {
        return Ok(CompactWrite::Locked);
    };
    let tmp = target.join(LIBRARY_FILE).with_extension("tmp");
    let value = match write_tmp(&tmp) {
        Ok(value) => value,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    if let Err(e) = replace_library(target, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    compacted.store(true, Ordering::Relaxed);
    Ok(CompactWrite::Written(value))
}

/// At the end of a title's run: a library grown past [`keep_bytes`] is
/// written anew with the pipelines this run used alone, in place of the
/// whole. The early list still names the title's other pipelines, so the
/// next run starts them at their creation, as before; those no longer in
/// the library are compiled then, which the driver's own cache on disk
/// makes quick where it holds them (`victory warm` fills it).
pub(crate) fn compact() {
    let (Some(library), Some(host)) = (library(), crate::host::host()) else {
        return;
    };
    let Some(dir) = library.cache.as_deref() else { return };
    let Ok(device) = host.device.cast::<ID3D12Device1>() else { return };
    let (live, skipped_again) = LIVE.lock().unwrap_or_else(|e| e.into_inner()).take();
    let _all = one_call();
    let _alone = library.saving.write().unwrap_or_else(|e| e.into_inner());
    // SAFETY: a plain query.
    let before = unsafe { library.library.GetSerializedSize() } as u64;
    if !compacts(before, live.len(), keep_bytes()) {
        if keep_bytes() != 0 && before > keep_bytes() {
            tracing::info!(
                bytes = before,
                used = live.len(),
                "host pipeline library not rebuilt: this run used too few pipelines"
            );
        }
        return;
    }
    let wait = std::time::Duration::from_secs(30);
    let written = compact_to_dir(dir, wait, &COMPACTED, |tmp| {
        let _call = call("rebuild", "the whole library");
        let (fresh, rebuilt) = rebuild(&device, &live).map_err(|e| std::io::Error::other(e.to_string()))?;
        // SAFETY: a plain query.
        let size = unsafe { fresh.GetSerializedSize() };
        serialise(&fresh, tmp, size)?;
        Ok((rebuilt, size))
    });
    match written {
        Ok(CompactWrite::Written((Rebuilt { kept, again, refused }, size))) => {
            library.added.store(0, Ordering::Relaxed);
            SAVED.store(size as u64, Ordering::Relaxed);
            if !dir.join(NEXT_FILE).exists() && library.mapped_scoped {
                REPLACED[1].store(crate::host::now_ms(), Ordering::Relaxed);
                REPLACED[0].fetch_add(1, Ordering::Relaxed);
            }
            tracing::info!(
                before,
                after = size,
                kept,
                again = again + skipped_again,
                refused,
                "host pipeline library rebuilt with the pipelines this run used (VICTORY_LIBRARY_KEEP_MB=0: never)"
            );
        }
        Ok(CompactWrite::Locked) => {
            tracing::warn!("host pipeline library not rebuilt: another run is saving it");
        }
        Err(e) => tracing::warn!(error = %e, "host pipeline library not rebuilt; saved whole"),
    }
}

/// At the end of a title's run: [`compact`], then [`save`] what is left.
/// (Not for the tools that fill the library, `victory preload`: their few
/// pipelines would take the place of the whole.)
pub(crate) fn finish() {
    compact();
    save(true);
}

/// How long a save waits after the last one while a run goes on, for a
/// library of `bytes`: 20 s up to 256 MB, and as much longer as it is
/// larger (6 min at 4.78 GB), so that saves write at most about 13 MB a
/// second on average. A save writes the whole library again, however few
/// pipelines were added: at 4.78 GB (an RTX run of 2026-11-28) that was
/// 4.78 GB of the file cache dirtied every 20 s while new pipelines came
/// in, beside the title's own streaming. The save at the end of a run is
/// not held back. `VICTORY_LIBRARY_SAVE_S=<seconds>`: that long whatever the size
/// (20: as before).
pub(crate) fn save_every(bytes: u64) -> std::time::Duration {
    static ASKED: OnceLock<Option<u64>> = OnceLock::new();
    let asked = *ASKED.get_or_init(|| std::env::var("VICTORY_LIBRARY_SAVE_S").ok().and_then(|v| v.trim().parse().ok()));
    save_every_for(bytes, asked)
}

pub(crate) fn save_every_for(bytes: u64, asked: Option<u64>) -> std::time::Duration {
    const BASE_S: u64 = 20;
    const BASE_BYTES: u64 = 256 << 20;
    std::time::Duration::from_secs(asked.unwrap_or_else(|| (BASE_S * bytes / BASE_BYTES).max(BASE_S)))
}

/// Writes the library's `size` serialised bytes to the file `tmp`: through
/// a mapping of that file, so that the bytes are the file's pages and not
/// 1.3 GB more of the process's own memory for the seconds a save takes;
/// through a buffer where the file cannot be mapped (and with
/// `VICTORY_LIBRARY_MAP=0`).
pub(crate) fn serialise(library: &ID3D12PipelineLibrary1, tmp: &std::path::Path, size: usize) -> std::io::Result<()> {
    let failed = |e: windows::core::Error| std::io::Error::other(e.to_string());
    if mapped()
        && let Some(mut file) = Mapped::create(tmp, size)
    {
        // SAFETY: a buffer of the size the library asks for.
        return unsafe { library.Serialize(file.bytes_mut()) }.map_err(failed);
    }
    // The library is about 1.7 GB on NVIDIA (each pipeline's machine code):
    // an allocation of that size that cannot fail aborted the whole process
    // ("memory allocation of 2650101862 bytes failed", RTX 4050 Laptop).
    // Refused, the save waits for a later one and the pipelines stay added.
    let mut bytes = zeroed(size).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
    // SAFETY: a buffer of the size the library asks for.
    unsafe { library.Serialize(&mut bytes) }.map_err(failed)?;
    std::fs::write(tmp, &bytes)
}

/// `n` zero bytes, or `None` when the host has no memory for them.
pub(crate) fn zeroed(n: usize) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.resize(n, 0);
    Some(v)
}

/// Renames the written library `tmp` over the library's file in `dir`. This
/// run may have that file mapped: Windows 11 replaces a mapped file, and
/// the mapping goes on reading the old one for as long as a handle on it
/// is open ([`holds`]; with none, only the pages in memory at that moment
/// stay: the rest read as zeros). Where a system refuses, the new library
/// is left beside it as [`NEXT_FILE`] for the next start.
pub(crate) fn replace_library(dir: &Path, tmp: &Path) -> std::io::Result<bool> {
    let next = dir.join(NEXT_FILE);
    // An existing pending save would take precedence over the primary file.
    if !next.try_exists()? && std::fs::rename(tmp, dir.join(LIBRARY_FILE)).is_ok() {
        return Ok(true);
    }
    std::fs::rename(tmp, next).map(|()| false)
}

/// Writes `bytes` to a temporary file beside `path`, then renames it over
/// `path`: a reader never sees a part. Serialised so concurrent worker and
/// shutdown saves do not race on the same staging file or target rename.
pub(crate) fn write_atomically(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::AtomicU64;
    static WRITING: Mutex<()> = Mutex::new(());
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let _guard = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp-{}-{n}", std::process::id()));
    let tmp = path.with_file_name(name);
    let res = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// How long each title pipeline that took long to make took, in ms (beside
/// the early list; a key may be there more than once).
pub(crate) const SLOW_FILE: &str = "slow-pipelines.txt";
/// A pipeline that takes this long is one ([`slow`]).
pub(crate) const SLOW_MS: u64 = 1000;
pub(crate) static SLOW: Mutex<Option<std::collections::HashMap<String, u64>>> = Mutex::new(None);

pub(crate) fn slow_ones() -> std::sync::MutexGuard<'static, Option<std::collections::HashMap<String, u64>>> {
    let mut slow = SLOW.lock().unwrap_or_else(|e| e.into_inner());
    if slow.is_none() {
        let listed = DIR.get().and_then(|d| std::fs::read_to_string(d.join(SLOW_FILE)).ok()).unwrap_or_default();
        *slow = Some(
            listed
                .lines()
                .filter_map(|l| l.split_once(' '))
                .filter_map(|(key, ms)| Some((key.to_owned(), ms.parse().ok()?)))
                .collect(),
        );
    }
    slow
}

/// Whether making the title pipeline with `key` took [`SLOW_MS`] in this or
/// an earlier run.
pub(crate) fn slow(key: &str) -> bool {
    slow_ones().as_ref().is_some_and(|s| s.contains_key(key))
}

/// The longest making the title pipeline with `key` took, in ms (0 if it is
/// not a slow one).
pub(crate) fn slow_ms(key: &str) -> u64 {
    slow_ones().as_ref().and_then(|s| s.get(key).copied()).unwrap_or(0)
}

/// The title pipeline with `key` took `ms` to make. One listed as slow that
/// came quickly this time (loaded from the library, or found by the driver's
/// cache) leaves the list: listed, it would wait behind the quarter of the
/// workers that slow ones may have (`make::slow_limit`) at every start. With
/// the pipelines of static samplers in the library, 651 listed ones (median
/// 2.2 s when made) loaded two at a time kept the world's first minute at
/// 12-20 fps; taken in the title's order, the queue was empty 17 s after the
/// world's first frame (RTX 3060).
pub(crate) fn note_time(key: &str, ms: u64) {
    if ms < SLOW_MS {
        if slow_ones().as_mut().and_then(|s| s.remove(key)).is_some() {
            USED_CHANGED.store(true, Ordering::Relaxed);
        }
        return;
    }
    let mut slow = slow_ones();
    let known = slow.get_or_insert_default().entry(key.to_owned()).or_insert(0);
    if ms > *known {
        *known = ms;
        // With the next save of the early list.
        USED_CHANGED.store(true, Ordering::Relaxed);
    }
}

/// Title pipeline keys requested by draws or dispatches (this run and the last).
pub(crate) static USED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
pub(crate) static USED_CHANGED: AtomicBool = AtomicBool::new(false);

pub(crate) fn used() -> std::sync::MutexGuard<'static, Option<HashSet<String>>> {
    let mut used = USED.lock().unwrap_or_else(|e| e.into_inner());
    if used.is_none() {
        let listed = DIR
            .get()
            .and_then(|d| std::fs::read_to_string(d.join(EARLY_FILE)).ok())
            .unwrap_or_default();
        let set: HashSet<String> = listed.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
        tracing::info!(pipelines = set.len(), "title pipelines to start early");
        *used = Some(set);
    }
    used
}

/// Whether the title pipeline with `key` was requested in this or an earlier run.
///
/// `VICTORY_EARLY_ALL=1`: every title pipeline is started at creation,
/// requested before or not, so that the driver's own cache holds it for
/// later runs.
pub(crate) fn wanted_early(key: &str) -> bool {
    static ALL: OnceLock<bool> = OnceLock::new();
    if *ALL.get_or_init(|| std::env::var_os("VICTORY_EARLY_ALL").is_some_and(|v| v == "1")) {
        return true;
    }
    used().as_ref().is_some_and(|s| s.contains(key))
}

/// The keys of the early list: the pipelines earlier runs drew with.
pub(crate) fn early_keys() -> HashSet<String> {
    used().clone().unwrap_or_default()
}

/// A draw or dispatch requested the title pipeline with `key`.
pub(crate) fn note_used(key: &str) {
    let mut used = used();
    let set = used.get_or_insert_with(HashSet::new);
    if set.len() < EARLY_MAX && set.insert(key.to_owned()) {
        USED_CHANGED.store(true, Ordering::Relaxed);
    }
}
