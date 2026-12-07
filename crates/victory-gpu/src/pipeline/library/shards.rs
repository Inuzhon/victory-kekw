use super::*;

/// Whether this run's library was made from one an earlier run saved, which
/// the host took (same adapter and driver): the pipelines earlier runs made
/// load from it in milliseconds, those once slow to make too. False until
/// the library is open (at the first pipeline a worker makes); it does not
/// open it.
pub(crate) fn warm() -> bool {
    OPENED.load(Ordering::Relaxed) == 2
}

/// `VICTORY_LIBRARY_SHARDS=n` (2 to 16): loads spread over `n` host
/// libraries by name, so that they do not all wait in one library object's
/// own synchronisation. The first is the library; the others are made from
/// its bytes when the library is loaded, read only. A name missing from its
/// copy (stored since the start) is loaded from the library, and stores and
/// saves only go to the library, so every load returns the pipeline the
/// library holds. Off by default (one library, as before). Measured: 16
/// workers in library loads of 8 to 57 s each, on about one core.
pub(crate) fn shard_count() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_LIBRARY_SHARDS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|n| (2..=16).contains(n))
            .unwrap_or(1)
    })
}

pub(crate) struct Shard(pub(crate) ID3D12PipelineLibrary1);
// SAFETY: as for `Library`: a free-threaded D3D12 object.
unsafe impl Send for Shard {}
// SAFETY: as above.
unsafe impl Sync for Shard {}

pub(crate) static SHARDS: OnceLock<Vec<Shard>> = OnceLock::new();
pub(crate) static SHARD_LOADS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
pub(crate) static SHARD_MISSES: AtomicU64 = AtomicU64::new(0);

/// The copies of the library besides the first, made once from its bytes.
pub(crate) fn shards(library: &'static Library) -> &'static [Shard] {
    SHARDS.get_or_init(|| {
        let n = shard_count();
        let bytes = library._blob.bytes();
        if n < 2 || bytes.is_empty() {
            return Vec::new();
        }
        let Some(device) = crate::host::host().and_then(|h| h.device.cast::<ID3D12Device1>().ok()) else {
            return Vec::new();
        };
        let mut all = Vec::new();
        let began = std::time::Instant::now();
        for _ in 1..n {
            // The library's bytes live as long as it does: for the run.
            match make(&device, bytes) {
                Ok(copy) => all.push(Shard(copy)),
                Err(e) => {
                    tracing::warn!(error = %e, made = all.len() + 1, "a copy of the host pipeline library was refused: fewer shards");
                    break;
                }
            }
        }
        tracing::info!(
            shards = all.len() + 1,
            bytes = bytes.len(),
            ms = began.elapsed().as_millis() as u64,
            "host pipeline library shards made (VICTORY_LIBRARY_SHARDS)"
        );
        all
    })
}

/// Which of the `n` libraries loads `name` (a hash in hex; 0: the library).
pub(crate) fn shard_of(name: &str, n: usize) -> usize {
    name.get(..8).and_then(|h| u32::from_str_radix(h, 16).ok()).map_or(0, |h| h as usize % n)
}

/// Loads `name` from its shard, or from the library when the shard does not
/// have it.
pub(crate) fn load_sharded(
    library: &'static Library,
    name: PCWSTR,
    text: &str,
    load: impl Fn(&ID3D12PipelineLibrary1, PCWSTR) -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<ID3D12PipelineState> {
    let copies = shards(library);
    let at = shard_of(text, copies.len() + 1);
    let done = SHARD_LOADS[at].fetch_add(1, Ordering::Relaxed) + 1;
    if done.is_multiple_of(500) {
        let per: Vec<u64> = (0..=copies.len()).map(|i| SHARD_LOADS[i].load(Ordering::Relaxed)).collect();
        tracing::info!(?per, missed = SHARD_MISSES.load(Ordering::Relaxed), "host pipeline library shard loads");
    }
    if at == 0 {
        return load(&library.library, name);
    }
    load(&copies[at - 1].0, name).or_else(|_| {
        SHARD_MISSES.fetch_add(1, Ordering::Relaxed);
        load(&library.library, name)
    })
}

/// A pipeline's name in the library: the hash of what its host
/// description holds.
pub(crate) fn name(kind: &str, root: &[u8], code: &[&[u8]], state: &str) -> String {
    let mut h = blake3::Hasher::new();
    for part in [kind.as_bytes(), root].into_iter().chain(code.iter().copied()).chain([state.as_bytes()]) {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    // The static samplers' places, where the pipeline may be kept with them
    // (nothing is added for the others: their names are as they were).
    PLACES.with(|p| {
        let p = p.borrow();
        if !p.is_empty() {
            h.update(&(p.len() as u64).to_le_bytes());
            h.update(p.as_bytes());
        }
    });
    h.finalize().to_hex()[..32].to_owned()
}

/// `VICTORY_LIBRARY_LOADS=never`: nothing is loaded from the library, every
/// pipeline is made and stored, for telling the driver's loads apart from
/// its compiles when a run stalls in them. Unset: loads as before.
pub(crate) fn never_load() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_LIBRARY_LOADS").is_ok_and(|v| v.trim() == "never"))
}

thread_local! {
    /// While [`name_only`] runs on this thread: the first name [`pipeline`]
    /// was asked for (inside `Some`), and nothing is loaded or made.
    pub(crate) static NAME_ONLY: std::cell::RefCell<Option<Option<String>>> = const { std::cell::RefCell::new(None) };
}

/// Puts this thread back to making pipelines, even when `f` panics.
pub(crate) struct NameOnly;

impl Drop for NameOnly {
    fn drop(&mut self) {
        NAME_ONLY.with(|n| *n.borrow_mut() = None);
    }
}

/// Runs `f` with [`pipeline`] loading and making nothing on this thread:
/// the name of the first pipeline `f` asked for, which is what its host
/// description holds. `victory warm` marks what it made by this name, so a
/// change of the translator's settings makes again only the pipelines whose
/// code or root signature it changed.
pub(crate) fn name_only(f: impl FnOnce()) -> Option<String> {
    NAME_ONLY.with(|n| *n.borrow_mut() = Some(None));
    let _back = NameOnly;
    f();
    NAME_ONLY.with(|n| n.borrow_mut().take().flatten())
}

/// Whether this thread is inside [`name_only`]: a pipeline that did not come
/// is not refused, retried or reported.
pub(crate) fn naming_only() -> bool {
    NAME_ONLY.with(|n| n.borrow().is_some())
}
