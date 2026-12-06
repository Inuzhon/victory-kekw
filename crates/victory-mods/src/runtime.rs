use crate::{Catalog, Kind, Layout, input};
use anyhow::{Context, Result, bail, ensure};
use libloading::Library;
use palmhook_host::{CompanionSource, HostInfo, Mode};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use victory_mcp::GameTick;

const HOST: HostInfo = HostInfo {
    name: "VIctory-NVIDIA",
    version: env!("CARGO_PKG_VERSION"),
    env_prefix: "VICTORY_",
    capabilities: palmhook_host::abi::CAP_OVERLAY
        | palmhook_host::abi::CAP_DISPLAY_SIZE
        | palmhook_host::abi::CAP_INPUT_CAPTURE,
};

static ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

type ReadInput = unsafe extern "C" fn(*mut input::VictoryInputV1) -> i32;
type BindInput = unsafe extern "C" fn(Option<ReadInput>) -> i32;

/// Reads of the live player, made at most ten times per second on the script
/// tick. The observer must return promptly and must not call game natives.
pub type PoseObserver = fn(position: [f32; 3], heading_degrees: f32, game_time_ms: u32);

/// Keep our binding reference through the final companion callback.
pub struct Session {
    _lua: Option<Library>,
}

fn bind_lua(catalog: &Catalog) -> Result<Library> {
    let path = &catalog.layout.runtime;
    let disabled: Vec<_> = catalog.disabled_lua_packages().collect();
    let disabled = serde_json::to_string(&disabled)?;
    // On Windows set_var is thread-safe. Both Rust modules read the same OS
    // environment; configure the companion before its ABI initializer runs.
    unsafe {
        std::env::set_var("VICTORY_MODS_DISABLED_LUA", disabled);
        std::env::set_var("PALMHOOK_LUA_DIR", &catalog.layout.lua);
        if let Some(dir) = &catalog.layout.extra_lua {
            std::env::set_var("VICTORY_MODS_EXTRA_LUA_DIR", dir);
        }
        if std::env::var_os("PALMHOOK_LUA_LOG").is_none() {
            std::fs::create_dir_all(&catalog.layout.root)?;
            std::env::set_var("PALMHOOK_LUA_LOG", catalog.layout.root.join("lua.log"));
        }
    }
    // SAFETY: this is our fixed companion beside the executable and the export's
    // V1 signature is shared with tools/victory-mods-lua. No callbacks run yet.
    unsafe {
        let library = Library::new(path)
            .with_context(|| format!("loading {}; run cargo xtask mods", path.display()))?;
        let bind = library
            .get::<BindInput>(b"victory_lua_bind_input_v1\0")
            .context("Lua DLL lacks the VIctory V1 input provider")?;
        ensure!(
            bind(Some(input::read_input)) == 1,
            "Lua DLL refused the VIctory input provider"
        );
        Ok(library)
    }
}

impl Session {
    /// Activate the selected Palmhook packages against a prepared title.
    ///
    /// # Safety
    /// The caller holds the mapped, fully bound title image through the life
    /// of the session. No title code may have run before this call.
    pub unsafe fn start(base: usize, size: usize, build: &str) -> Result<Option<Self>> {
        // SAFETY: forwarded contract.
        unsafe { Self::start_with_mcp(base, size, build, None) }
    }

    /// Activate the configured packages and the optional built-in MCP companion.
    ///
    /// # Safety
    /// As [Self::start].
    pub unsafe fn start_with_mcp(
        base: usize, size: usize, build: &str, mcp: Option<Arc<GameTick>>,
    ) -> Result<Option<Self>> {
        // SAFETY: forwarded contract.
        unsafe { Self::start_with_pose_observer(base, size, build, mcp, None) }
    }

    /// Activate the configured packages and optional game tick clients.
    ///
    /// # Safety
    /// As [Self::start].
    pub unsafe fn start_with_pose_observer(
        base: usize, size: usize, build: &str, mcp: Option<Arc<GameTick>>,
        observer: Option<PoseObserver>,
    ) -> Result<Option<Self>> {
        let setting = HOST
            .var_os("SCRIPT_HOOK")
            .map(|(_, v)| v.to_string_lossy().to_string());
        let mode = match setting.as_deref() {
            Some("0") => return Ok(None),
            Some("observe") => Mode::Observe,
            Some("tick") | None => Mode::Tick,
            Some(value) => bail!("unknown SCRIPT_HOOK mode {value}"),
        };
        let catalog = Catalog::discover(Layout::current()?)?;
        let enabled = || catalog.packages.iter().filter(|pkg| pkg.enabled && pkg.kind != Kind::Model);
        if mode == Mode::Tick && mcp.is_none() && observer.is_none() && enabled().next().is_none() {
            ensure!(
                setting.is_none(),
                "tick requested with no enabled companions or Lua packages"
            );
            return Ok(None);
        }
        let sites = palmhook_host::sites::for_build(build)
            .context("this game build is not supported by Palmhook")?;
        let mut sources = Vec::new();
        let mut lua_library = None;
        if mode == Mode::Tick {
            if enabled().any(|pkg| pkg.kind == Kind::Lua) {
                match bind_lua(&catalog) {
                    Ok(library) => {
                        lua_library = Some(library);
                        sources.push(CompanionSource::Dll(catalog.layout.runtime.clone()));
                    }
                    Err(error) if mcp.is_some() || observer.is_some() || enabled().any(|pkg| pkg.kind == Kind::Native) => {
                        eprintln!("VIctory Lua: {error:#}")
                    }
                    Err(error) => return Err(error),
                }
            }
            sources.extend(
                enabled()
                    .filter(|p| p.kind == Kind::Native)
                    .map(|p| CompanionSource::Dll(p.path.clone())),
            );
        }
        let player_mods = !sources.is_empty();
        let mcp = mcp.filter(|_| mode == Mode::Tick);
        if mode == Mode::Tick && (mcp.is_some() || observer.is_some()) {
            sources.push(crate::mcp::source(mcp.clone(), observer)?);
        }
        let receipt = HOST
            .var_os("SCRIPT_HOOK_LOG")
            .map(|(_, path)| PathBuf::from(path));
        // SAFETY: forwarded contract, only the registered Palmhook API owns the hooks.
        unsafe {
            palmhook_host::install(&HOST, base, size, sites, mode, sources, receipt)?;
        }
        if mcp.is_some() {
            crate::mcp::installed();
        }
        // The MCP companion does not participate in keyboard or pad capture.
        ACTIVE.store(player_mods, Ordering::Release);
        Ok(Some(Self { _lua: lua_library }))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release);
        palmhook_host::shutdown();
    }
}
