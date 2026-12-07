use super::*;

pub(crate) type Context = *mut c_void;
pub(crate) type Create = unsafe extern "C" fn(context: *mut Context, desc: *mut Header, memory: *const c_void) -> u32;
pub(crate) type Destroy = unsafe extern "C" fn(context: *mut Context, memory: *const c_void) -> u32;
pub(crate) type Configure = unsafe extern "C" fn(context: *mut Context, desc: *const Header) -> u32;
pub(crate) type Dispatch = unsafe extern "C" fn(context: *mut Context, desc: *const Header) -> u32;
pub(crate) type Query = unsafe extern "C" fn(context: *mut Context, desc: *mut Header) -> u32;

/// The loader's exports.
pub(crate) struct Ffx {
    pub(crate) _framegen: Library,
    pub(crate) _loader: Library,
    pub(crate) create: Create,
    pub(crate) destroy: Destroy,
    pub(crate) configure: Configure,
    pub(crate) dispatch: Dispatch,
    pub(crate) query: Option<Query>,
}

pub(crate) static FFX: OnceLock<Ffx> = OnceLock::new();
/// Our swap chain is FidelityFX's frame interpolation swap chain.
pub(crate) static SWAP_CHAIN: AtomicBool = AtomicBool::new(false);
pub(crate) static ML_ACTIVE: AtomicBool = AtomicBool::new(false);
pub(crate) static GENERATED_DISPATCHES: AtomicU64 = AtomicU64::new(0);
/// Frame generation ran on the last present.
pub(crate) static ON: AtomicBool = AtomicBool::new(false);
/// The class of the previous title present. On Game -> Movie the context is
/// retired once, so a generated frame from the last game frame cannot be
/// shown over the still letterbox edges of the first movie frame.
pub(crate) static LAST_VIDEO: AtomicBool = AtomicBool::new(false);
// Since the last frame-rate line: presents with frame generation on, off,
// and prepare dispatches that failed.
pub(crate) static PRESENTS_ON: AtomicU64 = AtomicU64::new(0);
pub(crate) static PRESENTS_OFF: AtomicU64 = AtomicU64::new(0);
pub(crate) static FAILED: AtomicU64 = AtomicU64::new(0);
/// Presents with frame generation on given the colour without the interface.
pub(crate) static HUDLESS_GIVEN: AtomicU64 = AtomicU64::new(0);

/// What is kept from present to present: the contexts (boxed, for their
/// addresses are handed out: the frame generation one to the swap chain's
/// callback), the sizes the frame generation context was made for, and the
/// frame ids.
pub(crate) struct Live {
    pub(crate) swap_chain_context: Box<Context>,
    /// The swap chain (not a reference of ours: the presenter holds it).
    pub(crate) swap_chain: *mut c_void,
    /// The context and what it was made for: display and largest render size,
    /// back buffer format, flags, and the format of the colour without the
    /// interface (unknown: none was known).
    pub(crate) framegen: Option<(Box<Context>, [u32; 2], [u32; 2], DXGI_FORMAT, u32, DXGI_FORMAT)>,
    pub(crate) frame_id: u64,
    /// The frame generation context could not be made for these sizes.
    pub(crate) refused: Option<([u32; 2], [u32; 2])>,
    pub(crate) ml: Option<MlProviders>,
    pub(crate) missing_camera: camera::MissingCameraWarning,
    pub(crate) reset_history: bool,
    pub(crate) first_present_count: Option<u32>,
    pub(crate) generated_start: u64,
    pub(crate) prepare_start: u64,
    pub(crate) reported_presents: bool,
    /// The generation rectangle (`VICTORY_FG_RECT`; the whole back buffer by default).
    pub(crate) bars: super::super::fg_rect::Bars,
}

// SAFETY: FidelityFX contexts, used under the lock by one thread at a time.
unsafe impl Send for Live {}

pub(crate) static LIVE: Mutex<Option<Live>> = Mutex::new(None);

pub(crate) fn live() -> std::sync::MutexGuard<'static, Option<Live>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// `VICTORY_FSR_FRAMEGEN=1`.
pub(crate) fn asked_from_env() -> bool {
    std::env::var("VICTORY_FSR_FRAMEGEN").is_ok_and(|v| matches!(v.trim(), "1" | "4"))
}

pub(crate) fn ml_requested() -> bool {
    pub(crate) static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("VICTORY_FSR_FRAMEGEN").is_ok_and(|v| v.trim() == "4"))
}

pub(crate) fn loaded() -> bool {
    FFX.get().is_some()
}

pub(crate) fn ml_active() -> bool {
    ML_ACTIVE.load(Acquire)
}

/// `VICTORY_FIDELITYFX_DIR`, or a `fidelityfx` folder beside our exe.
pub(crate) fn dir_from_env() -> PathBuf {
    match std::env::var_os("VICTORY_FIDELITYFX_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|d| d.join("fidelityfx")))
            .unwrap_or_else(|| PathBuf::from("fidelityfx")),
    }
}

/// Loads AMD's DLLs from `dir` (signatures checked first); whether they are in.
pub(crate) fn init(dir: &Path) -> bool {
    match load(dir) {
        Ok(ffx) => {
            let _ = FFX.set(ffx);
            tracing::info!(folder = %dir.display(), ml = ml_requested(), "FidelityFX frame generation: signed SDK libraries loaded");
            true
        }
        Err(why) => {
            tracing::warn!(folder = %dir.display(), "FSR 3 frame generation: {why}; it stays off");
            false
        }
    }
}

pub(crate) fn load(dir: &Path) -> Result<Ffx, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let open = |name: &str| -> Result<Library, String> {
        let path = dir.join(name);
        if !path.is_file() {
            return Err(format!("{} is missing", path.display()));
        }
        super::super::verify_signature(&path)?;
        let file = super::super::wide(&path);
        // Its own folder and System32 only, never the current folder.
        // SAFETY: a NUL-terminated full path.
        let module = unsafe {
            LoadLibraryExW(file.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)
        };
        if module.is_null() {
            return Err(format!("{name} did not load ({})", std::io::Error::last_os_error()));
        }
        Ok(Library(module))
    };
    // The effect first, by its full path: the loader then finds it in.
    let framegen = open(FRAMEGEN)?;
    let loader = open(LOADER)?;
    let module = loader.0;
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{LOADER} has no {}", name.to_string_lossy()))
    };
    macro_rules! get {
        ($name:literal, $t:ty) => {
            // SAFETY: the export of that name has the header's signature.
            unsafe { std::mem::transmute::<*const c_void, $t>(find($name)?) }
        };
    }
    Ok(Ffx {
        create: get!(c"ffxCreateContext", Create),
        destroy: get!(c"ffxDestroyContext", Destroy),
        configure: get!(c"ffxConfigure", Configure),
        dispatch: get!(c"ffxDispatch", Dispatch),
        // SAFETY: the installed SDK's optional query export uses this ABI.
        query: find(c"ffxQuery").ok().map(|f| unsafe {
            std::mem::transmute::<*const c_void, Query>(f)
        }),
        _loader: loader,
        _framegen: framegen,
    })
}

pub(crate) fn provider(query: Query, device: &ID3D12Device, effect: u64, wanted: &[u8]) -> Option<u64> {
    let mut count = 0;
    let mut versions = Versions {
        header: Header::new(GET_VERSIONS),
        effect, device: device.as_raw(), count: &mut count,
        ids: std::ptr::null_mut(), names: std::ptr::null_mut(),
    };
    // SAFETY: a null context enumerates versions for the named device.
    if unsafe { query(std::ptr::null_mut(), &mut versions.header) } != OK || !(1..=64).contains(&count) {
        return None;
    }
    let mut ids = vec![0; count as usize];
    let mut names = vec![std::ptr::null(); count as usize];
    versions.ids = ids.as_mut_ptr();
    versions.names = names.as_mut_ptr();
    // SAFETY: both output arrays have the input capacity in 'count'.
    if unsafe { query(std::ptr::null_mut(), &mut versions.header) } != OK || count as usize > ids.len() {
        return None;
    }
    ids.into_iter().zip(names).take(count as usize).find_map(|(id, name)| {
        if id == 0 || name.is_null() {
            return None;
        }
        // SAFETY: the SDK returns static, nul-terminated version names.
        (unsafe { CStr::from_ptr(name) }.to_bytes() == wanted).then_some(id)
    })
}

pub(crate) fn active_provider(query: Query, context: &mut Context, id: u64, version: &[u8]) -> bool {
    let mut asked = ProviderVersion {
        header: Header::new(GET_PROVIDER_VERSION), id: 0, name: std::ptr::null(),
    };
    // SAFETY: a live context slot and a writable version descriptor.
    if unsafe { query(context, &mut asked.header) } != OK || asked.id != id || asked.name.is_null() {
        return false;
    }
    // SAFETY: the query returned a static, nul-terminated name.
    unsafe { CStr::from_ptr(asked.name) }.to_bytes() == version
}

/// Whether the title's upscalings are to be noted for us: the DLLs are in and
/// DLSS Frame Generation does not have the presents.
pub(crate) fn noting() -> bool {
    FFX.get().is_some() && !super::super::FG_READY.load(Acquire)
}

/// Whether the presents go through FidelityFX's swap chain (frame generation
/// can be switched while the title runs).
pub(crate) fn live_swap_chain() -> bool {
    SWAP_CHAIN.load(Acquire)
}

/// Frames shown for each one rendered: 2 while frame generation runs.
pub(crate) fn shown_per_frame() -> Option<u32> {
    (SWAP_CHAIN.load(Relaxed) && ON.load(Relaxed)).then_some(2)
}

/// Our swap chain, made by FidelityFX for `hwnd` on `queue` (the frame
/// interpolation swap chain); `None` to make it as before (FSR 3 frame
/// generation not asked or not loaded, DLSS Frame Generation has it, or it
/// failed: then logged).
pub(crate) fn swap_chain(
    factory: &IDXGIFactory2,
    device: &ID3D12Device,
    queue: &ID3D12CommandQueue,
    hwnd: HWND,
    desc: &DXGI_SWAP_CHAIN_DESC1,
) -> Option<IDXGISwapChain3> {
    let ffx = FFX.get()?;
    if super::super::FG_READY.load(Acquire) {
        tracing::info!("FSR 3 frame generation stays off: DLSS Frame Generation runs on this card");
        return None;
    }
    let ml = if ml_requested() {
        let selected = ffx.query.and_then(|query| {
            Some(MlProviders {
                generator: provider(query, device, CREATE_FRAMEGENERATION, b"4.0.2")?,
                swap_chain: provider(query, device, CREATE_SWAPCHAIN_FOR_HWND_DX12, b"4.0.0")?,
            })
        });
        let Some(selected) = selected else {
            tracing::warn!("FSR 4 frame generation: the adapter does not expose both the 4.0.2 generator and 4.0.0 swap chain; using ordinary presents");
            return None;
        };
        if desc.Format != DXGI_FORMAT_R8G8B8A8_UNORM {
            tracing::warn!(format = desc.Format.0, "FSR 4 frame generation: only the donor's SDR swap-chain format is supported; using ordinary presents");
            return None;
        }
        Some(selected)
    } else {
        None
    };
    if let Some(proxy) = super::super::fsr_present_factory(factory) {
        if let Some(chain) = make_swap_chain(ffx, &proxy, queue, hwnd, desc, ml) {
            tracing::info!("FSR 3 frame generation: the display swap chain was created through Streamline's DXGI factory");
            return Some(chain);
        }
        tracing::warn!("FSR 3 frame generation: Streamline's DXGI factory was refused; retrying with the native factory");
    }
    let chain = make_swap_chain(ffx, factory, queue, hwnd, desc, ml);
    if chain.is_none() {
        tracing::warn!("FSR 3 frame generation: FidelityFX did not make the swap chain; made as before, frame generation off");
    }
    chain
}
