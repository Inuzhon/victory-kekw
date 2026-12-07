use super::*;

pub(crate) struct Library {
    pub(crate) library: ID3D12PipelineLibrary1,
    /// The blob the library was made from: it must outlive the library.
    pub(crate) _blob: Blob,
    /// The directory consulted when opening the library. An unidentified
    /// adapter or an unreadable scoped cache leaves this unset.
    pub(crate) cache: Option<PathBuf>,
    /// Only a mapped scoped file can be replaced by this run's saves.
    pub(crate) mapped_scoped: bool,
    /// Pipelines stored since the last save.
    pub(crate) added: AtomicU64,
    /// Stores share it and a save takes it alone: the size the library
    /// asks for must still be its size when it is written out.
    pub(crate) saving: RwLock<()>,
    /// Made from a saved library the host took ([`warm`]).
    pub(crate) warm: bool,
}

// SAFETY: D3D12 objects are free-threaded, and the library synchronises
// its own calls (see the module's notes); what it does not, two loads of
// one name, is serialised by `same_name`.
unsafe impl Send for Library {}
// SAFETY: as above; the other fields are an atomic and a lock.
unsafe impl Sync for Library {}

/// Held by a load of the pipeline named `name`: loads of the same name
/// wait for each other (the host's one exception to the library's thread
/// safety: such a load may change that pipeline's entry). Names share 64
/// locks, so two different names seldom wait.
pub(crate) fn same_name(name: &str) -> MutexGuard<'static, ()> {
    static LOADING: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];
    let at = name.bytes().fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(usize::from(b)));
    LOADING[at % LOADING.len()].lock().unwrap_or_else(|e| e.into_inner())
}

/// Set while a save serialises the library.
pub(crate) static SAVING: AtomicBool = AtomicBool::new(false);

/// `VICTORY_LIBRARY_LOADS=N`: at most N loads in the driver at once (with
/// many workers loading from one library, single loads blocked for
/// seconds). Unset, 0 or not a number: no limit.
pub(crate) fn load_turn() -> Option<LoadTurn> {
    static MOST: OnceLock<usize> = OnceLock::new();
    let most = *MOST.get_or_init(|| {
        std::env::var("VICTORY_LIBRARY_LOADS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
    });
    if most == 0 {
        return None;
    }
    let mut loading = LOADING.lock().unwrap_or_else(|e| e.into_inner());
    while *loading >= most {
        loading = LOAD_DONE.wait(loading).unwrap_or_else(|e| e.into_inner());
    }
    *loading += 1;
    Some(LoadTurn)
}

pub(crate) static LOADING: Mutex<usize> = Mutex::new(0);
pub(crate) static LOAD_DONE: Condvar = Condvar::new();

pub(crate) struct LoadTurn;

impl Drop for LoadTurn {
    fn drop(&mut self) {
        *LOADING.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        LOAD_DONE.notify_one();
    }
}

/// `VICTORY_LIBRARY_LOAD_HOLD=1`: a load waits while a save serialises,
/// instead of going into the driver beside it (most slow loads we logged
/// overlapped a save).
pub(crate) fn hold_for_save() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIBRARY_LOAD_HOLD").is_some_and(|v| v == "1"))
}

/// `VICTORY_LIBRARY_SAVE_QUIET=ms`: a save on the clock waits until no
/// load has run for that long; the save at exit does not.
pub(crate) fn save_quiet_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| std::env::var("VICTORY_LIBRARY_SAVE_QUIET").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// With `VICTORY_LIBRARY_LOCK=1`: held by every library call, as before.
pub(crate) fn one_call() -> Option<MutexGuard<'static, ()>> {
    static ON: OnceLock<bool> = OnceLock::new();
    static CALLING: Mutex<()> = Mutex::new(());
    ON.get_or_init(|| std::env::var_os("VICTORY_LIBRARY_LOCK").is_some_and(|v| v == "1"))
        .then(|| CALLING.lock().unwrap_or_else(|e| e.into_inner()))
}

pub(crate) const LIBRARY_FILE: &str = "host-pipelines.bin";
/// A saved library that could not replace [`LIBRARY_FILE`] while this run
/// had it mapped (a system that refuses to replace a mapped file): the next
/// start renames it over the library first ([`read_scoped`]).
pub(crate) const NEXT_FILE: &str = "host-pipelines.next";
/// Held locked by the run writing the library ([`writer`]).
pub(crate) const LOCK_FILE: &str = "host-pipelines.lock";
pub(crate) const EARLY_FILE: &str = "early-pipelines.txt";
/// Title pipelines listed for an early start, at most.
pub(crate) const EARLY_MAX: usize = 100_000;

pub(crate) fn device_adapter(device: &ID3D12Device) -> Option<DXGI_ADAPTER_DESC1> {
    // SAFETY: the queries use the live D3D12 device and DXGI adapters.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
        let luid = device.GetAdapterLuid();
        let adapter: IDXGIAdapter1 = factory.EnumAdapterByLuid(luid)
            .or_else(|_| factory.EnumWarpAdapter()).ok()?;
        let desc = adapter.GetDesc1().ok()?;
        (desc.AdapterLuid.HighPart == luid.HighPart && desc.AdapterLuid.LowPart == luid.LowPart).then_some(desc)
    }
}

pub(crate) fn adapter_dir(root: &Path, adapter: &DXGI_ADAPTER_DESC1) -> PathBuf {
    // A LUID identifies the device for a DXGI query, and can change after reboot.
    let kind = if adapter.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 { "software" } else { "hardware" };
    root.join("adapters").join(format!(
        "{kind}-{:04x}-{:04x}-{:08x}-{:02x}",
        adapter.VendorId, adapter.DeviceId, adapter.SubSysId, adapter.Revision,
    ))
}

pub(crate) fn read_scoped(dir: &Path) -> std::io::Result<Option<Blob>> {
    let path = dir.join(LIBRARY_FILE);
    let next = dir.join(NEXT_FILE);
    if next.try_exists()? {
        let Some(_writer) = writer(dir, std::time::Duration::ZERO) else {
            return match Blob::read(&next)? {
                Some(blob) => Ok(Some(blob)),
                None => Blob::read(&path),
            };
        };
        if next.try_exists()? {
            std::fs::rename(&next, &path)?;
        }
    }
    Blob::read(&path)
}

pub(crate) fn load_cache(root: &Path, scoped: Option<PathBuf>) -> (Blob, Option<PathBuf>, bool) {
    if let Some(dir) = &scoped {
        match read_scoped(dir) {
            Ok(Some(blob)) => return (blob, scoped, true),
            Ok(None) => {}
            Err(error) => {
                // Leave this adapter's cache intact even if it becomes readable later.
                tracing::warn!(%error, path = %dir.display(), "host pipeline cache could not be read");
                let blob = Blob::read(&dir.join(LIBRARY_FILE)).ok().flatten().unwrap_or(Blob::None);
                return (blob, None, false);
            }
        }
    }
    // The old cache may hold a pending save. Read it without promoting it:
    // an older executable or another adapter may still use these files.
    let legacy = Blob::read(&root.join(NEXT_FILE))
        .and_then(|blob| match blob {
            Some(_) => Ok(blob),
            None => Blob::read(&root.join(LIBRARY_FILE)),
        });
    match legacy {
        Ok(blob) => (blob.unwrap_or(Blob::None), scoped, false),
        Err(error) => {
            tracing::warn!(%error, "legacy host pipeline cache could not be read");
            (Blob::None, scoped, false)
        }
    }
}

pub(crate) fn library() -> Option<&'static Library> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            let device = &crate::host::host()?.device;
            let pipeline_device = device.cast::<ID3D12Device1>().ok()?;
            let (blob, cache, loaded_scoped) = library_dir().as_deref().map_or((Blob::None, None, false), |root| {
                let scoped = device_adapter(device).map(|adapter| adapter_dir(root, &adapter));
                if scoped.is_none() {
                    tracing::warn!("host adapter could not be identified; pipeline library writes are disabled");
                }
                load_cache(root, scoped)
            });
            let library = open(&pipeline_device, blob).map(|mut library| {
                library.cache = cache;
                if library.warm {
                    LOADED_AT.store(crate::host::now_ms(), Ordering::Relaxed);
                }
                if let Blob::Mapped(file) = &library._blob {
                    library.mapped_scoped = loaded_scoped;
                    VIEW[1].store(file.len, Ordering::Relaxed);
                    VIEW[0].store(file.at.Value as usize, Ordering::Relaxed);
                }
                library
            });
            if library.is_none() {
                tracing::warn!("no host pipeline library: pipelines are not kept");
            }
            OPENED.store(if library.as_ref().is_some_and(|l| l.warm) { 2 } else { 1 }, Ordering::Relaxed);
            library
        })
        .as_ref()
}

/// vkd3d-proton refuses a zero-length blob whose pointer is not null; a Rust
/// empty slice's pointer never is.
pub(crate) fn null_when_empty(bytes: &[u8]) -> *const std::ffi::c_void {
    if bytes.is_empty() {
        return std::ptr::null();
    }
    bytes.as_ptr().cast()
}

/// A host library of `bytes`, which must outlive it.
pub(crate) fn make(device: &ID3D12Device1, bytes: &[u8]) -> windows::core::Result<ID3D12PipelineLibrary1> {
    let pointer = null_when_empty(bytes);
    let mut library: Option<ID3D12PipelineLibrary> = None;
    // SAFETY: the caller keeps the bytes beside the library.
    unsafe {
        (Interface::vtable(device).CreatePipelineLibrary)(
            Interface::as_raw(device),
            pointer,
            bytes.len(),
            &ID3D12PipelineLibrary::IID,
            (&raw mut library).cast(),
        )
        .ok()?;
    }
    library.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))?.cast()
}

/// The library in `blob`, or an empty one if the host rejects the blob (an
/// adapter or driver change, damage).
pub(crate) fn open(device: &ID3D12Device1, blob: Blob) -> Option<Library> {
    if !blob.bytes().is_empty() {
        match make(device, blob.bytes()) {
            Ok(library) => {
                let bytes = blob.bytes().len();
                BLOB.store(bytes as u64, Ordering::Relaxed);
                tracing::info!(bytes, mapped = matches!(blob, Blob::Mapped(_)), "host pipeline library loaded");
                return Some(Library {
                    library,
                    _blob: blob,
                    cache: None,
                    mapped_scoped: false,
                    added: AtomicU64::new(0),
                    saving: RwLock::new(()),
                    warm: true,
                });
            }
            Err(e) => tracing::info!(error = %e, "host pipeline library rejected; starting an empty one"),
        }
    } else {
        tracing::info!("no host pipeline library yet; starting an empty one");
    }
    // The rejected bytes are let go (a mapped file is unmapped) before the
    // empty library is made: nothing reads them any more.
    drop(blob);
    let library = make(device, &[]).ok()?;
    Some(Library {
        library,
        _blob: Blob::None,
        cache: None,
        mapped_scoped: false,
        added: AtomicU64::new(0),
        saving: RwLock::new(()),
        warm: false,
    })
}

/// This run's library: not open yet (0), new or refused (1), made from one
/// an earlier run saved that the host took (2: [`warm`]).
pub(crate) static OPENED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
