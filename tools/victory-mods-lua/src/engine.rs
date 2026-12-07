//! Finds Lua mods, keeps one sandboxed state per mod, runs them each tick
//! and reports what happened. It talks to the runtime through [`HostPort`]
//! and to the game through the tick's [`NativeContext`], so tests can drive
//! it without either.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::Write,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use lua_host::{
    LuaSource, MenuInput,
    sandbox::{self, Budget},
};
use mlua::{ChunkMode, Function, Lua, MultiValue, Table, Value};
use palmhook::{
    NATIVES, NativeContext,
    companion::{Host, HostAbout, LogLevel, Picture, Tick, abi, keys},
};
use serde_json::json;

use crate::{
    api::{self, HostInfo, Shared},
    overlay::{self, Item, UiFonts},
    pad::{self, Reading, Tracker},
    receipt::Receipt,
    scanner::{Kind, Package, Scan, Scanner},
};

/// The overlay layer the Lua host draws on (of this DLL's four).
pub(crate) const LAYER: u32 = 0;
/// Errors logged per mod before the log goes quiet about that mod.
pub(crate) const MAX_LOGGED_ERRORS: u64 = 20;
/// The display size assumed until the runtime reports one.
pub(crate) const DEFAULT_DISPLAY: (u32, u32) = (1920, 1080);

pub(crate) const VK_BACK: u8 = 0x08;
pub(crate) const VK_RETURN: u8 = 0x0D;
pub(crate) const VK_UP: u8 = 0x26;
pub(crate) const VK_DOWN: u8 = 0x28;

/// What the engine needs from the runtime. [`Host`] implements it in game.
pub(crate) trait HostPort {
    fn log(&self, level: LogLevel, message: &str);
    fn about(&self) -> Option<HostAbout>;
    fn has(&self, capability: u64) -> bool;
    fn mutation_allowed(&self) -> bool;
    fn verified_natives(&self) -> usize;
    fn display_size(&self) -> Option<(u32, u32)>;
    fn show(&self, layer: u32, picture: &Picture, x: i32, y: i32) -> bool;
    fn hide(&self, layer: u32);
    /// Keep these keys and XInput buttons from the title until changed.
    fn capture_input(&self, keys: &[u8], pad_buttons: u16);
}

impl HostPort for Host {
    fn log(&self, level: LogLevel, message: &str) {
        Host::log(self, level, message);
    }
    fn about(&self) -> Option<HostAbout> {
        Host::about(self).cloned()
    }
    fn has(&self, capability: u64) -> bool {
        Host::has(self, capability)
    }
    fn mutation_allowed(&self) -> bool {
        Host::mutation_allowed(self)
    }
    fn verified_natives(&self) -> usize {
        Host::verified_natives(self)
    }
    fn display_size(&self) -> Option<(u32, u32)> {
        Host::display_size(self)
    }
    fn show(&self, layer: u32, picture: &Picture, x: i32, y: i32) -> bool {
        Host::show(self, layer, picture, x, y)
    }
    fn hide(&self, layer: u32) {
        Host::hide(self, layer);
    }
    fn capture_input(&self, keys: &[u8], pad_buttons: u16) {
        Host::capture_input(self, keys, pad_buttons);
    }
}

pub(crate) struct Config {
    /// The folder holding the Lua mods.
    pub dir: PathBuf,
    pub extra_dir: Option<PathBuf>,
    #[cfg(test)]
    pub scan_inline: bool,
    /// What one mod may spend per tick, and when its file is loaded.
    pub tick_budget: Budget,
    pub load_budget: Budget,
    /// Combined wall-clock budget for script callbacks in one game tick.
    pub frame_budget: Duration,
    pub frame_clock: Box<dyn Fn() -> Instant>,
    pub disabled_packages: Result<BTreeSet<String>, String>,
    /// Errors in a row before a mod is disabled.
    pub max_errors: u32,
    /// How often the folder is checked for changed files.
    pub rescan: Duration,
    /// How often the per-mod counts go to the receipt.
    pub stats: Duration,
    /// Least time between two overlay uploads.
    pub overlay: Duration,
    /// The key that sends `toggle` to `vi.menu_input`.
    pub menu_key: u8,
    /// The pad buttons that, held together, send `toggle`; 0 for none.
    pub menu_pad: u32,
    pub keys: Rc<dyn Fn(u8) -> bool>,
    /// Reads the pads, once a tick.
    pub pad: Box<dyn FnMut() -> Reading>,
    pub receipt: Option<Box<dyn Write>>,
    /// The folder the TrueType fonts are read from; `None`: the mod menu's
    /// (`VI_MOD_MENU_FONTS`, else the Windows font folder).
    pub fonts: Option<PathBuf>,
}

impl Config {
    /// Defaults for a mods folder, before the environment is read.
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            extra_dir: None,
            #[cfg(test)]
            scan_inline: false,
            tick_budget: Budget {
                instructions: 1_000_000,
                time: Some(Duration::from_millis(20)),
            },
            load_budget: Budget {
                instructions: 5_000_000,
                time: Some(Duration::from_millis(200)),
            },
            frame_budget: Duration::from_millis(2),
            frame_clock: Box::new(Instant::now),
            disabled_packages: Ok(BTreeSet::new()),
            max_errors: 5,
            rescan: Duration::from_secs(1),
            stats: Duration::from_secs(5),
            overlay: Duration::from_millis(100),
            menu_key: keys::F7,
            menu_pad: pad::DEFAULT_MENU_COMBO,
            keys: Rc::new(|vk| crate::input::key(vk).unwrap_or_else(|| keys::is_down(vk))),
            pad: {
                let mut reader = pad::Reader::default();
                Box::new(move || crate::input::pad().unwrap_or_else(|| reader.read()))
            },
            receipt: None,
            fonts: None,
        }
    }

    /// `PALMHOOK_LUA_DIR` or `VI_LUA_DIR` names the mods folder, else it is
    /// `lua` beside this DLL. `PALMHOOK_LUA_LOG` names the receipt file.
    /// `PALMHOOK_LUA_BUDGET_MS` (1 to 1000) changes the per-tick budget,
    /// `PALMHOOK_LUA_MENU_KEY` (a virtual-key code) the menu key and
    /// `PALMHOOK_LUA_MENU_PAD` (button names joined by `+`, a bit mask, or
    /// `off`) the menu's pad combination.
    pub(crate) fn from_env(beside: Option<PathBuf>) -> Self {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let dir = var("PALMHOOK_LUA_DIR")
            .or_else(|| var("VI_LUA_DIR"))
            .map(PathBuf::from)
            .or_else(|| beside.map(|folder| folder.join("lua")))
            .unwrap_or_else(|| PathBuf::from("mods").join("lua"));
        let mut config = Self::new(dir);
        config.extra_dir = var("VICTORY_MODS_EXTRA_LUA_DIR").map(PathBuf::from);
        let number = |name: &str| -> Option<u64> { var(name)?.to_str()?.trim().parse().ok() };
        if let Some(us) =
            number("VICTORY_MODS_LUA_FRAME_BUDGET_US").filter(|us| (100..=33_000).contains(us))
        {
            config.frame_budget = Duration::from_micros(us);
        }
        if let Some(value) = var("VICTORY_MODS_DISABLED_LUA") {
            config.disabled_packages =
                serde_json::from_str(&value.to_string_lossy()).map_err(|error| {
                    format!("invalid VICTORY_MODS_DISABLED_LUA (expected package names): {error}")
                });
        }
        if let Some(ms) = number("PALMHOOK_LUA_BUDGET_MS").filter(|ms| (1..=1000).contains(ms)) {
            config.tick_budget = Budget {
                instructions: ms * 50_000,
                time: Some(Duration::from_millis(ms)),
            };
        }
        if let Some(key) = number("PALMHOOK_LUA_MENU_KEY").filter(|key| (1..=254).contains(key)) {
            config.menu_key = key as u8;
        }
        if let Some(combo) = var("PALMHOOK_LUA_MENU_PAD") {
            let combo = combo.to_string_lossy();
            if combo.trim().eq_ignore_ascii_case("off") {
                config.menu_pad = 0;
            } else if let Some(bits) = pad::parse(&combo) {
                config.menu_pad = bits;
            }
        }
        if let Some(path) = var("PALMHOOK_LUA_LOG") {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path);
            config.receipt = file.ok().map(|file| Box::new(file) as Box<dyn Write>);
        }
        config
    }
}

/// A loaded mod's Lua side.
pub(crate) struct Script {
    /// Declared before `lua` so the handles go first.
    vi: Table,
    main: Option<Function>,
    timers: Function,
    lua: Lua,
}

pub(crate) enum State {
    Running(Script),
    /// The file did not load; a changed file is tried again.
    Failed(String),
    /// Too many errors in a row; a changed file is tried again.
    Disabled(String),
}

impl State {
    fn name(&self) -> &'static str {
        match self {
            Self::Running(_) => "running",
            Self::Failed(_) => "failed",
            Self::Disabled(_) => "disabled",
        }
    }
}

pub(crate) struct LoadedMod {
    shared: Rc<Shared>,
    state: State,
    ticks: u64,
    errors: u64,
    consecutive: u32,
    logs: u64,
    had_menu: bool,
    output: ModOutput,
    menu_input: VecDeque<MenuInput>,
}

#[derive(Default)]
pub(crate) struct ModOutput {
    items: Vec<Item>,
    keys: BTreeSet<u8>,
    pad: u16,
}

/// A folder or ZIP in the mods folder and the mods that came out of it.
pub(crate) struct Source {
    key: String,
    mods: Vec<LoadedMod>,
}

/// An error in one line, with the Lua line a failed native call came from.
fn describe(error: &mlua::Error) -> String {
    let brief = sandbox::brief(error);
    let mlua::Error::CallbackError { traceback, .. } = error else {
        return brief;
    };
    // Script errors already start with `file:line:`.
    if brief.contains(".lua:") {
        return brief;
    }
    let place = traceback.lines().map(str::trim).find_map(|line| {
        let (place, _) = line.split_once(": in ")?;
        (!place.starts_with("[C]")).then_some(place)
    });
    match place {
        Some(place) => format!("{place}: {brief}"),
        None => brief,
    }
}

#[derive(Default)]
pub(crate) struct OverlayState {
    shown: Vec<Item>,
    display: (u32, u32),
    visible: bool,
    last: Option<Instant>,
}

pub(crate) struct Engine {
    config: Config,
    receipt: Receipt,
    host: HostInfo,
    supported: Rc<[bool]>,
    started: bool,
    sources: Vec<Source>,
    scanner: Option<Scanner>,
    scanner_error: Option<String>,
    reported_scan: bool,
    last_scan: Instant,
    last_stats: Instant,
    overlay: OverlayState,
    fonts: Rc<RefCell<UiFonts>>,
    captured: (BTreeSet<u8>, u16),
    pad: Tracker,
    /// Menu inputs held on the last tick: toggle, back, select, up, down.
    menu_keys: [bool; 5],
    sequence: u64,
    next_mod: usize,
}

mod ops;
mod tick;

impl Engine {
    pub(crate) fn new(mut config: Config) -> Self {
        let receipt = Receipt::new(config.receipt.take());
        let fonts = Rc::new(RefCell::new(UiFonts::new(config.fonts.clone())));
        let (scanner, scanner_error) = Scanner::new(
            config.dir.clone(),
            config.extra_dir.clone(),
            &config.disabled_packages,
            #[cfg(test)]
            config.scan_inline,
        );
        Self {
            config,
            receipt,
            host: HostInfo::default(),
            supported: Rc::from(Vec::new()),
            started: false,
            sources: Vec::new(),
            scanner: Some(scanner),
            scanner_error,
            reported_scan: false,
            last_scan: Instant::now(),
            last_stats: Instant::now(),
            overlay: OverlayState::default(),
            fonts,
            captured: (BTreeSet::new(), 0),
            pad: Tracker::default(),
            menu_keys: [false; 5],
            sequence: 0,
            next_mod: 0,
        }
    }

    fn mods(&self) -> impl Iterator<Item = &LoadedMod> {
        self.sources.iter().flat_map(|source| &source.mods)
    }

    /// The first tick: learn what the host and the build offer, then load.
    fn start(&mut self, game: &NativeContext<'_>, host: &dyn HostPort) {
        self.started = true;
        let about = host.about();
        self.host = HostInfo {
            name: about
                .as_ref()
                .map_or_else(|| "unknown".to_owned(), |about| about.name.clone()),
            version: about
                .as_ref()
                .map(|about| about.version.clone())
                .unwrap_or_default(),
            capabilities: about.as_ref().map_or(0, |about| about.capabilities),
            overlay: host.has(abi::CAP_OVERLAY),
            input_capture: host.has(abi::CAP_INPUT_CAPTURE),
            display_size: host.has(abi::CAP_DISPLAY_SIZE),
            mutation: host.mutation_allowed(),
            verified: host.verified_natives(),
        };
        self.supported = NATIVES
            .iter()
            .map(|&native| game.supports(native))
            .collect();
        let callable = self.supported.iter().filter(|&&yes| yes).count();
        self.receipt.event(
            "start",
            json!({
                "version": env!("CARGO_PKG_VERSION"),
                "dir": self.config.dir.display().to_string(),
                "extra_dir": self.config.extra_dir.as_ref().map(|dir| dir.display().to_string()),
                "host": {
                    "name": self.host.name,
                    "version": self.host.version,
                    "capabilities": self.host.capabilities,
                },
                "mutation": self.host.mutation,
                "verified_natives": self.host.verified,
                "callable_natives": callable,
                "menu": { "key": self.config.menu_key, "pad": self.config.menu_pad },
                "catalog_natives": NATIVES.len(),
                "budget": {
                    "instructions": self.config.tick_budget.instructions,
                    "ms": self.config.tick_budget.time.map(|time| time.as_millis() as u64),
                    "frame_us": self.config.frame_budget.as_micros() as u64,
                    "errors_before_disable": self.config.max_errors,
                },
            }),
        );
        if let Err(error) = &self.config.disabled_packages {
            host.log(LogLevel::Error, error);
            self.receipt
                .event("profile_error", json!({ "error": error }));
        }
        if let Some(error) = self.scanner_error.take() {
            host.log(LogLevel::Error, &error);
            self.receipt.event("scan_error", json!({ "error": error }));
        }
        self.rescan(host);
    }

    fn report_initial_scan(&self, host: &dyn HostPort) {
        let callable = self.supported.iter().filter(|&&yes| yes).count();
        let ids: Vec<&str> = self.mods().map(|m| m.shared.id.as_str()).collect();
        let dir = self.config.dir.display();
        if ids.is_empty() {
            host.log(
                LogLevel::Info,
                &format!(
                    "no Lua mods in {dir}; put a folder with a mod.json and a .lua file there"
                ),
            );
        } else {
            host.log(
                LogLevel::Info,
                &format!(
                    "{} Lua mod{} from {dir}: {}; {callable} natives callable",
                    ids.len(),
                    if ids.len() == 1 { "" } else { "s" },
                    ids.join(", ")
                ),
            );
        }
    }

}

/// Run one mod's timers and tick function, with the game reachable.
fn run(
    script: &Script,
    shared: &Shared,
    game: &mut NativeContext<'_>,
    budget: Budget,
    input: Option<MenuInput>,
) -> mlua::Result<()> {
    let lua = &script.lua;
    script
        .vi
        .raw_set("menu_input", input.map(MenuInput::name))?;
    sandbox::run_bounded(lua, budget, || {
        lua.scope(|scope| {
            let call = scope.create_function_mut(|lua, (index, values): (usize, MultiValue)| {
                api::call_native(lua, shared, game, index, values)
            })?;
            lua.set_named_registry_value(api::CALL_KEY, call)?;
            let result = script
                .timers
                .call::<()>(shared.game_timer.get())
                .and_then(|()| match &script.main {
                    Some(main) => main.call::<()>(&script.vi),
                    None => Ok(()),
                });
            lua.unset_named_registry_value(api::CALL_KEY)?;
            result
        })
    })
}
