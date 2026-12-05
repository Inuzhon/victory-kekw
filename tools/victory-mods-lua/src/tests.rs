//! The Lua host without a game: a stand-in runtime ([`FakeHost`]), a
//! stand-in title ([`FakeGame`]) and mods written to a temporary folder.
//! The last test goes through the exported companion entry point with a
//! fake host record, the way the runtime loads the DLL.

use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use lua_host::sandbox::Budget;
use palmhook::{
    EntityRef, GroundHit, ModelHash, NATIVES, Native, NativeBackend, NativeContext, NativeError,
    OutfitId, PersistentCharacterId, ScreenPoint, Value, ValueKind, Vector3, WorldPosition,
    companion::{HostAbout, LogLevel, Picture, Tick, abi},
    joaat,
    scarlett::{self, MutationPolicy, ScarlettBackend, WrapperInvoker},
    xbox_1_0_2_1,
};
use serde_json::Value as Json;

use crate::{
    api,
    engine::{Config, Engine, HostPort, LAYER},
    overlay::{self, Item, TextItem, UiFonts},
    pad::{self, Device, Reading},
};

// --- Stand-ins ---------------------------------------------------------

/// A folder under the temporary directory, removed when dropped.
/// A unique folder with a `mods` folder inside. Mods load from `mods`, so
/// their `lua-data` (saved beside the mods folder) stays inside this test's
/// folder instead of the shared temp folder.
struct TempDir(PathBuf, PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "palmhook-lua-test-{}-{label}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        let mods = path.join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        Self(path, mods)
    }

    /// The mods folder.
    fn path(&self) -> &Path {
        &self.1
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn manifest(id: &str, language: &str) -> String {
    format!(
        r#"{{ "schema": 1, "id": "{id}", "name": "{id}", "version": "1.2.3", "language": "{language}", "kind": "script", "entry": "mod.lua" }}"#
    )
}

/// Write a loose mod folder: `mod.json` and `mod.lua`.
fn write_mod(dir: &Path, id: &str, lua: &str) {
    let folder = dir.join(id);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("mod.json"), manifest(id, "lua")).unwrap();
    std::fs::write(folder.join("mod.lua"), lua).unwrap();
}

fn zip_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes) in files {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

/// A package ZIP: `mod.json` and `mod.lua` at the top level.
fn package_zip(id: &str, language: &str, lua: &str) -> Vec<u8> {
    zip_bytes(&[
        ("mod.json", manifest(id, language).as_bytes()),
        ("mod.lua", lua.as_bytes()),
    ])
}

#[test]
fn profile_skips_exact_package_names_for_folders_and_zips() {
    let mut rig = Rig::with("profile-switch", |config| {
        config.disabled_packages = Ok(["FOLDER".to_owned(), "Archive.ZIP".to_owned()].into());
    });
    for id in ["folder", "folder-extra", "keep"] {
        rig.add(id, "return function() end");
    }
    let zip = package_zip("different-manifest-id", "lua", "return function() end");
    std::fs::write(rig.dir.path().join("archive.zip"), zip).unwrap();
    rig.tick();
    assert_eq!(rig.state("folder"), "absent");
    assert_eq!(rig.state("different-manifest-id"), "absent");
    assert_eq!(rig.state("folder-extra"), "running");
    assert_eq!(rig.state("keep"), "running");
}

#[test]
fn profile_directory_wins_by_filename_and_the_other_directory_survives_its_removal() {
    let extra = TempDir::new("legacy-lua");
    let mut rig = Rig::with("profile-lua", |config| {
        config.extra_dir = Some(extra.path().to_owned());
        config.disabled_packages = Ok(["Hidden.ZIP".to_owned()].into());
    });
    write_mod(extra.path(), "only-legacy", "return function() end");
    let zip = |label| {
        package_zip(
            "shared",
            "lua",
            &format!("return function(vi) vi.log('{label}') end"),
        )
    };
    std::fs::write(extra.path().join("shared.zip"), zip("legacy")).unwrap();
    std::fs::write(rig.dir.path().join("Shared.ZIP"), zip("profile")).unwrap();
    let hidden = package_zip("hidden", "lua", "return function() end");
    std::fs::write(extra.path().join("hidden.zip"), &hidden).unwrap();
    std::fs::write(rig.dir.path().join("Hidden.ZIP"), hidden).unwrap();
    rig.tick();
    assert!(rig.host.logged("shared: profile"));
    assert!(!rig.host.logged("shared: legacy"));
    assert_eq!(rig.state("only-legacy"), "running");
    assert_eq!(rig.state("hidden"), "absent");
    std::fs::remove_dir_all(rig.dir.path()).unwrap();
    rig.rescan();
    rig.tick();
    assert!(rig.host.logged("shared: legacy"));
    // The F1 choice covers either copy of the same Windows filename.
    assert_eq!(rig.state("hidden"), "absent");
    std::fs::create_dir(rig.dir.path()).unwrap();
    std::fs::write(rig.dir.path().join("Shared.ZIP"), zip("restored")).unwrap();
    rig.rescan();
    rig.tick();
    assert!(rig.host.logged("shared: restored"));
    assert_eq!(rig.events_named("load_error").len(), 0);
}

#[test]
fn frame_budget_rotates_callbacks_and_preserves_a_deferred_mods_output() {
    let mut rig = Rig::with("fair-scheduling", |config| {
        // Exactly one callback fits each frame regardless of machine load.
        config.frame_budget = Duration::from_secs(3);
        let next = Cell::new(std::time::Instant::now());
        config.frame_clock = Box::new(move || {
            let now = next.get();
            next.set(now + Duration::from_secs(4));
            now
        });
    });
    rig.add(
        "a",
        r#"return function(vi)
        vi.log("A"); vi.draw_text(8, 8, "one"); vi.capture_keys(vi.keys.F6); vi.capture_pad(vi.pad.A)
    end"#,
    );
    rig.add(
        "b",
        r#"return function(vi) vi.log("B"); vi.capture_keys(vi.keys.F7); vi.capture_pad(vi.pad.X) end"#,
    );
    rig.add("c", r#"return function(vi) vi.log("C") end"#);
    rig.ticks(4);
    let log: Vec<_> = rig
        .events_named("log")
        .into_iter()
        .map(|value| value["mod"].clone())
        .collect();
    assert_eq!(log, ["a", "b", "c", "a"].map(Json::from));
    assert_eq!(rig.host.shows.borrow().len(), 1);
    assert_eq!(rig.host.hides.get(), 0);
    assert_eq!(rig.host.captures.borrow().last().unwrap(), &[0x75, 0x76]);
    assert_eq!(
        rig.host.pad_captures.borrow().last(),
        Some(&((pad::A | pad::X) as u16))
    );
}

#[test]
fn emitted_log_precedes_lua_error_in_the_receipt() {
    let mut rig = Rig::new("log-before-error");
    rig.add(
        "broken",
        r#"return function(vi) vi.log("before"); error("ordinary Lua error") end"#,
    );
    rig.tick();
    let events = rig.events();
    let log = events
        .iter()
        .position(|event| event["event"] == "log" && event["text"] == "before")
        .unwrap();
    let error = events
        .iter()
        .position(|event| event["event"] == "error" && event["mod"] == "broken")
        .unwrap();
    assert!(log < error);
}

#[derive(Default)]
struct FakeHost {
    logs: RefCell<Vec<(LogLevel, String)>>,
    shows: RefCell<Vec<(u32, Picture, i32, i32)>>,
    hides: Cell<u32>,
    captures: RefCell<Vec<Vec<u8>>>,
    /// The pad buttons of each capture call.
    pad_captures: RefCell<Vec<u16>>,
    capabilities: u64,
    mutation: bool,
    /// The display size it reports; 1920 x 1080 when not set.
    display: Cell<Option<(u32, u32)>>,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            capabilities: abi::CAP_OVERLAY | abi::CAP_INPUT_CAPTURE | abi::CAP_DISPLAY_SIZE,
            ..Self::default()
        }
    }

    fn lines(&self) -> Vec<String> {
        self.logs
            .borrow()
            .iter()
            .map(|(_, line)| line.clone())
            .collect()
    }

    fn logged(&self, part: &str) -> bool {
        self.lines().iter().any(|line| line.contains(part))
    }

    fn count(&self, part: &str) -> usize {
        self.lines()
            .iter()
            .filter(|line| line.contains(part))
            .count()
    }
}

impl HostPort for FakeHost {
    fn log(&self, level: LogLevel, message: &str) {
        self.logs.borrow_mut().push((level, message.to_owned()));
    }
    fn about(&self) -> Option<HostAbout> {
        Some(HostAbout {
            name: "FakeRuntime".into(),
            version: "9.9".into(),
            capabilities: self.capabilities,
        })
    }
    fn has(&self, capability: u64) -> bool {
        self.capabilities & capability != 0
    }
    fn mutation_allowed(&self) -> bool {
        self.mutation
    }
    fn verified_natives(&self) -> usize {
        NATIVES.len()
    }
    fn display_size(&self) -> Option<(u32, u32)> {
        Some(self.display.get().unwrap_or((1920, 1080)))
    }
    fn show(&self, layer: u32, picture: &Picture, x: i32, y: i32) -> bool {
        self.shows.borrow_mut().push((layer, picture.clone(), x, y));
        true
    }
    fn hide(&self, layer: u32) {
        assert_eq!(layer, LAYER);
        self.hides.set(self.hides.get() + 1);
    }
    fn capture_input(&self, keys: &[u8], pad_buttons: u16) {
        self.captures.borrow_mut().push(keys.to_vec());
        self.pad_captures.borrow_mut().push(pad_buttons);
    }
}

const PED: EntityRef = EntityRef::from_host_token(7);
const VEHICLE: EntityRef = EntityRef::from_host_token(8);

/// Answers every native with a fixed value of the catalogued result kind
/// and records what it was asked.
struct FakeGame {
    mutation: bool,
    unsupported: HashSet<Native>,
    calls: Vec<(Native, Vec<Value>)>,
    health: i32,
    in_vehicle: bool,
}

impl FakeGame {
    fn new(mutation: bool) -> Self {
        Self {
            mutation,
            unsupported: HashSet::new(),
            calls: Vec::new(),
            health: 150,
            in_vehicle: false,
        }
    }

    fn calls_to(&self, native: Native) -> Vec<&[Value]> {
        self.calls
            .iter()
            .filter(|(called, _)| *called == native)
            .map(|(_, arguments)| arguments.as_slice())
            .collect()
    }
}

fn sample(kind: ValueKind) -> Value {
    match kind {
        ValueKind::Unit => Value::Unit,
        ValueKind::Entity => Value::Entity(PED),
        ValueKind::Model => Value::Model(ModelHash(0x1234_5678)),
        ValueKind::PersistentCharacter => Value::PersistentCharacter(PersistentCharacterId(3)),
        ValueKind::Outfit => Value::Outfit(OutfitId(12)),
        ValueKind::WorldPosition => Value::WorldPosition(WorldPosition {
            x: 1.5,
            y: -2.5,
            z: 3.25,
        }),
        ValueKind::Vector => Value::Vector(Vector3::new(0.5, 0.25, -1.0)),
        ValueKind::Projection => Value::Projection(Some(ScreenPoint { x: 0.5, y: 0.75 })),
        ValueKind::Boolean => Value::Boolean(true),
        ValueKind::Float => Value::Float(90.5),
        ValueKind::Unsigned => Value::Unsigned(4_000_000_000),
        ValueKind::Int => Value::Int(-5),
        ValueKind::Hash => Value::Hash(0xDEAD_BEEF),
        ValueKind::Ground => Value::Ground(Some(GroundHit {
            z: 10.0,
            normal: Vector3::new(0.0, 0.0, 1.0),
        })),
        ValueKind::ItemKey => Value::ItemKey(palmhook::ItemKey::new(0x1234_5678, 0x44E2_1C90)),
        ValueKind::ItemKeys => {
            let mut list = palmhook::ItemKeyList::new();
            list.push(palmhook::ItemKey::new(0x1234_5678, 0x44E2_1C90));
            Value::ItemKeys(list)
        }
    }
}

impl NativeBackend for FakeGame {
    fn supports(&self, native: Native) -> bool {
        !self.unsupported.contains(&native) && (!native.info().mutates || self.mutation)
    }

    fn invoke(&mut self, native: Native, arguments: &[Value]) -> Result<Value, NativeError> {
        self.calls.push((native, arguments.to_vec()));
        Ok(match (native, arguments) {
            (Native::GetEntityHealth, _) => Value::Int(self.health),
            (Native::GetEntityMaxHealth, _) => Value::Int(200),
            (Native::SetEntityHealth, [_, Value::Int(health)]) => {
                self.health = *health;
                Value::Unit
            }
            (Native::IsPedInAnyVehicle, _) => Value::Boolean(self.in_vehicle),
            (Native::GetVehiclePedIsUsing, _) => Value::Entity(VEHICLE),
            (Native::GetEntitySpeed, _) => Value::Float(10.0),
            (Native::GetGameTimer, _) => Value::Unsigned(1234),
            _ => sample(native.info().result),
        })
    }

    fn invoke_with_outputs(
        &mut self,
        native: Native,
        arguments: &[Value],
        outputs: &mut [Value],
    ) -> Result<Value, NativeError> {
        for (slot, &kind) in outputs.iter_mut().zip(native.info().outputs) {
            *slot = sample(kind);
        }
        self.invoke(native, arguments)
    }
}

/// Bytes shared between a test and the receipt writer.
#[derive(Clone, Default)]
struct Shared(Rc<RefCell<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An engine over a temporary mods folder, with everything it touches.
struct Rig {
    dir: TempDir,
    engine: Engine,
    host: FakeHost,
    game: FakeGame,
    receipt: Shared,
    keys: Rc<RefCell<HashSet<u8>>>,
    /// What the stand-in pads report.
    pad: Rc<Cell<Reading>>,
    sequence: u64,
    timer: u32,
}

impl Rig {
    fn new(label: &str) -> Self {
        Self::with(label, |_| {})
    }

    /// The folder is rescanned only when a test asks, and overlay uploads
    /// are not spaced out, so every step is deterministic.
    fn with(label: &str, adjust: impl FnOnce(&mut Config)) -> Self {
        let dir = TempDir::new(label);
        let receipt = Shared::default();
        let keys = Rc::new(RefCell::new(HashSet::new()));
        let pad = Rc::new(Cell::new(Reading::default()));
        let mut config = Config::new(dir.path().to_owned());
        config.scan_inline = true;
        config.rescan = Duration::from_secs(3600);
        config.stats = Duration::from_secs(3600);
        config.overlay = Duration::ZERO;
        config.tick_budget.time = None;
        config.load_budget.time = None;
        // Scheduler tests supply their own clock and budget.
        config.frame_budget = Duration::from_secs(60);
        let held = Rc::clone(&keys);
        config.keys = Rc::new(move |key| held.borrow().contains(&key));
        let reading = Rc::clone(&pad);
        config.pad = Box::new(move || reading.get());
        config.receipt = Some(Box::new(receipt.clone()));
        adjust(&mut config);
        Self {
            dir,
            engine: Engine::new(config),
            host: FakeHost::new(),
            game: FakeGame::new(false),
            receipt,
            keys,
            pad,
            sequence: 0,
            timer: 0,
        }
    }

    fn mutation(mut self) -> Self {
        self.host.mutation = true;
        self.game.mutation = true;
        self
    }

    fn add(&self, id: &str, lua: &str) {
        write_mod(self.dir.path(), id, lua);
    }

    /// One frame, 33 game milliseconds after the last.
    fn tick(&mut self) {
        self.sequence += 1;
        self.timer += 33;
        let mut natives = NativeContext::new(&mut self.game);
        self.engine.tick(
            &mut natives,
            &self.host,
            Tick {
                game_timer: self.timer,
                sequence: self.sequence,
            },
        );
    }

    fn ticks(&mut self, count: usize) {
        for _ in 0..count {
            self.tick();
        }
    }

    fn rescan(&mut self) {
        self.engine.rescan(&self.host);
    }

    fn state(&self, id: &str) -> &'static str {
        self.engine
            .status()
            .into_iter()
            .find(|(name, ..)| name == id)
            .map_or("absent", |(_, state, ..)| state)
    }

    fn events(&self) -> Vec<Json> {
        String::from_utf8(self.receipt.0.borrow().clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn events_named(&self, event: &str) -> Vec<Json> {
        self.events()
            .into_iter()
            .filter(|line| line["event"] == event)
            .collect()
    }

    fn press(&self, key: u8) {
        self.keys.borrow_mut().insert(key);
    }

    fn release(&self, key: u8) {
        self.keys.borrow_mut().remove(&key);
    }

    /// Hold exactly these pad buttons.
    fn hold(&self, buttons: u32) {
        self.pad.set(Reading {
            buttons,
            sticks: false,
        });
    }
}

// --- Discovery -----------------------------------------------------------

#[test]
fn finds_folders_package_zips_and_bundle_zips() {
    let mut rig = Rig::new("discovery");
    let log = |text: &str| format!("return function(vi) vi.log('{text}') end");
    rig.add("from-folder", &log("folder ran"));
    std::fs::write(
        rig.dir.path().join("packed.zip"),
        package_zip("from-package", "lua", &log("package ran")),
    )
    .unwrap();
    let profile = r#"{ "schema": 1, "enabled": [
        { "id": "from-bundle", "version": "1.2.3", "language": "lua" },
        { "id": "rusty", "version": "1.2.3", "language": "rust" } ] }"#;
    std::fs::write(
        rig.dir.path().join("zz-bundle.zip"),
        zip_bytes(&[
            ("profile.json", profile.as_bytes()),
            (
                "packages/from-bundle.zip",
                &package_zip("from-bundle", "lua", &log("bundle ran")),
            ),
            (
                "packages/rusty.zip",
                &package_zip("rusty", "rust", "not lua"),
            ),
        ]),
    )
    .unwrap();
    // Not mods: a folder without a manifest, a stray file, a broken ZIP,
    // a folder in another language and a second mod with a taken name.
    std::fs::create_dir_all(rig.dir.path().join("notes")).unwrap();
    std::fs::write(rig.dir.path().join("readme.txt"), "hello").unwrap();
    std::fs::write(rig.dir.path().join("broken.zip"), "not a zip").unwrap();
    let other = rig.dir.path().join("other-language");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("mod.json"), manifest("other-language", "rust")).unwrap();
    let twin = rig.dir.path().join("twin");
    std::fs::create_dir_all(&twin).unwrap();
    std::fs::write(twin.join("mod.json"), manifest("from-folder", "lua")).unwrap();
    std::fs::write(twin.join("mod.lua"), log("twin ran")).unwrap();

    rig.tick();
    let ids: Vec<String> = rig.engine.status().into_iter().map(|s| s.0).collect();
    assert_eq!(ids, ["from-folder", "from-package", "from-bundle"]);
    for line in [
        "from-folder: folder ran",
        "from-package: package ran",
        "from-bundle: bundle ran",
        "3 Lua mods from",
        "broken.zip: not loaded",
        "another mod is already called from-folder",
    ] {
        assert!(rig.host.logged(line), "{line}: {:?}", rig.host.lines());
    }
    assert!(!rig.host.logged("twin ran"));

    let loaded = rig.events_named("loaded");
    let kinds: Vec<_> = loaded
        .iter()
        .map(|line| {
            (
                line["mod"].as_str().unwrap(),
                line["kind"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        [
            ("from-folder", "folder"),
            ("from-package", "zip"),
            ("from-bundle", "zip")
        ]
    );
    assert_eq!(loaded[0]["version"], "1.2.3");
    assert_eq!(rig.events_named("load_error").len(), 2);
}

#[test]
fn an_empty_or_missing_folder_is_reported_and_picked_up_later() {
    let mut rig = Rig::new("empty");
    rig.tick();
    assert!(rig.host.logged("no Lua mods in"));
    rig.add("late", "return function(vi) vi.log('late ran') end");
    rig.rescan();
    rig.tick();
    assert!(rig.host.logged("late: late ran"));
}

// --- Sandbox ---------------------------------------------------------------

#[test]
fn mods_are_sandboxed_and_separate() {
    let mut rig = Rig::new("sandbox");
    rig.add(
        "a",
        r#"
        for _, name in ipairs({ "io", "os", "package", "debug", "load", "loadfile",
            "dofile", "print", "collectgarbage", "coroutine", "xpcall" }) do
            assert(_G[name] == nil, name .. " is reachable")
        end
        assert(type(string.format) == "function" and type(math.floor) == "function")
        assert(type(table.concat) == "function" and type(utf8.char) == "function")
        assert(type(vec3) == "function" and type(json.encode) == "function")
        assert(type(msgpack.decode) == "function" and type(require) == "function")
        assert(vi.mod.id == "a" and vi.mod.version == "1.2.3")
        shared_between_mods = "set by a"
        return function(vi)
            vi.log("a sees " .. tostring(shared_between_mods))
        end
        "#,
    );
    rig.add(
        "b",
        r#"return function(vi) vi.log("b sees " .. tostring(shared_between_mods)) end"#,
    );
    rig.tick();
    assert!(
        rig.host.logged("a: a sees set by a"),
        "{:?}",
        rig.host.lines()
    );
    assert!(rig.host.logged("b: b sees nil"));
}

#[test]
fn a_mod_cannot_use_more_than_its_memory() {
    let mut rig = Rig::new("memory");
    rig.add(
        "hog",
        r#"local keep = {}
        return function(vi)
            for i = 1, 64 do keep[#keep + 1] = string.rep("x", 1024 * 1024) .. i end
        end"#,
    );
    rig.add("fine", "return function(vi) vi.log('fine') end");
    rig.ticks(6);
    assert_eq!(rig.state("hog"), "disabled");
    assert_eq!(rig.state("fine"), "running");
    assert!(rig.host.logged("hog: error:"));
}

// --- Budgets -----------------------------------------------------------------

#[test]
fn an_endless_loop_is_stopped_and_cannot_be_caught() {
    let mut rig = Rig::new("loop");
    rig.add("spinner", "return function(vi) while true do end end");
    // pcall around the loop, in a loop: still stopped.
    rig.add(
        "catcher",
        "return function(vi) while true do pcall(function() while true do end end) end end",
    );
    rig.add("fine", "return function(vi) vi.log('fine') end");
    rig.tick();
    assert!(
        rig.host
            .logged("spinner: error: Lua instruction budget exceeded")
    );
    assert!(
        rig.host
            .lines()
            .iter()
            .any(|line| line.starts_with("catcher: error:")
                && line.ends_with("Lua instruction budget exceeded")),
        "{:?}",
        rig.host.lines()
    );
    rig.ticks(4);
    assert_eq!(rig.state("spinner"), "disabled");
    assert_eq!(rig.state("catcher"), "disabled");
    assert_eq!(rig.state("fine"), "running");
    assert_eq!(rig.host.count("fine: fine"), 5);
}

#[test]
fn an_endless_loop_while_loading_fails_the_load() {
    let mut rig = Rig::new("load-loop");
    rig.add("stuck", "while true do end");
    rig.tick();
    assert_eq!(rig.state("stuck"), "failed");
    assert!(
        rig.host
            .logged("stuck: not loaded: Lua instruction budget exceeded")
    );
}

#[test]
fn the_time_budget_stops_a_slow_tick() {
    let mut rig = Rig::with("time", |config| {
        config.tick_budget = Budget {
            instructions: u64::MAX,
            time: Some(Duration::from_millis(5)),
        };
    });
    rig.add("slow", "return function(vi) while true do end end");
    rig.tick();
    assert!(
        rig.host.logged("slow: error: Lua time budget exceeded"),
        "{:?}",
        rig.host.lines()
    );
}

#[test]
fn native_calls_and_logs_are_budgeted_per_tick() {
    let mut rig = Rig::new("call-budget");
    rig.add(
        "chatty",
        "return function(vi) for i = 1, 20000 do vi.natives.GET_FRAME_TIME() end end",
    );
    rig.add(
        "logger",
        "return function(vi) for i = 1, 100 do vi.log('line') end end",
    );
    rig.tick();
    assert!(rig.host.logged("native call budget exceeded"));
    assert_eq!(
        rig.engine.native_calls("chatty"),
        u64::from(api::MAX_NATIVE_CALLS)
    );
    assert!(rig.host.logged("logger: error:"));
    assert!(rig.host.logged("log budget exceeded"));
    assert_eq!(rig.host.count("logger: line"), api::MAX_LOG_LINES);
}

// --- Errors ------------------------------------------------------------------

#[test]
fn a_mod_is_disabled_after_errors_in_a_row_and_others_keep_running() {
    let mut rig = Rig::new("disable");
    rig.add("bad", "return function(vi) error('boom') end");
    // Fails four ticks in five: never five in a row.
    rig.add(
        "flaky",
        "local n = 0 return function(vi) n = n + 1 if n % 5 ~= 0 then error('flake') end end",
    );
    rig.add(
        "good",
        "local n = 0 return function(vi) n = n + 1 vi.log('tick ' .. n) end",
    );
    rig.ticks(4);
    assert_eq!(rig.state("bad"), "running");
    rig.ticks(8);
    assert_eq!(rig.state("bad"), "disabled");
    assert_eq!(rig.state("flaky"), "running");
    assert_eq!(rig.state("good"), "running");
    assert!(rig.host.logged("good: tick 12"));
    // The error names the file and line, and the last line says what to do.
    assert!(
        rig.host.logged("bad: error: bad/mod.lua:1: boom"),
        "{:?}",
        rig.host.lines()
    );
    assert_eq!(rig.host.count("bad: error:"), 5);
    assert!(
        rig.host.logged(
            "bad: disabled after 5 errors in a row (last: bad/mod.lua:1: boom); fix the file"
        )
    );
    // A disabled mod no longer runs.
    let status = rig.engine.status();
    let bad = status.iter().find(|s| s.0 == "bad").unwrap();
    assert_eq!((bad.2, bad.3), (5, 5));

    let disabled = rig.events_named("disabled");
    assert_eq!(disabled.len(), 1);
    assert_eq!(disabled[0]["mod"], "bad");
    assert_eq!(disabled[0]["errors_in_a_row"], 5);
}

#[test]
fn a_noisy_mod_stops_filling_the_log() {
    let mut rig = Rig::new("noisy");
    rig.add(
        "flaky",
        "local n = 0 return function(vi) n = n + 1 if n % 2 == 0 then error('flake') end end",
    );
    rig.ticks(100);
    assert_eq!(rig.state("flaky"), "running");
    assert_eq!(rig.host.count("flaky: error:"), 20);
    assert!(
        rig.host
            .logged("flaky: further errors are counted but not logged")
    );
    assert_eq!(rig.engine.status()[0].3, 50);
}

#[test]
fn a_failed_native_call_reports_the_line_it_came_from() {
    let mut rig = Rig::new("native-error");
    rig.add(
        "caller",
        "return function(vi)\n  local ped = vi.player_ped()\n  vi.natives.GET_ENTITY_COORDS(ped, 1)\nend",
    );
    rig.tick();
    assert!(
        rig.host.logged(
            "caller: error: caller/mod.lua:3: GET_ENTITY_COORDS takes 1 argument, got 2; usage: GET_ENTITY_COORDS(entity) -> position"
        ),
        "{:?}",
        rig.host.lines()
    );
}

#[test]
fn a_file_that_does_not_load_is_reported() {
    let mut rig = Rig::new("syntax");
    rig.add("typo", "return function(vi) vi.log('x' end");
    rig.add("number", "return 5");
    rig.add("outside", "vi.natives.GET_GAME_TIMER()");
    rig.tick();
    assert_eq!(rig.state("typo"), "failed");
    assert!(
        rig.host
            .logged("typo: not loaded: syntax error: typo/mod.lua:1:"),
        "{:?}",
        rig.host.lines()
    );
    assert!(
        rig.host
            .logged("number: not loaded: the mod file must return a function or nothing")
    );
    assert!(
        rig.host.logged("GET_GAME_TIMER was called outside a tick"),
        "{:?}",
        rig.host.lines()
    );
    assert_eq!(rig.events_named("load_error").len(), 3);
}

// --- Natives -----------------------------------------------------------------

#[test]
fn every_value_kind_goes_in_and_comes_out() {
    let mut rig = Rig::new("marshal").mutation();
    rig.add(
        "m",
        r#"
        local n = vi.natives
        return function(vi)
            -- Entity out and in.
            local ped = n.PLAYER_PED_ID()
            assert(type(ped) == "userdata" and tostring(ped) == "entity#7", tostring(ped))
            assert(ped == vi.player_ped() and ped == vi.entity)
            -- Position (a vec3) out; position in; projection out.
            local position = n.GET_ENTITY_COORDS(ped)
            assert(position == vec3(1.5, -2.5, 3.25), tostring(position))
            local sx, sy = n.GET_SCREEN_COORD_FROM_WORLD_COORD(position)
            assert(sx == 0.5 and sy == 0.75)
            -- Vector out and in; vec3 arithmetic on results.
            local velocity = n.GET_ENTITY_VELOCITY(ped)
            assert(velocity == vec3(0.5, 0.25, -1.0))
            n.SET_ENTITY_COORDS(ped, position + vec3(8.5, 23, -33.25))
            -- Boolean, integer, float, each way.
            assert(n.DOES_ENTITY_EXIST(ped) == true)
            n.SET_ENTITY_INVINCIBLE(ped, true)
            n.SET_PED_CAN_RAGDOLL(ped, 0)
            assert(math.type(n.GET_ENTITY_HEALTH(ped)) == "integer")
            n.SET_ENTITY_HEALTH(ped, 175)
            n.SET_MAX_WANTED_LEVEL(3.0)
            assert(n.GET_ENTITY_HEADING(ped) == 90.5)
            n.SET_ENTITY_HEADING(ped, 45)
            -- Hashes: numbers, negative numbers as scripts print them, names.
            assert(n.GET_ENTITY_MODEL(ped) == 0x12345678)
            assert(n.GET_HASH_OF_THIS_SCRIPT_NAME() == 0xDEADBEEF)
            n.REQUEST_MODEL("adder")
            n.REQUEST_MODEL(-1)
            assert(n.IS_MODEL_VALID(0xB779A091) == true)
            -- Outfit, character, unsigned.
            assert(n._GET_PERSCHAR_OUTFIT(vi.joaat("jason")) == 12)
            n._SET_PERSCHAR_OUTFIT("jason", 9)
            assert(n._GET_PERSCHAR_INDEX_FROM_PED_INDEX(ped) == 3)
            assert(n._GET_PERSCHAR_PED_INDEX(3) == ped)
            assert(n.GET_GAME_TIMER() == 1234)
            -- Ground probe.
            local gz, normal = n.GET_GROUND_Z_AND_NORMAL_FOR_3D_COORD(vec3(1, 2, 3))
            assert(gz == 10 and normal == vec3(0, 0, 1))
            -- Values written through pointers follow the result.
            local found, trailer = n.GET_VEHICLE_TRAILER_VEHICLE(ped)
            assert(found == true and trailer == ped)
            local low, high = n.GET_MODEL_DIMENSIONS("adder")
            assert(low == vec3(0.5, 0.25, -1.0) and high == low)
            -- A handle taken by reference is an ordinary argument.
            n.DELETE_PED(ped)
            -- String arguments are joaat hashes in this build: text is hashed.
            n.REQUEST_ANIM_DICT("Amb@Base")
            -- No entity is nil, both ways.
            n.SET_ENTITY_HEADING(nil, 1)
            vi.log("marshal ok")
        end
        "#,
    );
    rig.tick();
    assert!(rig.host.logged("m: marshal ok"), "{:?}", rig.host.lines());

    let game = &rig.game;
    let entity = Value::Entity(PED);
    assert_eq!(game.calls_to(Native::GetEntityCoords), [[entity]]);
    assert_eq!(
        game.calls_to(Native::GetScreenCoordFromWorldCoord),
        [[Value::WorldPosition(WorldPosition {
            x: 1.5,
            y: -2.5,
            z: 3.25
        })]]
    );
    assert_eq!(
        game.calls_to(Native::RequestAnimDict),
        [[Value::Hash(palmhook::joaat("amb@base"))]]
    );
    assert_eq!(
        game.calls_to(Native::SetEntityCoords),
        [[entity, Value::Vector(Vector3::new(10.0, 20.5, -30.0))]]
    );
    assert_eq!(
        game.calls_to(Native::SetEntityInvincible),
        [[entity, Value::Boolean(true)]]
    );
    assert_eq!(
        game.calls_to(Native::SetPedCanRagdoll),
        [[entity, Value::Boolean(false)]]
    );
    assert_eq!(
        game.calls_to(Native::SetEntityHealth),
        [[entity, Value::Int(175)]]
    );
    assert_eq!(game.calls_to(Native::SetMaxWantedLevel), [[Value::Int(3)]]);
    assert_eq!(
        game.calls_to(Native::SetEntityHeading),
        [
            [entity, Value::Float(45.0)],
            [Value::Entity(EntityRef::NONE), Value::Float(1.0)]
        ]
    );
    assert_eq!(
        game.calls_to(Native::RequestModel),
        [
            [Value::Model(ModelHash(joaat("adder")))],
            [Value::Model(ModelHash(u32::MAX))]
        ]
    );
    assert_eq!(
        game.calls_to(Native::GetPerscharOutfit),
        [[Value::Hash(joaat("jason"))]]
    );
    assert_eq!(
        game.calls_to(Native::SetPerscharOutfit),
        [[Value::Hash(joaat("jason")), Value::Outfit(OutfitId(9))]]
    );
    assert_eq!(
        game.calls_to(Native::GetPerscharPedIndex),
        [[Value::PersistentCharacter(PersistentCharacterId(3))]]
    );
    assert_eq!(
        game.calls_to(Native::GetGroundZAndNormalFor3dCoord),
        [[Value::Vector(Vector3::new(1.0, 2.0, 3.0))]]
    );
}

#[test]
fn nothing_found_comes_back_as_nil() {
    struct Nothing;
    impl NativeBackend for Nothing {
        fn supports(&self, _: Native) -> bool {
            true
        }
        fn invoke(&mut self, native: Native, _: &[Value]) -> Result<Value, NativeError> {
            Ok(match native.info().result {
                ValueKind::Entity => Value::Entity(EntityRef::NONE),
                ValueKind::Projection => Value::Projection(None),
                ValueKind::Ground => Value::Ground(None),
                kind => sample(kind),
            })
        }
    }
    let mut rig = Rig::new("nil");
    rig.add(
        "m",
        r#"return function(vi)
            assert(vi.player_ped() == nil and vi.natives.PLAYER_PED_ID() == nil and vi.entity == nil)
            local x, y = vi.natives.GET_SCREEN_COORD_FROM_WORLD_COORD(vec3(1, 2, 3))
            assert(x == nil and y == nil)
            assert(vi.natives.GET_GROUND_Z_AND_NORMAL_FOR_3D_COORD(vec3(1, 2, 3)) == nil)
            vi.log("nil ok")
        end"#,
    );
    let mut game = Nothing;
    rig.engine.tick(
        &mut NativeContext::new(&mut game),
        &rig.host,
        Tick {
            game_timer: 1,
            sequence: 1,
        },
    );
    assert!(rig.host.logged("m: nil ok"), "{:?}", rig.host.lines());
}

/// A Lua expression for an argument of each kind.
fn lua_argument(kind: ValueKind) -> &'static str {
    match kind {
        ValueKind::Entity => "ped",
        ValueKind::WorldPosition | ValueKind::Vector => "vec3(1.5, 2.5, 3.5)",
        ValueKind::Boolean => "true",
        ValueKind::Float => "0.5",
        ValueKind::Int => "-2",
        ValueKind::Model
        | ValueKind::Hash
        | ValueKind::Outfit
        | ValueKind::PersistentCharacter
        | ValueKind::Unsigned => "7",
        ValueKind::ItemKey => "0x44E21C9012345678",
        ValueKind::Unit | ValueKind::Projection | ValueKind::Ground | ValueKind::ItemKeys => {
            panic!("{kind:?} is not an argument kind")
        }
    }
}

#[test]
fn every_catalogued_native_is_callable_by_name_and_by_hash() {
    // Names are unique, so vi.natives.<NAME> is unambiguous.
    let names: HashSet<&str> = NATIVES.iter().map(|native| native.info().name).collect();
    assert_eq!(names.len(), NATIVES.len());

    let mut script = String::from("return function(vi)\nlocal ped = vi.player_ped()\n");
    for native in NATIVES {
        let info = native.info();
        let arguments: Vec<&str> = info.arguments.iter().copied().map(lua_argument).collect();
        script.push_str(&format!(
            "vi.natives[\"{}\"]({})\n",
            info.name,
            arguments.join(", ")
        ));
    }
    script.push_str("vi.log('called everything')\nend\n");
    let mut by_hash = String::from("return function(vi)\nlocal ped = vi.player_ped()\n");
    for &(hash, native) in xbox_1_0_2_1::HASHES {
        let mut arguments = vec![format!("0x{hash:016X}")];
        arguments.extend(
            native
                .info()
                .arguments
                .iter()
                .map(|&kind| lua_argument(kind).to_owned()),
        );
        by_hash.push_str(&format!("vi.invoke({})\n", arguments.join(", ")));
    }
    by_hash.push_str("vi.log('invoked everything')\nend\n");

    let mut rig = Rig::with("catalog", |config| {
        config.tick_budget.instructions = 10_000_000;
    })
    .mutation();
    // The generated files are far larger than a mod may be on disk, so they
    // are split to stay under the size limit.
    assert!(script.len() < 128 * 1024 && by_hash.len() < 128 * 1024);
    rig.add("names", &script);
    rig.add("hashes", &by_hash);
    rig.tick();
    assert!(
        rig.host.logged("names: called everything"),
        "{:?}",
        rig.host.lines()
    );
    assert!(
        rig.host.logged("hashes: invoked everything"),
        "{:?}",
        rig.host.lines()
    );
    assert_eq!(rig.engine.native_calls("names"), NATIVES.len() as u64 + 1);
    assert_eq!(
        rig.engine.native_calls("hashes"),
        xbox_1_0_2_1::HASHES.len() as u64 + 1
    );
    // Each native was reached with the argument kinds the catalog lists.
    for native in NATIVES {
        let calls = rig.game.calls_to(*native);
        assert!(!calls.is_empty(), "{}", native.info().name);
        for call in calls {
            let kinds: Vec<ValueKind> = call.iter().map(|value| value.kind()).collect();
            assert_eq!(kinds, native.info().arguments, "{}", native.info().name);
        }
    }
}

#[test]
fn unknown_and_unsupported_natives_are_absent_or_raise() {
    let mut rig = Rig::new("absent");
    rig.game.unsupported.insert(Native::GetEntityHeading);
    rig.add(
        "m",
        r#"return function(vi)
            assert(vi.natives.NOT_A_NATIVE == nil and vi.not_a_native == nil)
            assert(vi.natives.GET_ENTITY_HEADING == nil and vi.get_entity_heading == nil)
            local ok, message = pcall(vi.invoke, "NOT_A_NATIVE")
            assert(not ok and message == "unknown native NOT_A_NATIVE", message)
            ok, message = pcall(vi.invoke, "GET_ENTITY_HEADING", vi.player_ped())
            assert(not ok and message:find("not available on this build", 1, true), message)
            ok, message = pcall(vi.invoke, 0x1234)
            assert(not ok and message:find("unknown native hash", 1, true), message)
            ok, message = pcall(vi.invoke, {})
            assert(not ok and message:find("needs a native name or hash", 1, true), message)

            -- The same native four ways.
            local ped = vi.player_ped()
            local x = vi.natives.GET_ENTITY_COORDS(ped)
            assert(vi.get_entity_coords(ped) == x and vi.invoke("GET_ENTITY_COORDS", ped) == x)
            assert(vi.invoke(0x6C660BB25792A0F9, ped) == x)
            assert(vi.invoke("0x6C660BB25792A0F9", ped) == x)
            -- A name with a leading underscore also answers without it.
            assert(vi.natives.GET_PERSCHAR_OUTFIT == vi.natives._GET_PERSCHAR_OUTFIT)
            assert(vi.get_perschar_outfit(vi.character) == 12)
            assert(vi.signature("SET_ENTITY_COORDS") == "SET_ENTITY_COORDS(entity, vector)")
            assert(vi.signature("GET_ENTITY_COORDS") == "GET_ENTITY_COORDS(entity) -> position")
            assert(vi.signature("GET_MODEL_DIMENSIONS") == "GET_MODEL_DIMENSIONS(hash) -> vector, vector")
            assert(vi.signature("GET_VEHICLE_TRAILER_VEHICLE") == "GET_VEHICLE_TRAILER_VEHICLE(entity) -> boolean, entity or nil")
            assert(vi.signature("DELETE_PED") == "DELETE_PED(entity)")
            assert(vi.signature("NOT_A_NATIVE") == nil)
            assert(vi.signature("IS_PED_BEING_ARRESTED") == "IS_PED_BEING_ARRESTED(entity) -> boolean -- hazard: always returns false")

            -- Wrong arguments name the argument and show the usage.
            ok, message = pcall(vi.natives.GET_ENTITY_COORDS, 42)
            assert(not ok and message:find("argument 1 must be an entity or nil, got integer", 1, true), message)
            ok, message = pcall(vi.natives.GET_SCREEN_COORD_FROM_WORLD_COORD, 1, 2, 3)
            assert(not ok and message:find("takes 1 argument, got 3", 1, true), message)
            ok, message = pcall(vi.natives.GET_SCREEN_COORD_FROM_WORLD_COORD, "here")
            assert(not ok and message:find("argument 1 must be a vec3 (make one with vec3(x, y, z)), got string", 1, true), message)
            ok, message = pcall(vi.natives.IS_MODEL_VALID, 1.5)
            assert(not ok and message:find("must be a model hash or name", 1, true), message)
            ok, message = pcall(vi.natives.GET_PED_IN_VEHICLE_SEAT, ped, 2 ^ 40)
            assert(not ok and message:find("argument 2 must be an integer", 1, true), message)
            ok, message = pcall(vi.natives.GET_ENTITY_COORDS, ped, 0 / 0)
            assert(not ok and message:find("takes 1 argument, got 2", 1, true), message)
            ok, message = pcall(vi.natives.GET_SCREEN_COORD_FROM_WORLD_COORD, vec3(1, 0 / 0, 3))
            assert(not ok and message:find("non-finite", 1, true), message)
            vi.log("absent ok")
        end"#,
    );
    rig.tick();
    assert!(rig.host.logged("m: absent ok"), "{:?}", rig.host.lines());
    // The refused calls never reached the game.
    assert!(rig.game.calls_to(Native::GetEntityHeading).is_empty());
    assert!(rig.game.calls_to(Native::IsModelValid).is_empty());
}

#[test]
fn state_changing_natives_need_the_mutation_setting() {
    let script = r#"return function(vi)
        local ped = vi.player_ped()
        local ok, message = pcall(vi.natives.SET_ENTITY_HEALTH, ped, 200)
        vi.log(string.format("mutation=%s ok=%s message=%s", tostring(vi.mutation), tostring(ok), tostring(message)))
        ok, message = pcall(vi.invoke, "SET_ENTITY_HEALTH", ped, 199)
        vi.log("invoke ok=" .. tostring(ok))
    end"#;

    let mut refused = Rig::new("mutation-off");
    refused.add("m", script);
    refused.tick();
    assert!(
        refused.host.logged(
            "mutation=false ok=false message=SET_ENTITY_HEALTH changes the game and changes are off; start the runtime with VI_COMPANION_MUTATION=1"
        ),
        "{:?}",
        refused.host.lines()
    );
    assert!(refused.host.logged("invoke ok=false"));
    assert!(refused.game.calls_to(Native::SetEntityHealth).is_empty());
    assert_eq!(refused.game.health, 150);

    let mut allowed = Rig::new("mutation-on").mutation();
    allowed.add("m", script);
    allowed.tick();
    assert!(allowed.host.logged("mutation=true ok=true"));
    assert!(allowed.host.logged("invoke ok=true"));
    assert_eq!(allowed.game.health, 199);
}

/// The real backend, over a wrapper caller that answers GET_GAME_TIMER.
struct TimerOnly;

impl WrapperInvoker for TimerOnly {
    fn call(
        &mut self,
        rva: u32,
        _args: &mut [u64; scarlett::ARG_CELLS],
        results: &mut [u64; scarlett::RESULT_CELLS],
    ) -> Result<(), NativeError> {
        if rva == scarlett::spec(Native::GetGameTimer).unwrap().rva {
            results[0] = 4321;
        }
        Ok(())
    }
}

#[test]
fn the_real_backend_refuses_changes_and_hides_unverified_natives() {
    let mut rig = Rig::new("scarlett");
    rig.add(
        "m",
        r#"return function(vi)
            assert(vi.natives.GET_GAME_TIMER() == 4321 and vi.get_game_timer() == 4321)
            -- Not verified in this process: absent.
            assert(vi.natives.GET_ENTITY_COORDS == nil and vi.player_ped() == nil)
            local ok, message = pcall(vi.natives.SET_ENTITY_HEALTH, nil, 100)
            assert(not ok and message:find("VI_COMPANION_MUTATION=1", 1, true), message)
            vi.log("backend ok")
        end"#,
    );
    let verified = vec![Native::GetGameTimer, Native::SetEntityHealth];
    let mut backend = ScarlettBackend::new(TimerOnly, verified, MutationPolicy::Deny);
    rig.engine.tick(
        &mut NativeContext::new(&mut backend),
        &rig.host,
        Tick {
            game_timer: 1,
            sequence: 1,
        },
    );
    assert!(rig.host.logged("m: backend ok"), "{:?}", rig.host.lines());
    assert_eq!(rig.events_named("start")[0]["callable_natives"], 1);
}

// --- Hot reload --------------------------------------------------------------

// --- Several files -----------------------------------------------------------

#[test]
fn require_loads_the_mods_own_files_once() {
    let mut rig = Rig::new("require");
    rig.add(
        "multi",
        r#"
        local util = require("lib.util")
        local again = require("lib.util")
        assert(util == again, "a module runs once")
        local config = require("config")
        assert(require("lib") == "lib/init.lua")
        local ok, message = pcall(require, "missing")
        assert(not ok and message:find("multi has no missing.lua or missing/init.lua", 1, true), message)
        ok, message = pcall(require, "../escape")
        assert(not ok and message:find("folder and file names joined by dots", 1, true), message)
        ok, message = pcall(require, "loop.a")
        assert(not ok and message:find("circular", 1, true), message)
        return function(vi)
            vi.log(util.greet(config.name) .. " " .. util.loads)
            util.explode()
        end
        "#,
    );
    let folder = rig.dir.path().join("multi");
    std::fs::create_dir_all(folder.join("lib")).unwrap();
    std::fs::create_dir_all(folder.join("loop")).unwrap();
    let write = |path: &str, text: &str| std::fs::write(folder.join(path), text).unwrap();
    write(
        "lib/util.lua",
        "local M = { loads = 0 }\nM.loads = M.loads + 1\nfunction M.greet(name) return 'hi ' .. name end\nfunction M.explode()\n  error('boom')\nend\nreturn M\n",
    );
    write("lib/init.lua", "return 'lib/init.lua'");
    write("config.lua", "return { name = 'there' }");
    write("loop/a.lua", "return require('loop.b')");
    write("loop/b.lua", "return require('loop.a')");
    rig.tick();
    assert!(
        rig.host.logged("multi: hi there 1"),
        "{:?}",
        rig.host.lines()
    );
    // An error in a module names that file and line.
    assert!(
        rig.host.logged("multi: error: multi/lib/util.lua:5: boom"),
        "{:?}",
        rig.host.lines()
    );

    // Editing a module reloads the mod.
    write("config.lua", "return { name = 'again, after an edit' }");
    rig.rescan();
    rig.tick();
    assert!(rig.host.logged("multi: files changed, reloading"));
    assert!(rig.host.logged("multi: hi again, after an edit 1"));
}

#[test]
fn require_works_inside_a_package_zip() {
    let mut rig = Rig::new("require-zip");
    let zip = zip_bytes(&[
        ("mod.json", manifest("zipped", "lua").as_bytes()),
        (
            "mod.lua",
            b"local m = require('parts.math') return function(vi) vi.log('sum ' .. m.add(2, 3)) end",
        ),
        (
            "parts/math.lua",
            b"return { add = function(a, b) return a + b end }",
        ),
    ]);
    std::fs::write(rig.dir.path().join("zipped.zip"), zip).unwrap();
    rig.tick();
    assert!(rig.host.logged("zipped: sum 5"), "{:?}", rig.host.lines());
}

#[test]
fn changed_files_are_reloaded() {
    let mut rig = Rig::new("reload");
    rig.add("m", "return function(vi) vi.log('version one') end");
    rig.add(
        "steady",
        "local n = 0 return function(vi) n = n + 1 vi.log('steady ' .. n) end",
    );
    rig.tick();
    assert!(rig.host.logged("m: version one"));

    // Nothing changed: nothing reloads, state is kept.
    rig.rescan();
    rig.tick();
    assert!(rig.host.logged("steady: steady 2"));
    assert!(!rig.host.logged("reloading"));

    // A new file body is picked up; the untouched mod keeps its state.
    rig.add("m", "return function(vi) vi.log('the second version') end");
    rig.rescan();
    rig.tick();
    assert!(rig.host.logged("m: files changed, reloading"));
    assert!(rig.host.logged("m: the second version"));
    assert!(rig.host.logged("steady: steady 3"));
    assert_eq!(rig.events_named("reloaded").len(), 1);

    // A half-saved file keeps its last working VM, then the corrected update takes over.
    rig.add("m", "return function(vi) vi.log('broken'");
    rig.rescan();
    rig.tick();
    assert_eq!(rig.state("m"), "running");
    assert_eq!(rig.events_named("reload_kept").len(), 1);
    assert_eq!(
        rig.events_named("log")
            .iter()
            .filter(|event| event["text"] == "the second version")
            .count(),
        2
    );
    rig.add("m", "return function(vi) vi.log('fixed at last') end");
    rig.rescan();
    rig.tick();
    assert_eq!(rig.state("m"), "running");
    assert!(rig.host.logged("m: fixed at last"));

    // A disabled mod comes back when its file changes.
    rig.add("m", "return function(vi) error('always') end");
    rig.rescan();
    rig.ticks(5);
    assert_eq!(rig.state("m"), "disabled");
    rig.add("m", "return function(vi) vi.log('back from disabled') end");
    rig.rescan();
    rig.tick();
    assert_eq!(rig.state("m"), "running");
    assert!(rig.host.logged("m: back from disabled"));

    // A removed mod stops; a new one starts.
    std::fs::remove_dir_all(rig.dir.path().join("m")).unwrap();
    rig.add("newcomer", "return function(vi) vi.log('newcomer ran') end");
    rig.rescan();
    rig.tick();
    assert_eq!(rig.state("m"), "absent");
    assert!(rig.host.logged("m: removed"));
    assert!(rig.host.logged("newcomer: newcomer ran"));
    assert_eq!(rig.events_named("removed").len(), 1);
}

#[test]
fn the_folder_is_polled_about_once_a_second() {
    let mut rig = Rig::with("poll", |config| config.rescan = Duration::from_millis(200));
    rig.add("m", "return function(vi) vi.log('before the change') end");
    rig.tick();
    rig.add(
        "m",
        "return function(vi) vi.log('after the change, reloaded') end",
    );
    // Inside the interval the folder is not read again.
    rig.tick();
    assert!(!rig.host.logged("after the change"));
    std::thread::sleep(Duration::from_millis(250));
    rig.tick();
    assert!(rig.host.logged("m: after the change, reloaded"));
}

#[test]
fn a_changed_zip_is_reloaded() {
    let mut rig = Rig::new("reload-zip");
    let path = rig.dir.path().join("m.zip");
    std::fs::write(
        &path,
        package_zip("m", "lua", "return function(vi) vi.log('zip one') end"),
    )
    .unwrap();
    rig.tick();
    assert!(rig.host.logged("m: zip one"));
    std::fs::write(
        &path,
        package_zip(
            "m",
            "lua",
            "return function(vi) vi.log('zip number two') end",
        ),
    )
    .unwrap();
    rig.rescan();
    rig.tick();
    assert!(rig.host.logged("m: zip number two"));
}

// --- Overlay -----------------------------------------------------------------

/// Bitmap text lines composed the way the engine does.
fn texts(items: &[TextItem]) -> Option<(Picture, i32, i32)> {
    let items: Vec<Item> = items.iter().cloned().map(Item::Text).collect();
    overlay::compose(&items, (1920, 1080), &mut UiFonts::new(None))
}

#[test]
fn text_is_composed_into_one_picture() {
    let items = [
        TextItem::new(100, 50, "AB", [255, 0, 0, 255]),
        TextItem::new(120, 90, "C\n", overlay::rgba(0x00FF0080)),
    ];
    let (picture, x, y) = texts(&items).unwrap();
    // The first line is two characters wide: 2 * 16 + 8 = 40; the second is
    // one (the newline is dropped): 16 + 8 = 24, starting 20 further right.
    assert_eq!((x, y), (100, 50));
    assert_eq!(
        (picture.width(), picture.height()),
        (44, 40 + overlay::LINE_HEIGHT as u32)
    );
    let pixel = |x: u32, y: u32| {
        let at = ((y * picture.width() + x) * 4) as usize;
        &picture.pixels()[at..at + 4]
    };
    // Backing behind the first line; nothing right of it or between lines.
    let backing = pixel(0, 0).to_vec();
    assert_eq!(backing[3], 200);
    assert_eq!(pixel(43, 0), [0, 0, 0, 0]);
    assert_eq!(pixel(0, 30), [0, 0, 0, 0]);
    // Red glyph pixels in the first line, half-transparent green in the second.
    let row = |from: u32, to: u32, colour: [u8; 4]| {
        (from..to).any(|y| (0..picture.width()).any(|x| pixel(x, y) == colour))
    };
    assert!(row(4, 20, [255, 0, 0, 255]));
    assert!(!row(4, 20, [0, 128, 0, 128]));
    assert!(row(44, 60, [0, 128, 0, 128]));
    assert!(texts(&[]).is_none());
    // Positions and lengths are bounded.
    let far = TextItem::new(-5, 99_999, &"x".repeat(1000), [0; 4]);
    assert_eq!(
        (far.x, far.y, far.text.len()),
        (0, overlay::MAX_POSITION, overlay::MAX_CHARS)
    );
}

#[test]
fn overlay_text_is_uploaded_only_when_it_changes() {
    let mut rig = Rig::new("overlay");
    rig.add(
        "a",
        r#"local n = 0
        return function(vi)
            n = n + 1
            if n <= 3 then assert(vi.draw_text(24, 24, "first") == true) end
            if n == 4 then vi.draw_text(24, 24, "second", 0xFF0000FF) end
        end"#,
    );
    rig.add(
        "b",
        r#"local n = 0
        return function(vi)
            n = n + 1
            if n <= 4 then vi.draw_text(24.6, 100, "from b") end
        end"#,
    );
    rig.ticks(3);
    // Three frames of the same text from two mods: one upload, one layer.
    {
        let shows = rig.host.shows.borrow();
        assert_eq!(shows.len(), 1);
        let (layer, picture, x, y) = &shows[0];
        assert_eq!((*layer, *x, *y), (LAYER, 24, 24));
        // "from b" is six characters: 6 * 16 + 8 = 104 wide; the lines span
        // 24 to 100 + 24.
        assert_eq!((picture.width(), picture.height()), (104, 100));
        let expected = texts(&[
            TextItem::new(24, 24, "first", [255; 4]),
            TextItem::new(24, 100, "from b", [255; 4]),
        ])
        .unwrap();
        assert_eq!(*picture, expected.0);
    }
    rig.tick();
    assert_eq!(rig.host.shows.borrow().len(), 2);
    assert_eq!(rig.host.hides.get(), 0);
    // Nothing drawn any more: the layer is hidden once.
    rig.ticks(3);
    assert_eq!(rig.host.shows.borrow().len(), 2);
    assert_eq!(rig.host.hides.get(), 1);
}

#[test]
fn overlay_uploads_are_spaced_out() {
    let mut rig = Rig::with("overlay-pace", |config| {
        config.overlay = Duration::from_secs(3600);
    });
    rig.add(
        "counter",
        "local n = 0 return function(vi) n = n + 1 vi.draw_text(0, 0, 'frame ' .. n) end",
    );
    rig.ticks(10);
    assert_eq!(rig.host.shows.borrow().len(), 1);
}

#[test]
fn without_the_overlay_capability_nothing_is_drawn() {
    let mut rig = Rig::new("no-overlay");
    rig.host.capabilities = 0;
    rig.add(
        "m",
        r#"return function(vi)
            local caps = vi.host.capabilities
            assert(not caps.overlay and not caps.input_capture and not caps.display_size)
            assert(vi.draw_text(0, 0, "unseen") == false)
            assert(vi.capture_keys(vi.keys.F6) == false)
            vi.log("no overlay ok")
        end"#,
    );
    rig.tick();
    assert!(
        rig.host.logged("m: no overlay ok"),
        "{:?}",
        rig.host.lines()
    );
    assert!(rig.host.shows.borrow().is_empty());
    assert!(rig.host.captures.borrow().is_empty());
}

#[test]
fn a_tick_that_fails_draws_nothing_and_text_is_budgeted() {
    let mut rig = Rig::new("overlay-error");
    rig.add(
        "m",
        "return function(vi) vi.draw_text(0, 0, 'half done') error('late') end",
    );
    rig.add(
        "many",
        "return function(vi) for i = 1, 65 do vi.draw_text(0, i, 'x') end end",
    );
    rig.tick();
    assert!(rig.host.shows.borrow().is_empty());
    assert!(rig.host.logged("draw_text budget exceeded (64 per tick)"));
}

// --- Styled drawing ----------------------------------------------------------

/// A police-style HUD built from every styled call: a status panel, a
/// dispatch card above the minimap, key prompts and the menu. It lays out
/// from `vi.display_size()`, so it works at any resolution.
const POLICE_HUD: &str = r#"
local function panel(vi, x, y, w, h, s)
  vi.draw_rect(x, y, w, h, 0x3A1C42EC, 0x683264E6, 6 * s)
end

-- Caption at the left, value at the right, on a hairline.
local function row(vi, x, y, w, s, caption, value)
  local _, ch = vi.measure_text(caption, { font = "display", size = 15 * s })
  vi.draw_label(x, y + (34 * s - ch) / 2, caption,
    { font = "display", size = 15 * s, color = 0xFFFFFFA0, tracking = 0.8 * s })
  local _, vh = vi.measure_text(value, { size = 19 * s })
  vi.draw_label(x + w, y + (34 * s - vh) / 2, value,
    { font = "strong", size = 19 * s, align = "right" })
  vi.draw_rect(x, y + 34 * s - 1, w, 1, 0xFFFFFF24)
end

local selected = 2
return function(vi)
  local w, h = vi.display_size()
  w, h = w or 1920, h or 1080
  local s = h / 1080

  -- Status panel, top left.
  local x, y, pw = 48 * s, 48 * s, 360 * s
  panel(vi, x, y, pw, 238 * s, s)
  local inner = pw - 56 * s
  vi.draw_label(x + 28 * s, y + 22 * s, "ON PATROL", { font = "display", size = 38 * s, tracking = 0.4 * s })
  vi.draw_label(x + 28 * s, y + 70 * s, "UNIT 4-ADAM-12  \u{00B7}  VICE CITY PD",
    { font = "display", size = 15 * s, color = 0xF070ACFF, tracking = 0.8 * s })
  vi.draw_rect(x + 28 * s, y + 100 * s, inner, math.max(1, s), 0xFFFFFF66)
  row(vi, x + 28 * s, y + 110 * s, inner, s, "STATUS", "Code 2")
  row(vi, x + 28 * s, y + 144 * s, inner, s, "IN CUSTODY", "1 suspect")
  row(vi, x + 28 * s, y + 178 * s, inner, s, "SHIFT", "01:42:07")

  -- Dispatch card, above the minimap at the bottom left.
  local cw, chh = 400 * s, 132 * s
  local cx, cy = 32 * s, h - 212 * s - chh
  panel(vi, cx, cy, cw, chh, s)
  vi.draw_label(cx + 22 * s, cy + 16 * s, "DISPATCH",
    { font = "display", size = 16 * s, color = 0xF070ACFF, tracking = 1 * s })
  vi.draw_label(cx + cw - 22 * s, cy + 16 * s, "2 MIN AGO",
    { font = "display", size = 16 * s, color = 0xFFFFFF80, tracking = 0.8 * s, align = "right" })
  vi.draw_label(cx + 22 * s, cy + 42 * s, "Shots fired", { font = "strong", size = 23 * s })
  vi.draw_label(cx + 22 * s, cy + 74 * s, "Vespucci Blvd and Palm Ave.", { size = 18 * s, color = 0xFFFFFFE6 })
  vi.draw_label(cx + 22 * s, cy + 98 * s, "All units respond Code 3.", { size = 18 * s, color = 0xFFFFFFE6 })

  -- Key prompts, centred near the bottom.
  local pad = vi.input_device() == "gamepad"
  local prompts = { { "E", "Cuff", "A" }, { "F", "Search", "X" }, { "G", "Release", "Y" } }
  local size, label = 28 * s, { font = "display", size = 24 * s, shadow = true, tracking = 0.5 * s }
  local total = 0
  for i, p in ipairs(prompts) do
    total = total + size + 10 * s + vi.measure_text(p[2]:upper(), label) + (i < #prompts and 36 * s or 0)
  end
  local px, py = (w - total) / 2, h - 132 * s
  for _, p in ipairs(prompts) do
    px = px + vi.draw_keycap(px, py, pad and p[3] or p[1], { size = size, pad = pad }) + 10 * s
    local _, lh = vi.measure_text(p[2], label)
    px = px + vi.draw_label(px, py + (size - lh) / 2, p[2]:upper(), label) + 36 * s
  end

  vi.show_menu("Patrol", selected, { "Request backup", "Run a plate", "Call the coroner", "Issue a citation", "Go off duty" })
end
"#;

/// Every pad glyph, filled and outlined, at three sizes, with labels.
const PAD_GLYPHS: &str = r#"
local names = { "A", "B", "X", "Y", "LB", "RB", "LT", "RT", "START", "BACK", "LS", "RS", "UP", "DOWN", "LEFT", "RIGHT" }
return function(vi)
  local w, h = vi.display_size()
  local s = (h or 1080) / 1080
  vi.draw_rect(40 * s, 380 * s, 1500 * s, 360 * s, 0x3A1C42EC, 0x683264E6, 6 * s)
  local y = 410 * s
  for _, row in ipairs({ { 22, true }, { 28, true }, { 40, true }, { 28, false } }) do
    local size, filled = row[1] * s, row[2]
    local x = 70 * s
    for _, name in ipairs(names) do
      x = x + vi.draw_keycap(x, y, name, { pad = true, size = size, filled = filled }) + 14 * s
    end
    y = y + size + 30 * s
  end
  -- Prompts as a mod would show them over the world.
  local label = { font = "display", size = 24 * s, shadow = true, tracking = 0.5 * s }
  local x, py = 70 * s, 820 * s
  for _, p in ipairs({ { "A", "CUFF" }, { "X", "SEARCH" }, { "Y", "RELEASE" }, { "RB", "NEXT" }, { "LEFT", "BACK" } }) do
    x = x + vi.draw_keycap(x, py, p[1], { pad = true, size = 28 * s }) + 10 * s
    local _, lh = vi.measure_text(p[2], label)
    x = x + vi.draw_label(x, py + (28 * s - lh) / 2, p[2], label) + 36 * s
  end
  vi.show_menu("Patrol", 2, { "Request backup", "Run a plate", "Call the coroner", "Go off duty" })
end
"#;

#[test]
fn styled_drawing_makes_one_picture_in_call_order() {
    let mut rig = Rig::new("styled");
    rig.add(
        "hud",
        r#"return function(vi)
            assert(vi.draw_rect(100, 100, 200, 50, 0x203040FF) == true)
            vi.draw_rect(100, 160, 200, 50, 0xFF0000FF, 0x0000FFFF, 8)
            local w = vi.draw_label(110, 110, "Cuffed", { size = 24, font = "strong" })
            assert(type(w) == "number" and w > 10, w)
            local mw, mh = vi.measure_text("Cuffed", { size = 24, font = "strong" })
            assert(math.abs(mw - w) < 0.001 and mh == 30, mw .. " " .. mh)
            local kw = vi.draw_keycap(250, 300, "E")
            assert(kw >= 22, kw)
            vi.draw_text(400, 400, "bitmap")
        end"#,
    );
    rig.tick();
    assert_eq!(rig.state("hud"), "running", "{:?}", rig.host.lines());
    let shows = rig.host.shows.borrow();
    assert_eq!(shows.len(), 1);
    let (layer, picture, x, y) = &shows[0];
    // The union of what was drawn: the first rectangle's corner to the
    // bitmap line's far corner.
    assert_eq!((*layer, *x, *y), (LAYER, 100, 100));
    let right = 400 + 6 * 16 + 8;
    let bottom = 400 + overlay::LINE_HEIGHT;
    assert_eq!(
        (picture.width(), picture.height()),
        ((right - 100) as u32, (bottom - 100) as u32)
    );
    let pixel = |px: u32, py: u32| {
        let at = ((py * picture.width() + px) * 4) as usize;
        picture.pixels()[at..at + 4].to_vec()
    };
    // The plain rectangle, away from the label.
    assert_eq!(pixel(190, 45), [0x20, 0x30, 0x40, 0xFF]);
    // The gradient runs red to blue, top to bottom.
    let (top, bottom) = (pixel(100, 64), pixel(100, 106));
    assert!(top[0] > 200 && top[2] < 60, "{top:?}");
    assert!(bottom[2] > 200 && bottom[0] < 60, "{bottom:?}");
    // Rounded corners stay clear.
    assert_eq!(pixel(0, 60)[3], 0);
    // Nothing between the rectangles and the bitmap line's backing.
    assert_eq!(pixel(250, 250), [0, 0, 0, 0]);
    // The key cap is white in its middle, where no letter is.
    assert_eq!(pixel(153, 211), [255, 255, 255, 255]);
    // The label's ink sits on the first rectangle: some pixels are light.
    let inked = (10..60)
        .flat_map(|px| (10..40).map(move |py| (px, py)))
        .filter(|&(px, py)| pixel(px, py)[0] > 200)
        .count();
    assert!(inked > 20, "{inked}");
}

#[test]
fn styled_drawing_is_budgeted_and_checked() {
    let mut rig = Rig::new("styled-budget");
    let fails = |call: &str| {
        format!(
            "return function(vi) local ok, err = pcall(function() {call} end) \
             assert(not ok) vi.log('E: ' .. tostring(err)) end"
        )
    };
    rig.add(
        "rects",
        "return function(vi) for i = 1, 129 do vi.draw_rect(0, i, 4, 1, 0xFFFFFFFF) end end",
    );
    rig.add(
        "labels",
        "return function(vi) for i = 1, 60 do vi.draw_label(0, i, 'x') end \
         for i = 1, 37 do vi.draw_keycap(0, i, 'K') end end",
    );
    rig.add("long", &fails("vi.draw_label(0, 0, string.rep('a', 201))"));
    rig.add("control", &fails("vi.draw_label(0, 0, 'two\\nlines')"));
    rig.add("small", &fails("vi.draw_label(0, 0, 'x', { size = 5 })"));
    rig.add("big", &fails("vi.measure_text('x', { size = 161 })"));
    rig.add(
        "font",
        &fails("vi.draw_label(0, 0, 'x', { font = 'comic' })"),
    );
    rig.add(
        "align",
        &fails("vi.draw_label(0, 0, 'x', { align = 'middle' })"),
    );
    rig.add("opts", &fails("vi.draw_label(0, 0, 'x', 12)"));
    rig.add("colour", &fails("vi.draw_rect(0, 0, 1, 1, 'red')"));
    rig.add(
        "filled",
        &fails("vi.draw_keycap(0, 0, 'E', { filled = 1 })"),
    );
    rig.add(
        "fine",
        "return function(vi) vi.draw_label(0, 0, string.rep('a', 200), { size = 6 }) \
         vi.draw_label(-50, 99999, 'far', { size = 160, align = 'center' }) end",
    );
    rig.tick();
    assert!(rig.host.logged("draw_rect budget exceeded (128 per tick)"));
    assert!(
        rig.host
            .logged("draw_label and draw_keycap budget exceeded (96 per tick)")
    );
    assert!(rig.host.logged("long: E: ") && rig.host.logged("at most 200 printable characters"));
    assert_eq!(rig.host.count("at most 200 printable characters"), 2);
    assert_eq!(rig.host.count("size is 6 to 160 pixels"), 2);
    assert!(
        rig.host
            .logged(r#"font is "display", "body" or "strong", not "comic""#)
    );
    assert!(
        rig.host
            .logged(r#"align is "left", "center" or "right", not "middle""#)
    );
    assert!(
        rig.host
            .logged("draw_label options are a table, got integer")
    );
    assert!(rig.host.logged("the colour is a number such as 0xFFFFFFFF"));
    assert!(rig.host.logged("filled is true or false"));
    assert_eq!(rig.state("fine"), "running");
    // The two over-budget mods drew nothing; the rest made one picture,
    // with positions clamped to the overlay's square.
    let shows = rig.host.shows.borrow();
    assert_eq!(shows.len(), 1);
    let (_, picture, x, y) = &shows[0];
    assert_eq!((*x, *y), (0, 0));
    assert!(picture.height() as i32 > overlay::MAX_POSITION);
    assert!(picture.height() <= Picture::MAX_SIDE);
}

#[test]
fn measure_text_is_sane_and_works_outside_a_tick() {
    let mut rig = Rig::new("measure");
    rig.add(
        "m",
        r#"
        -- At load time, before any tick.
        local w1, h1 = vi.measure_text("Suspect")
        local w2 = vi.measure_text("Suspect", { size = 44 })
        local w3 = vi.measure_text("Suspect", { tracking = 2 })
        local wd = vi.measure_text("SUSPECT", { font = "display" })
        local we = vi.measure_text("")
        assert(w1 > 20 and w1 < 200, w1)
        assert(h1 == 28, h1)
        assert(math.abs(w2 - 2 * w1) < 1, w2 .. " " .. w1)
        assert(math.abs(w3 - (w1 + 12)) < 0.01, w3)
        assert(we == 0, we)
        local wr = vi.draw_label(500, 0, "Suspect", { align = "right" })
        assert(wr == w1)
        vi.log(string.format("measured %.1f %.1f %d", w1, wd, h1))
        return function(vi) end
        "#,
    );
    rig.tick();
    assert_eq!(rig.state("m"), "running", "{:?}", rig.host.lines());
    assert!(rig.host.logged("measured "));
}

#[test]
fn without_fonts_labels_use_the_bitmap_font_and_say_so_once() {
    let mut rig = Rig::with("no-fonts", |config| {
        config.fonts = Some(PathBuf::from("no such fonts folder"));
    });
    rig.add(
        "m",
        r#"return function(vi)
            local w, h = vi.measure_text("ab", { size = 20 })
            -- 8x8 glyphs at twice their size: 16 pixels a letter.
            assert(w == 32 and h == 25, w .. " " .. h)
            assert(vi.draw_label(10, 10, "ab", { size = 20, shadow = true }) == 32)
            assert(vi.draw_keycap(10, 60, "E", { size = 22 }) == 22)
            vi.show_menu("Fallback", 1, { "One", "Two" })
        end"#,
    );
    rig.ticks(3);
    assert_eq!(rig.state("m"), "running", "{:?}", rig.host.lines());
    assert_eq!(rig.host.count("fonts not loaded"), 1);
    assert!(rig.host.logged("labels use the 8x8 bitmap font"));
    assert_eq!(rig.events_named("fonts").len(), 1);
    let shows = rig.host.shows.borrow();
    assert_eq!(shows.len(), 1);
    // The label at the top left and the menu at the top right of 1920.
    assert_eq!((shows[0].2, shows[0].3), (8, 6));
    assert_eq!(shows[0].1.width() as i32, 1920 - 64 - 8);
}

#[test]
fn show_menu_is_drawn_in_the_menu_style_at_the_top_right() {
    let mut rig = Rig::new("styled-menu");
    rig.add(
        "a",
        r#"return function(vi) vi.show_menu("First", 2, { "One", "Two", "Three" }) end"#,
    );
    rig.add(
        "b",
        r#"return function(vi) vi.show_menu("Second", 1, { "Only" }) end"#,
    );
    rig.ticks(2);
    let shows = rig.host.shows.borrow();
    assert_eq!(shows.len(), 1);
    let (_, picture, x, y) = &shows[0];
    // 560 wide, 64 from the right edge, from 112 down; the second menu
    // below the first.
    assert_eq!((*x, *y, picture.width()), (1920 - 64 - 560, 112, 560));
    let first = 28 + 30 + 28 + 1 + 3 * 44 + 16 + 34 + 28;
    let second = first - 2 * 44;
    assert_eq!(picture.height(), (first + 16 + second) as u32);
    let pixel = |px: u32, py: u32| {
        let at = ((py * picture.width() + px) * 4) as usize;
        picture.pixels()[at..at + 4].to_vec()
    };
    // The panel's plum at its top left, inside the rounded corner.
    let plum = pixel(10, 10);
    assert!(plum[3] > 200 && plum[2] > plum[1], "{plum:?}");
    // The selected (second) row's white gradient, near its left end and
    // past any text.
    let selected_top = 28 + 30 + 28 + 1 + 44;
    let lit = pixel(22, selected_top as u32 + 3);
    assert!(lit[0] > 240 && lit[3] > 240, "{lit:?}");
    // Between the menus nothing is drawn.
    assert_eq!(pixel(280, first as u32 + 8)[3], 0);
    drop(shows);

    // A smaller display scales the menu with it and moves it.
    rig.host.display.set(Some((1280, 720)));
    rig.tick();
    let shows = rig.host.shows.borrow();
    assert_eq!(shows.len(), 2);
    let (_, picture, x, y) = &shows[1];
    assert_eq!((*x, *y, picture.width()), (1280 - 43 - 373, 75, 373));
}

#[test]
fn police_hud_example_draws_every_kind() {
    let mut rig = Rig::new("police-hud");
    rig.add("police-hud", POLICE_HUD);
    rig.ticks(3);
    assert_eq!(rig.state("police-hud"), "running", "{:?}", rig.host.lines());
    let shows = rig.host.shows.borrow();
    assert_eq!(shows.len(), 1);
    let (_, picture, x, y) = &shows[0];
    // From the dispatch card's left edge and the status panel's top to
    // the menu's right edge.
    assert_eq!((*x, *y), (32, 48));
    assert_eq!(picture.width(), 1920 - 64 - 32);
    assert!(picture.height() > 800);
}

/// Composes a typical HUD: 12 labels, 10 rectangles and 3 key caps in a
/// 600 x 400 box, as a mod redraws it when a number changes. Run in
/// release for a meaningful time:
/// `cargo test --release -p palmhook-lua-mod compose_time -- --ignored --nocapture`
#[test]
#[ignore = "a timing; run in release"]
fn compose_time() {
    use std::time::Instant;

    use overlay::{Align, Fill, Font, Keycap, Label, Style, Writer};

    let mut fonts = UiFonts::new(None);
    let load = Instant::now();
    let loaded = fonts.get().is_some();
    let load = load.elapsed();
    let scene = |fonts: &mut UiFonts, n: u32| -> Vec<Item> {
        let mut writer = Writer(fonts.get());
        let mut items = Vec::new();
        let (x0, y0) = (100.0, 100.0);
        for i in 0..10 {
            let (y, h) = if i == 0 {
                (y0, 400.0)
            } else {
                (y0 + 60.0 + i as f32 * 32.0, 1.0)
            };
            items.push(Item::Rect(Fill {
                x: x0,
                y,
                w: 600.0,
                h,
                color: if i == 0 { 0x3A1C42EC } else { 0xFFFFFF24 },
                bottom: (i == 0).then_some(0x683264E6),
                radius: if i == 0 { 6.0 } else { 0.0 },
            }));
        }
        let texts = [
            ("ON PATROL", Font::Display, 38.0),
            ("UNIT 4-ADAM-12", Font::Display, 15.0),
            ("STATUS", Font::Display, 15.0),
            ("Code 2", Font::Strong, 19.0),
            ("IN CUSTODY", Font::Display, 15.0),
            ("1 suspect", Font::Strong, 19.0),
            ("SHIFT", Font::Display, 15.0),
            ("01:42:00", Font::Strong, 19.0),
            ("DISPATCH", Font::Display, 16.0),
            ("Shots fired", Font::Strong, 23.0),
            ("Vespucci Blvd and Palm Ave.", Font::Body, 18.0),
            ("All units respond Code 3.", Font::Body, 18.0),
        ];
        for (i, (text, font, size)) in texts.iter().enumerate() {
            let text = if i == 7 {
                format!("01:42:{:02}", n % 60)
            } else {
                (*text).to_owned()
            };
            let style = Style {
                size: *size,
                font: *font,
                shadow: i == 0,
                tracking: if *font == Font::Display { 0.6 } else { 0.0 },
                align: Align::Left,
                ..Style::default()
            };
            let (width, _) = overlay::measure(&mut writer, &text, &style);
            items.push(Item::Label(Label {
                left: x0 + 24.0 + (i % 2) as f32 * 300.0,
                top: y0 + 16.0 + (i / 2) as f32 * 32.0,
                text,
                style,
                width,
            }));
        }
        for (i, key) in ["E", "F", "G"].iter().enumerate() {
            let width = overlay::keycap_width(&mut writer, key, 28.0, None);
            items.push(Item::Keycap(Keycap {
                left: x0 + 24.0 + i as f32 * 140.0,
                top: y0 + 350.0,
                text: (*key).to_owned(),
                size: 28.0,
                filled: true,
                width,
                pad: None,
                colors: false,
            }));
        }
        items
    };
    let display = (1920, 1080);
    let first = Instant::now();
    let (picture, ..) = overlay::compose(&scene(&mut fonts, 0), display, &mut fonts).unwrap();
    let first = first.elapsed();
    let runs = 200;
    let mut times = Vec::with_capacity(runs);
    for n in 1..=runs as u32 {
        let items = scene(&mut fonts, n);
        let started = Instant::now();
        std::hint::black_box(overlay::compose(&items, display, &mut fonts));
        times.push(started.elapsed());
    }
    times.sort();
    let mean = times.iter().sum::<Duration>() / runs as u32;
    // Where the time goes, by kind of item (each alone in the same box).
    let items = scene(&mut fonts, 1);
    let corner = Item::Rect(Fill {
        x: 100.0,
        y: 100.0,
        w: 1.0,
        h: 1.0,
        color: 0,
        bottom: None,
        radius: 0.0,
    });
    let far = Item::Rect(Fill {
        x: 699.0,
        y: 499.0,
        w: 1.0,
        h: 1.0,
        color: 0,
        bottom: None,
        radius: 0.0,
    });
    for (kind, keep) in [
        ("empty box", (|_: &Item| false) as fn(&Item) -> bool),
        ("rects", |item| matches!(item, Item::Rect(_))),
        ("labels", |item| matches!(item, Item::Label(_))),
        ("keycaps", |item| matches!(item, Item::Keycap(_))),
    ] {
        let mut part: Vec<Item> = items.iter().filter(|item| keep(item)).cloned().collect();
        part.push(corner.clone());
        part.push(far.clone());
        let started = Instant::now();
        for _ in 0..50 {
            std::hint::black_box(overlay::compose(&part, display, &mut fonts));
        }
        println!("  {kind}: {:?}", started.elapsed() / 50);
    }
    // The 600 x 400 panel alone: tiny-skia's path fill against the row fill.
    {
        use palmhook_ui::{
            paint::{Canvas, fill_round_rect},
            tiny_skia::{Color, GradientStop, Pixmap},
        };
        let (top, bottom) = (
            Color::from_rgba8(58, 28, 66, 236),
            Color::from_rgba8(104, 50, 100, 230),
        );
        let mut pixmap = Pixmap::new(600, 400).unwrap();
        let started = Instant::now();
        for _ in 0..50 {
            Canvas {
                pixmap: &mut pixmap,
                s: 1.0,
            }
            .gradient_rounded(
                0.0,
                0.0,
                600.0,
                400.0,
                6.0,
                vec![GradientStop::new(0.0, top), GradientStop::new(1.0, bottom)],
                true,
            );
        }
        let path = started.elapsed() / 50;
        let started = Instant::now();
        for _ in 0..50 {
            fill_round_rect(
                &mut pixmap,
                0.0,
                0.0,
                600.0,
                400.0,
                6.0,
                &[(0.0, top), (1.0, bottom)],
                true,
            );
        }
        println!(
            "  panel: path fill {path:?}, row fill {:?}",
            started.elapsed() / 50
        );
    }
    // The same HUD with the menu open, which widens the picture to the
    // menu's corner.
    let mut with_menu = items.clone();
    with_menu.push(Item::Menu(
        lua_host::MenuFrame {
            title: "Patrol".into(),
            selected: 1,
            rows: [
                "Request backup",
                "Run a plate",
                "Call the coroner",
                "Go off duty",
            ]
            .map(String::from)
            .to_vec(),
        },
        Device::Keyboard,
    ));
    let (wide, ..) = overlay::compose(&with_menu, display, &mut fonts).unwrap();
    let started = Instant::now();
    for _ in 0..50 {
        std::hint::black_box(overlay::compose(&with_menu, display, &mut fonts));
    }
    println!(
        "  with the menu ({}x{}): {:?}",
        wide.width(),
        wide.height(),
        started.elapsed() / 50
    );
    println!(
        "compose {}x{} with fonts={loaded}: font load {load:?}, first {first:?}, \
         then mean {mean:?}, median {:?}, max {:?} over {runs}",
        picture.width(),
        picture.height(),
        times[runs / 2],
        times[runs - 1],
    );
}

/// Draws the police HUD over a background to PNG files for review:
/// `PALMHOOK_LUA_UI_PREVIEW=<out dir>` and, optionally,
/// `PALMHOOK_LUA_UI_BACKGROUND=<a 16:9 PNG>` (a screenshot of your own; it
/// never leaves your computer).
#[test]
fn hud_preview() {
    use palmhook_ui::tiny_skia::{
        Color, FilterQuality, GradientStop, IntSize, LinearGradient, Paint, Pixmap, PixmapPaint,
        Point, Rect, SpreadMode, Transform,
    };

    let Some(out) = std::env::var_os("PALMHOOK_LUA_UI_PREVIEW") else {
        return;
    };
    let out = PathBuf::from(out);
    std::fs::create_dir_all(&out).unwrap();
    let background =
        std::env::var_os("PALMHOOK_LUA_UI_BACKGROUND").and_then(|path| Pixmap::load_png(path).ok());
    let frame = |w: u32, h: u32| {
        let mut pixmap = Pixmap::new(w, h).unwrap();
        match &background {
            Some(bg) => pixmap.draw_pixmap(
                0,
                0,
                bg.as_ref(),
                &PixmapPaint {
                    quality: FilterQuality::Bicubic,
                    ..PixmapPaint::default()
                },
                Transform::from_scale(w as f32 / bg.width() as f32, h as f32 / bg.height() as f32),
                None,
            ),
            None => {
                // A stand-in world: sky, a bright street and a dark verge.
                let shader = LinearGradient::new(
                    Point::from_xy(0.0, 0.0),
                    Point::from_xy(0.0, h as f32),
                    vec![
                        GradientStop::new(0.0, Color::from_rgba8(96, 132, 170, 255)),
                        GradientStop::new(0.45, Color::from_rgba8(206, 196, 180, 255)),
                        GradientStop::new(0.7, Color::from_rgba8(150, 140, 120, 255)),
                        GradientStop::new(1.0, Color::from_rgba8(40, 44, 40, 255)),
                    ],
                    SpreadMode::Pad,
                    Transform::identity(),
                )
                .unwrap();
                let paint = Paint {
                    shader,
                    ..Paint::default()
                };
                pixmap.fill_rect(
                    Rect::from_xywh(0.0, 0.0, w as f32, h as f32).unwrap(),
                    &paint,
                    Transform::identity(),
                    None,
                );
            }
        }
        pixmap
    };
    let render_mod =
        |name: &str, display: (u32, u32), fonts: Option<PathBuf>, lua: &str, gamepad: bool| {
            let mut rig = Rig::with(&format!("preview-{name}"), |config| {
                config.fonts = fonts;
            });
            rig.host.display.set(Some(display));
            rig.add("preview", lua);
            if gamepad {
                rig.pad.set(Reading {
                    buttons: 0,
                    sticks: true,
                });
            }
            rig.ticks(2);
            assert_eq!(rig.state("preview"), "running", "{:?}", rig.host.lines());
            let shows = rig.host.shows.borrow();
            let (_, picture, x, y) = shows.last().unwrap();
            let overlay = Pixmap::from_vec(
                picture.pixels().to_vec(),
                IntSize::from_wh(picture.width(), picture.height()).unwrap(),
            )
            .unwrap();
            let mut shot = frame(display.0, display.1);
            shot.draw_pixmap(
                *x,
                *y,
                overlay.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
            let path = out.join(format!("{name}.png"));
            shot.save_png(&path).unwrap();
            overlay
                .save_png(out.join(format!("{name}-overlay.png")))
                .unwrap();
            println!("wrote {}", path.display());
        };
    let render = |name: &str, display: (u32, u32), fonts: Option<PathBuf>| {
        render_mod(name, display, fonts, POLICE_HUD, false);
    };
    render_mod("hud-1080p-gamepad", (1920, 1080), None, POLICE_HUD, true);
    render_mod("hud-720p-gamepad", (1280, 720), None, POLICE_HUD, true);
    render_mod("pad-glyphs-1080p", (1920, 1080), None, PAD_GLYPHS, true);
    render_mod(
        "pad-glyphs-no-fonts",
        (1920, 1080),
        Some(PathBuf::from("no such fonts folder")),
        PAD_GLYPHS,
        true,
    );
    render("hud-1080p", (1920, 1080), None);
    render("hud-720p", (1280, 720), None);
    render(
        "hud-1080p-no-fonts",
        (1920, 1080),
        Some(PathBuf::from("no such fonts folder")),
    );
}

// --- Keys, timers, host ---------------------------------------------------------

#[test]
fn keys_are_read_as_held_and_as_presses() {
    let mut rig = Rig::new("keys");
    rig.add(
        "m",
        r#"return function(vi)
            assert(vi.keys.F6 == 0x75 and vi.keys.A == 0x41 and vi.keys["1"] == 0x31)
            assert(vi.keys.ENTER == 0x0D and vi.keys.NUMPAD5 == 0x65 and vi.keys.F12 == 0x7B)
            local pressed = vi.key_pressed(vi.keys.F6)
            -- The same answer however often it is asked in a tick.
            assert(pressed == vi.key_pressed(vi.keys.F6))
            vi.log(string.format("down=%s pressed=%s", tostring(vi.key_down(vi.keys.F6)), tostring(pressed)))
            assert(not pcall(vi.key_down, 0) and not pcall(vi.key_down, 255) and not pcall(vi.key_down, "F6"))
        end"#,
    );
    rig.tick();
    rig.press(0x75);
    rig.ticks(2);
    rig.release(0x75);
    rig.tick();
    rig.press(0x75);
    rig.tick();
    let lines: Vec<String> = rig
        .host
        .lines()
        .into_iter()
        .filter(|line| line.contains("down="))
        .collect();
    assert_eq!(
        lines,
        [
            "m: down=false pressed=false",
            "m: down=true pressed=true",
            "m: down=true pressed=false",
            "m: down=false pressed=false",
            "m: down=true pressed=true",
        ]
    );
}

#[test]
fn a_key_held_before_the_mod_first_asks_is_not_a_press() {
    let mut rig = Rig::new("held");
    rig.press(0x75);
    rig.add(
        "m",
        "return function(vi) vi.log('pressed=' .. tostring(vi.key_pressed(0x75))) end",
    );
    rig.ticks(2);
    assert_eq!(rig.host.count("pressed=false"), 2);
}

#[test]
fn captured_keys_follow_what_mods_ask_for_each_tick() {
    let mut rig = Rig::new("capture");
    rig.add(
        "a",
        "local n = 0 return function(vi) n = n + 1 if n <= 2 then assert(vi.capture_keys(0x75, 0x26)) end end",
    );
    rig.add(
        "b",
        "local n = 0 return function(vi) n = n + 1 if n == 2 then vi.capture_keys(0x41) end end",
    );
    rig.ticks(5);
    // Told only when the set changes, and released when nobody asks.
    assert_eq!(
        *rig.host.captures.borrow(),
        [vec![0x26, 0x75], vec![0x26, 0x41, 0x75], vec![]]
    );
}

// --- Controllers -------------------------------------------------------------

#[test]
fn pad_buttons_are_read_as_held_and_as_presses() {
    let mut rig = Rig::new("pad");
    rig.add(
        "m",
        r#"return function(vi)
            assert(vi.pad.A == 0x1000 and vi.pad.B == 0x2000 and vi.pad.RB == 0x200 and vi.pad.UP == 1)
            assert(vi.pad.START == 0x10 and vi.pad.BACK == 0x20 and vi.pad.LT == 0x10000 and vi.pad.RT == 0x20000)
            local pressed = vi.pad_pressed(vi.pad.A)
            assert(pressed == vi.pad_pressed("a") and pressed == vi.pad_pressed(0x1000.0))
            vi.log(string.format("A down=%s pressed=%s combo=%s held=%s device=%s",
                tostring(vi.pad_down(vi.pad.A)), tostring(pressed),
                tostring(vi.pad_pressed(vi.pad.RB | vi.pad.LEFT)), tostring(vi.pad_down("RB + left")),
                vi.input_device()))
            for _, bad in ipairs({ "Z", "", 0, 0x400, 0x40000, -1, true }) do
                local ok, err = pcall(vi.pad_down, bad)
                assert(not ok and err:find("a pad button is"), tostring(bad))
            end
        end"#,
    );
    rig.tick();
    rig.hold(pad::A);
    rig.ticks(2);
    rig.hold(0);
    rig.tick();
    rig.hold(pad::RB);
    rig.tick();
    rig.hold(pad::RB | pad::LEFT);
    rig.ticks(2);
    rig.hold(0);
    rig.press(0x57);
    rig.tick();
    let lines: Vec<String> = rig
        .host
        .lines()
        .into_iter()
        .filter(|line| line.contains("down="))
        .collect();
    assert_eq!(
        lines,
        [
            "m: A down=false pressed=false combo=false held=false device=keyboard",
            "m: A down=true pressed=true combo=false held=false device=gamepad",
            "m: A down=true pressed=false combo=false held=false device=gamepad",
            "m: A down=false pressed=false combo=false held=false device=gamepad",
            "m: A down=false pressed=false combo=false held=false device=gamepad",
            "m: A down=false pressed=false combo=true held=true device=gamepad",
            "m: A down=false pressed=false combo=false held=true device=gamepad",
            "m: A down=false pressed=false combo=false held=false device=keyboard",
        ]
    );
    assert_eq!(rig.state("m"), "running", "{:?}", rig.host.lines());
}

#[test]
fn a_pad_button_held_when_the_host_starts_is_not_a_press() {
    let mut rig = Rig::new("pad-held");
    rig.hold(pad::A);
    rig.add(
        "m",
        "return function(vi) vi.log('pressed=' .. tostring(vi.pad_pressed('A')) .. ' ' .. vi.input_device()) end",
    );
    rig.ticks(2);
    assert_eq!(rig.host.count("pressed=false keyboard"), 2);
}

#[test]
fn captured_pad_buttons_merge_with_keys_into_one_call() {
    let mut rig = Rig::new("pad-capture");
    rig.add(
        "a",
        r#"local n = 0 return function(vi)
            n = n + 1
            if n <= 4 then
                vi.capture_keys(0x75)
                -- Triggers cannot be kept from the game and are left out.
                assert(vi.capture_pad(vi.pad.A, "RB+LEFT", vi.pad.LT) == true)
            end
            if n == 5 then vi.capture_keys(0x75) end
        end"#,
    );
    rig.add(
        "b",
        "local n = 0 return function(vi) n = n + 1 if n == 2 then vi.capture_pad('Y') end end",
    );
    rig.ticks(6);
    let a_rb_left = (pad::A | pad::RB | pad::LEFT) as u16;
    // Told only when keys or buttons change; a change of buttons alone is a change.
    assert_eq!(
        *rig.host.captures.borrow(),
        [vec![0x75], vec![0x75], vec![0x75], vec![0x75], vec![]]
    );
    assert_eq!(
        *rig.host.pad_captures.borrow(),
        [a_rb_left, a_rb_left | pad::Y as u16, a_rb_left, 0, 0]
    );
}

/// A menu mod that logs every input it gets.
const PAD_MENU: &str = r#"
local open, selected = true, 1
return function(vi)
  local input = vi.menu_input
  if input then vi.log("input=" .. input) end
  if input == "toggle" then open = not open end
  if not open then return end
  if input == "down" then selected = selected % 3 + 1 end
  if input == "up" then selected = (selected - 2) % 3 + 1 end
  vi.show_menu("Pad", selected, { "One", "Two", "Three" })
end
"#;

fn inputs(rig: &Rig) -> Vec<String> {
    rig.host
        .lines()
        .into_iter()
        .filter_map(|line| line.strip_prefix("m: input=").map(str::to_owned))
        .collect()
}

/// Hold `buttons` for one tick, then nothing for one.
fn tap_pad(rig: &mut Rig, buttons: u32) {
    rig.hold(buttons);
    rig.tick();
    rig.hold(0);
    rig.tick();
}

#[test]
fn lua_menus_are_navigated_and_toggled_by_pad() {
    let mut rig = Rig::new("pad-menu");
    rig.add("m", PAD_MENU);
    rig.ticks(2);
    // While a menu is up, up, down, A and B are kept from the game.
    assert_eq!(
        *rig.host.pad_captures.borrow().last().unwrap(),
        pad::MENU as u16
    );
    assert_eq!(
        *rig.host.captures.borrow().last().unwrap(),
        [0x08, 0x0D, 0x26, 0x28]
    );

    rig.hold(pad::DOWN);
    rig.ticks(3);
    rig.hold(0);
    rig.tick();
    tap_pad(&mut rig, pad::UP);
    tap_pad(&mut rig, pad::A);
    tap_pad(&mut rig, pad::B);
    // RB alone does nothing; RB + D-pad left toggles.
    rig.hold(pad::RB);
    rig.tick();
    rig.hold(pad::RB | pad::LEFT);
    rig.ticks(2);
    assert_eq!(inputs(&rig), ["down", "up", "select", "back", "toggle"]);
    rig.hold(0);
    rig.tick();
    assert_eq!(*rig.host.pad_captures.borrow().last().unwrap(), 0);
    assert!(rig.host.captures.borrow().last().unwrap().is_empty());

    // Closed, navigation goes to the game; the combination opens it again.
    tap_pad(&mut rig, pad::DOWN);
    tap_pad(&mut rig, pad::A);
    assert_eq!(inputs(&rig).len(), 5);
    rig.hold(pad::RB);
    rig.tick();
    tap_pad(&mut rig, pad::RB | pad::LEFT);
    assert_eq!(inputs(&rig)[5..], ["toggle"]);
    assert_eq!(
        *rig.host.pad_captures.borrow().last().unwrap(),
        pad::MENU as u16
    );
    // The mod menu's RB + D-pad right is not the Lua menu's.
    rig.hold(pad::RB);
    rig.tick();
    tap_pad(&mut rig, pad::RB | pad::RIGHT);
    assert_eq!(inputs(&rig).len(), 6);
    assert_eq!(rig.state("m"), "running");
}

#[test]
fn the_button_that_completes_the_pad_combination_is_not_navigation() {
    let mut rig = Rig::with("pad-combo", |config| config.menu_pad = pad::RB | pad::A);
    rig.add("m", PAD_MENU);
    rig.ticks(2);
    // RB + A closes without selecting.
    rig.hold(pad::RB);
    rig.tick();
    rig.hold(pad::RB | pad::A);
    rig.tick();
    assert_eq!(inputs(&rig), ["toggle"]);
    // And opens again; A still held on the next tick is no select.
    rig.hold(pad::RB);
    rig.tick();
    rig.hold(pad::RB | pad::A);
    rig.ticks(3);
    assert_eq!(inputs(&rig), ["toggle", "toggle"]);
    rig.hold(0);
    rig.tick();
    tap_pad(&mut rig, pad::A);
    assert_eq!(inputs(&rig), ["toggle", "toggle", "select"]);

    // Without a combination the pad does not toggle; the key still does.
    let mut rig = Rig::with("pad-combo-off", |config| config.menu_pad = 0);
    rig.add("m", PAD_MENU);
    rig.ticks(2);
    tap_pad(&mut rig, pad::RB | pad::LEFT);
    rig.press(0x76);
    rig.tick();
    assert_eq!(inputs(&rig), ["toggle"]);
}

#[test]
fn the_menu_footer_shows_the_buttons_of_the_device_used_last() {
    let mut rig = Rig::new("pad-footer");
    rig.add("m", PAD_MENU);
    let frame = lua_host::MenuFrame {
        title: "Pad".into(),
        selected: 0,
        rows: ["One", "Two", "Three"].map(String::from).to_vec(),
    };
    let expected = |device| {
        overlay::compose(
            &[Item::Menu(frame.clone(), device)],
            (1920, 1080),
            &mut UiFonts::new(None),
        )
        .unwrap()
        .0
    };
    let (keyboard, gamepad) = (expected(Device::Keyboard), expected(Device::Gamepad));
    assert!(keyboard != gamepad);
    rig.tick();
    assert!(rig.host.shows.borrow().last().unwrap().1 == keyboard);
    // A stick leaving its dead zone switches the prompts, with no menu input.
    rig.pad.set(Reading {
        buttons: 0,
        sticks: true,
    });
    rig.tick();
    assert!(rig.host.shows.borrow().last().unwrap().1 == gamepad);
    assert_eq!(rig.host.shows.borrow().len(), 2);
    // Any key switches back.
    rig.press(b'W');
    rig.tick();
    assert!(rig.host.shows.borrow().last().unwrap().1 == keyboard);
    assert!(inputs(&rig).is_empty());

    // The footer's right end: the B button, a white disc like the game's own
    // prompts, at the bottom right.
    let picture = &gamepad;
    let pixel = |px: u32, py: u32| {
        let at = ((py * picture.width() + px) * 4) as usize;
        picture.pixels()[at..at + 4].to_vec()
    };
    let foot_mid = picture.height() - 28 - 17;
    let white = pixel(picture.width() - 28 - 4, foot_mid);
    assert!(
        white[0] > 200 && white[1] > 200 && white[2] > 200,
        "{white:?}"
    );
}

#[test]
fn pad_key_caps_draw_controller_glyphs() {
    let mut rig = Rig::new("pad-caps");
    rig.add(
        "m",
        r#"return function(vi)
            assert(vi.draw_keycap(10, 10, "A", { pad = true, size = 40, colors = true }) == 40)
            assert(vi.draw_keycap(60, 10, vi.pad.UP, { pad = true, size = 40 }) == 40)
            local lb = vi.draw_keycap(110, 10, "lb", { pad = true, size = 40 })
            assert(lb > 50 and lb < 80, lb)
            assert(vi.draw_keycap(200, 10, "Y", { pad = true, size = 40, filled = false, colors = true }) == 40)
            vi.draw_keycap(300, 10, "B", { pad = true, size = 40 })
            -- Without pad = true a number is the key's text.
            assert(vi.draw_keycap(250, 10, 5) >= 22)
            for _, bad in ipairs({ "A+B", "Q", vi.pad.RB | vi.pad.LEFT }) do
                local ok, err = pcall(vi.draw_keycap, 0, 0, bad, { pad = true })
                assert(not ok and (err:find("one button") or err:find("a pad button")), tostring(bad))
            end
            assert(not pcall(vi.draw_keycap, 0, 0, "A", { pad = "yes" }))
            assert(not pcall(vi.draw_keycap, 0, 0, {}))
        end"#,
    );
    rig.ticks(2);
    assert_eq!(rig.state("m"), "running", "{:?}", rig.host.lines());
    let shows = rig.host.shows.borrow();
    let (_, picture, x, y) = shows.last().unwrap();
    let pixel = |px: i32, py: i32| {
        let at = (((py - y) * picture.width() as i32 + (px - x)) * 4) as usize;
        picture.pixels()[at..at + 4].to_vec()
    };
    // The default face style is the game's: a white disc (B at x 300).
    let white = pixel(306, 30);
    assert!(
        white[0] > 220 && white[1] > 220 && white[2] > 220,
        "{white:?}"
    );
    // A: a green disc with colors = true; its letter is white.
    let green = pixel(16, 30);
    assert!(
        green[1] > 140 && green[0] < 120 && green[2] < 100,
        "{green:?}"
    );
    // The D-pad's up arm is lit and its down arm is not.
    let up = pixel(80, 20);
    let down = pixel(80, 44);
    assert!(up[0] > 220 && up[3] > 220, "{up:?}");
    assert!(down[0] < 80 && down[3] > 150, "{down:?}");
    // The outlined Y: a dark middle with a yellow ring.
    let ring = pixel(201, 30);
    assert!(ring[0] > 150 && ring[1] > 100 && ring[2] < 80, "{ring:?}");
}

#[test]
fn timers_run_on_game_time() {
    let mut rig = Rig::new("timers");
    // Registered while loading, with no tick function at all.
    rig.add(
        "top",
        "local n = 0 vi.every(100, function(vi) n = n + 1 vi.log('fired ' .. n .. ' at ' .. vi.game_timer()) end)",
    );
    // Registered in a tick, then cancelled from inside its own callback.
    rig.add(
        "once",
        r#"local timer
        return function(vi)
            if not timer then
                timer = vi.every(0, function(vi) vi.log("once only") vi.cancel(timer) end)
            end
        end"#,
    );
    rig.add(
        "bad",
        "return function(vi) vi.log(tostring(pcall(vi.every, 'soon', print))) end",
    );
    // 33 ms a tick: the first tick starts the clock at 33; 100 ms later is
    // tick 5 (165), then tick 9 (297).
    rig.ticks(9);
    let fired: Vec<String> = rig
        .host
        .lines()
        .into_iter()
        .filter(|line| line.starts_with("top: fired"))
        .collect();
    assert_eq!(fired, ["top: fired 1 at 165", "top: fired 2 at 297"]);
    assert_eq!(rig.host.count("once: once only"), 1);
    assert!(rig.host.logged("bad: false"));
    assert_eq!(rig.state("top"), "running");
}

#[test]
fn the_host_and_display_are_described() {
    let mut rig = Rig::new("host").mutation();
    rig.add(
        "m",
        r#"return function(vi)
            local host = vi.host
            assert(host.name == "FakeRuntime" and host.version == "9.9")
            assert(host.capability_bits == 7 and host.capabilities.overlay and host.capabilities.input_capture)
            assert(host.verified_natives > 1000)
            assert(vi.mutation == true and type(vi.version) == "string")
            local width, height = vi.display_size()
            assert(width == 1920 and height == 1080)
            assert(vi.joaat("adder") == 0xB779A091 and vi.joaat("ADDER") == vi.joaat("adder"))
            assert(vi.game_timer() == 33)
            vi.log("host ok")
        end"#,
    );
    rig.tick();
    assert!(rig.host.logged("m: host ok"), "{:?}", rig.host.lines());
}

// --- Receipt -----------------------------------------------------------------

#[test]
fn the_receipt_records_loads_errors_and_counts() {
    let mut rig = Rig::new("receipt");
    rig.add(
        "good",
        "return function(vi) vi.natives.GET_GAME_TIMER() vi.natives.GET_FRAME_TIME() vi.log('line') end",
    );
    rig.add(
        "bad",
        "return function(vi) vi.player_ped() error('boom') end",
    );
    rig.add("typo", "return function(");
    rig.ticks(7);
    rig.engine.shutdown(&rig.host);
    assert!(rig.host.logged("stopped"));

    let events = rig.events();
    let start = &events[0];
    assert_eq!(start["event"], "start");
    assert_eq!(start["host"]["name"], "FakeRuntime");
    assert_eq!(start["mutation"], false);
    assert_eq!(start["catalog_natives"], NATIVES.len());
    assert_eq!(start["budget"]["errors_before_disable"], 5);
    assert!(
        start["dir"]
            .as_str()
            .unwrap()
            .contains("palmhook-lua-test-")
    );
    assert!(events.iter().all(|line| line["ms"].is_u64()));

    let loaded: Vec<_> = rig
        .events_named("loaded")
        .iter()
        .map(|line| line["mod"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(loaded, ["bad", "good"]);
    let load_errors = rig.events_named("load_error");
    assert_eq!(load_errors.len(), 1);
    assert_eq!(load_errors[0]["mod"], "typo");

    let errors = rig.events_named("error");
    assert_eq!(errors.len(), 5);
    assert_eq!(errors[0]["error"], "bad/mod.lua:1: boom");
    assert_eq!(errors[4]["in_a_row"], 5);
    assert_eq!(errors[4]["tick"], 5);
    assert_eq!(rig.events_named("disabled").len(), 1);

    let logs = rig.events_named("log");
    assert_eq!(logs.len(), 7);
    assert_eq!(
        (&logs[2]["mod"], &logs[2]["text"], &logs[2]["tick"]),
        (&Json::from("good"), &Json::from("line"), &Json::from(3))
    );

    let last = events.last().unwrap();
    assert_eq!(last["event"], "shutdown");
    assert_eq!(last["tick"], 7);
    let stats = |id: &str| {
        last["mods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["mod"] == id)
            .unwrap()
            .clone()
    };
    let good = stats("good");
    assert_eq!(
        (
            &good["state"],
            &good["ticks"],
            &good["native_calls"],
            &good["errors"],
            &good["logs"]
        ),
        (
            &Json::from("running"),
            &Json::from(7),
            &Json::from(14),
            &Json::from(0),
            &Json::from(7)
        )
    );
    let bad = stats("bad");
    assert_eq!(
        (
            &bad["state"],
            &bad["ticks"],
            &bad["native_calls"],
            &bad["errors"]
        ),
        (
            &Json::from("disabled"),
            &Json::from(5),
            &Json::from(5),
            &Json::from(5)
        )
    );
    assert_eq!(bad["reason"], "bad/mod.lua:1: boom");
    assert_eq!(stats("typo")["state"], "failed");
}

#[test]
fn counts_are_written_at_intervals() {
    let mut rig = Rig::with("stats", |config| config.stats = Duration::ZERO);
    rig.add("m", "return function(vi) end");
    rig.ticks(3);
    let stats = rig.events_named("stats");
    assert_eq!(stats.len(), 3);
    assert_eq!(stats[2]["mods"][0]["ticks"], 3);
}

// --- The examples ------------------------------------------------------------

#[test]
fn the_lua_template_saves_a_spot_and_shows_the_distance() {
    let mut rig = Rig::new("template");
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("sdk/templates/lua-mod/my-lua-mod");
    let to = rig.dir.path().join("my-lua-mod");
    std::fs::create_dir_all(to.join("lib")).unwrap();
    for name in ["mod.json", "mod.lua", "lib/distance.lua"] {
        std::fs::copy(from.join(name), to.join(name)).unwrap();
    }
    const F5: u8 = 0x74;
    rig.tick();
    assert_eq!(rig.state("my-lua-mod"), "running");
    rig.press(F5);
    rig.tick();
    rig.release(F5);
    rig.tick();
    assert!(
        rig.host
            .logged(r#"my-lua-mod: saved vec3(1.5, -2.5, 3.25) as {"x":1.5,"y":-2.5,"z":3.25}"#),
        "{:?}",
        rig.host.lines()
    );
    // The distance line goes to the overlay.
    assert!(!rig.host.shows.borrow().is_empty());
}

/// Copy an example folder from the repository into the rig.
fn add_example(rig: &Rig, folder: &str, id: &str) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("sdk/examples")
        .join(folder);
    let to = rig.dir.path().join(id);
    std::fs::create_dir_all(&to).unwrap();
    for name in ["mod.json", "mod.lua"] {
        std::fs::copy(from.join(name), to.join(name)).unwrap();
    }
}

#[test]
fn hello_logs_the_position_every_second_and_draws_it() {
    let mut rig = Rig::new("hello");
    add_example(&rig, "lua/hello", "hello");
    // 33 ms a tick: a little over three seconds.
    rig.ticks(100);
    assert_eq!(rig.state("hello"), "running");
    assert_eq!(rig.host.count("hello: X 1.5  Y -2.5  Z 3."), 3);
    let shows = rig.host.shows.borrow();
    assert_eq!(shows.len(), 2);
    assert_eq!((shows[1].2, shows[1].3), (24, 24));
}

#[test]
fn heal_key_heals_on_f6_only_with_mutation() {
    let mut refused = Rig::new("heal-off");
    add_example(&refused, "lua/heal-key", "heal-key");
    refused.tick();
    refused.press(0x75);
    refused.ticks(3);
    assert_eq!(
        refused
            .host
            .count("heal-key: Healing needs VI_COMPANION_MUTATION=1"),
        1
    );
    assert_eq!(refused.game.health, 150);
    assert_eq!(refused.state("heal-key"), "running");

    let mut allowed = Rig::new("heal-on").mutation();
    add_example(&allowed, "lua/heal-key", "heal-key");
    allowed.tick();
    allowed.press(0x75);
    allowed.ticks(3);
    assert_eq!(allowed.host.count("heal-key: Healed to 200"), 1);
    assert_eq!(allowed.game.health, 200);
    assert_eq!(allowed.host.shows.borrow().len(), 1);
}

#[test]
fn speedometer_shows_speed_only_in_a_vehicle() {
    let mut rig = Rig::new("speedometer");
    add_example(&rig, "lua/speedometer", "speedometer");
    rig.ticks(10);
    assert!(rig.host.shows.borrow().is_empty());
    rig.game.in_vehicle = true;
    rig.ticks(10);
    assert_eq!(rig.state("speedometer"), "running");
    {
        let shows = rig.host.shows.borrow();
        assert_eq!(shows.len(), 1);
        // 10 m/s is 36 km/h, drawn near the bottom right of 1920 x 1080.
        let expected = texts(&[TextItem::new(
            1700,
            1000,
            " 36 km/h",
            overlay::rgba(0xFFE060FF),
        )])
        .unwrap();
        assert_eq!(
            (&shows[0].1, shows[0].2, shows[0].3),
            (&expected.0, 1700, 1000)
        );
    }
    assert_eq!(
        rig.game.calls_to(Native::GetEntitySpeed)[0],
        [Value::Entity(VEHICLE)]
    );
    rig.game.in_vehicle = false;
    rig.ticks(10);
    assert_eq!(rig.host.hides.get(), 1);
}

fn selftest_lines(rig: &Rig) -> Vec<String> {
    rig.host
        .lines()
        .into_iter()
        .filter_map(|line| line.strip_prefix("selftest: ").map(str::to_owned))
        .filter(|line| line.starts_with("SELFTEST "))
        .collect()
}

#[test]
fn selftest_passes_every_check_against_the_stand_in() {
    for mutation in [false, true] {
        let mut rig = Rig::new("selftest");
        if mutation {
            rig = rig.mutation();
        }
        add_example(&rig, "lua/selftest", "selftest");
        rig.ticks(3);
        let lines = selftest_lines(&rig);
        assert_eq!(lines.last().unwrap(), "SELFTEST DONE 23/23", "{lines:#?}");
        assert_eq!(lines.len(), 24);
        assert!(lines.iter().all(|line| line.starts_with("SELFTEST ")));
        assert!(lines.iter().any(|line| {
            line.starts_with(&format!(
                "SELFTEST PASS host - FakeRuntime 9.9, {} natives verified, changes",
                NATIVES.len()
            ))
        }));
        let health_writes = rig.game.calls_to(Native::SetEntityHealth).len();
        assert_eq!(health_writes, usize::from(mutation));
        assert_eq!(rig.game.health, 150);
        assert_eq!(rig.state("selftest"), "running");
        // The check's text, then the summary beside it.
        assert_eq!(rig.host.shows.borrow().len(), 2);
    }
}

#[test]
fn selftest_waits_for_the_player_and_reports_missing_natives() {
    // No player yet: it waits and says so every five seconds.
    struct NoPlayer(FakeGame);
    impl NativeBackend for NoPlayer {
        fn supports(&self, native: Native) -> bool {
            self.0.supports(native)
        }
        fn invoke(&mut self, native: Native, arguments: &[Value]) -> Result<Value, NativeError> {
            match native {
                Native::PlayerPedId => Ok(Value::Entity(EntityRef::NONE)),
                _ => self.0.invoke(native, arguments),
            }
        }
    }
    let mut rig = Rig::new("selftest-wait");
    add_example(&rig, "lua/selftest", "selftest");
    let mut game = NoPlayer(FakeGame::new(false));
    for sequence in 1..=200_u64 {
        rig.engine.tick(
            &mut NativeContext::new(&mut game),
            &rig.host,
            Tick {
                game_timer: sequence as u32 * 33,
                sequence,
            },
        );
    }
    let lines = selftest_lines(&rig);
    assert_eq!(lines, ["SELFTEST WAITING for the player ped"; 2]);

    // A build where one wrapper did not verify: that check fails, with the
    // reason, and the rest still run.
    let mut rig = Rig::new("selftest-missing");
    rig.game.unsupported.insert(Native::GetEntityVelocity);
    add_example(&rig, "lua/selftest", "selftest");
    rig.tick();
    let lines = selftest_lines(&rig);
    assert!(lines.contains(
        &"SELFTEST FAIL vector result (GET_ENTITY_VELOCITY) - GET_ENTITY_VELOCITY is not available on this build"
            .to_owned()
    ));
    assert_eq!(lines.last().unwrap(), "SELFTEST DONE 22/23");

    // The Xbox profile lists the projection signature but has no callable layout.
    let mut rig = Rig::new("selftest-projection-unavailable");
    rig.game
        .unsupported
        .insert(Native::GetScreenCoordFromWorldCoord);
    add_example(&rig, "lua/selftest", "selftest");
    rig.tick();
    let lines = selftest_lines(&rig);
    assert!(lines.iter().any(|line| {
        line.starts_with("SELFTEST PASS unavailable projection is refused")
            && line.contains("not available on this build")
    }));
    assert_eq!(lines.last().unwrap(), "SELFTEST DONE 23/23");

    // No natives at all: it does not wait for a player it cannot ask for.
    let mut rig = Rig::new("selftest-none");
    rig.game.unsupported = NATIVES.iter().copied().collect();
    add_example(&rig, "lua/selftest", "selftest");
    rig.tick();
    let lines = selftest_lines(&rig);
    assert!(lines.last().unwrap().starts_with("SELFTEST DONE "));
    assert!(lines.contains(&"SELFTEST PASS joaat - 0xB779A091".to_owned()));
    assert_eq!(rig.state("selftest"), "running");
}

#[test]
fn inspector_menu_runs_in_game_with_keys_and_overlay() {
    const F7: u8 = 0x76;
    const DOWN: u8 = 0x28;
    const ENTER: u8 = 0x0D;
    let mut rig = Rig::new("inspector");
    add_example(&rig, "inspector-menu", "inspector-menu");
    let tap = |rig: &mut Rig, key: u8| {
        rig.press(key);
        rig.tick();
        rig.release(key);
        rig.tick();
    };
    // The lines as the bitmap menu showed them: "[ title ]", then each row
    // after a cursor column.
    let menu = |rig: &Rig, lines: &[&str], selected: usize| {
        let frame = lua_host::MenuFrame {
            title: lines[0]
                .trim_start_matches("[ ")
                .trim_end_matches(" ]")
                .to_owned(),
            selected,
            rows: lines[1..].iter().map(|line| line[2..].to_owned()).collect(),
        };
        let expected = overlay::compose(
            &[Item::Menu(frame, Device::Keyboard)],
            (1920, 1080),
            &mut UiFonts::new(None),
        )
        .unwrap()
        .0;
        let shows = rig.host.shows.borrow();
        assert!(shows.last().unwrap().1 == expected, "menu is not {lines:?}");
    };

    // It starts open, on the first page.
    rig.tick();
    menu(&rig, &["[ Inspector ]", "> Entity  >", "  Session  >"], 0);
    // While a menu is up its keys are kept from the game.
    rig.tick();
    assert_eq!(
        *rig.host.captures.borrow().last().unwrap(),
        [0x08, ENTER, 0x26, DOWN]
    );

    // Enter opens the Entity page, read from the game.
    tap(&mut rig, ENTER);
    menu(
        &rig,
        &[
            "[ Entity ]",
            "> Model   0x12345678",
            "  Heading   90.5",
            "  Position   1.50 / -2.50 / 3.25",
            "  Screen point   0.500 / 0.750",
            "  Back",
        ],
        0,
    );
    tap(&mut rig, DOWN);
    menu(
        &rig,
        &[
            "[ Entity ]",
            "  Model   0x12345678",
            "> Heading   90.5",
            "  Position   1.50 / -2.50 / 3.25",
            "  Screen point   0.500 / 0.750",
            "  Back",
        ],
        1,
    );

    // The menu key closes it: the layer is hidden and the keys released.
    tap(&mut rig, F7);
    assert_eq!(rig.host.hides.get(), 1);
    assert!(rig.host.captures.borrow().last().unwrap().is_empty());
    // Closed, it ignores the other keys; the menu key opens it again.
    let uploads = rig.host.shows.borrow().len();
    tap(&mut rig, DOWN);
    assert_eq!(rig.host.shows.borrow().len(), uploads);
    tap(&mut rig, F7);
    assert_eq!(rig.host.shows.borrow().len(), uploads + 1);
    assert_eq!(rig.state("inspector-menu"), "running");
}

// --- Through the companion ABI -------------------------------------------------

mod abi_host {
    //! A host record like the runtime's, as in the SDK's own
    //! `companion_export` test. The image is too small for any wrapper, so
    //! no native verifies.

    use std::sync::Mutex;

    use palmhook::companion::abi;

    pub static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
    /// (layer, width, height, x, y) per submit; width 0 for a hide.
    type OverlaySubmission = (u32, u32, u32, i32, i32);
    pub static SUBMITS: Mutex<Vec<OverlaySubmission>> = Mutex::new(Vec::new());

    unsafe extern "C" fn call_wrapper(_rva: u32, _args: *mut u64, _results: *mut u64) -> i32 {
        -1
    }
    unsafe extern "C" fn log(_level: u32, text: *const u8, len: usize) {
        let text = unsafe { std::slice::from_raw_parts(text, len) };
        LOG.lock()
            .unwrap()
            .push(String::from_utf8_lossy(text).into_owned());
    }
    #[allow(clippy::too_many_arguments)]
    unsafe extern "C" fn overlay_submit(
        _owner: u32,
        layer: u32,
        pixels: *const u8,
        width: u32,
        height: u32,
        stride: u32,
        x: i32,
        y: i32,
    ) -> i32 {
        if pixels.is_null() {
            SUBMITS.lock().unwrap().push((layer, 0, 0, 0, 0));
        } else {
            assert_eq!(stride, width * 4);
            SUBMITS.lock().unwrap().push((layer, width, height, x, y));
        }
        0
    }
    unsafe extern "C" fn display_size(width: *mut u32, height: *mut u32) -> i32 {
        unsafe {
            *width = 1280;
            *height = 720;
        }
        0
    }
    unsafe extern "C" fn input_capture(_owner: u32, _keys: *const u64, _pad: u32) -> i32 {
        0
    }

    pub fn record() -> &'static abi::HostV3 {
        const NAME: &str = "FakeRuntime";
        const VERSION: &str = "0.0.1";
        let mut build = [0; 32];
        for (i, byte) in build.iter_mut().enumerate() {
            let hex = &palmhook::scarlett::XBOX_1_0_2_1_BLAKE3[i * 2..i * 2 + 2];
            *byte = u8::from_str_radix(hex, 16).unwrap();
        }
        Box::leak(Box::new(abi::HostV3 {
            v2: abi::HostV2 {
                size: std::mem::size_of::<abi::HostV3>() as u32,
                version: 3,
                image_base: 0x1000,
                image_size: 0x10,
                build_blake3: build,
                call_wrapper,
                log,
                owner: 7,
                reserved: 0,
                overlay_submit,
                display_size,
                input_capture,
            },
            host_name: NAME.as_ptr(),
            host_name_len: NAME.len(),
            host_version: VERSION.as_ptr(),
            host_version_len: VERSION.len(),
            capabilities: abi::CAP_OVERLAY | abi::CAP_DISPLAY_SIZE,
        }))
    }
}

type InitV3 = unsafe extern "C" fn(*const abi::HostV3) -> *const abi::CompanionV1;
type BindInput = unsafe extern "C" fn(Option<crate::input::ReadInput>) -> i32;

fn companion_under_test() -> (InitV3, BindInput) {
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("PALMHOOK_TEST_RELEASE_DLL") {
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LoadLibraryW(path: *const u16) -> *mut std::ffi::c_void;
            fn GetProcAddress(module: *mut std::ffi::c_void, symbol: *const u8) -> *const ();
        }

        let full_path = Path::new(&path).canonicalize().unwrap();
        let wide: Vec<_> = full_path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: the UTF-16 path is terminated. The DLL stays loaded for the test process.
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        assert!(
            !module.is_null(),
            "{full_path:?}: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: the module remains loaded and each symbol has its public C ABI.
        unsafe {
            let init = GetProcAddress(module, c"vi_companion_init_v3".as_ptr().cast());
            let bind = GetProcAddress(module, c"victory_lua_bind_input_v1".as_ptr().cast());
            assert!(!init.is_null(), "missing vi_companion_init_v3");
            assert!(!bind.is_null(), "missing victory_lua_bind_input_v1");
            return (
                std::mem::transmute::<*const (), InitV3>(init),
                std::mem::transmute::<*const (), BindInput>(bind),
            );
        }
    }

    (
        crate::vi_companion_init_v3,
        crate::input::victory_lua_bind_input_v1,
    )
}

#[test]
fn the_exported_companion_loads_and_runs_lua_mods() {
    let _exclusive = crate::input::TEST_BINDING.lock().unwrap();
    unsafe extern "C" fn host_input(out: *mut crate::input::VictoryInputV1) -> i32 {
        let Some(out) = (unsafe { out.as_mut() }) else {
            return 0;
        };
        *out = crate::input::VictoryInputV1::default();
        let vk = b'W';
        out.keys[usize::from(vk / 64)] = 1 << (vk % 64);
        out.pad_buttons = pad::A | pad::LT;
        out.pad_sticks = 1;
        1
    }
    let dir = TempDir::new("abi");
    let mods = dir.path().join("lua mods");
    std::fs::create_dir_all(&mods).unwrap();
    write_mod(
        &mods,
        "probe",
        r#"local ticks = 0
        return function(vi)
            ticks = ticks + 1
            if ticks == 1 then vi.invoke("NOT_A_NATIVE") end
            assert(vi.key_down(vi.keys.W) and not vi.key_down(vi.keys.Q))
            assert(vi.pad_down(vi.pad.A) and vi.pad_down(vi.pad.LT) and not vi.pad_down(vi.pad.RT))
            local ok, detail = pcall(function()
                local invoked, message = pcall(vi.invoke, "NOT_A_NATIVE")
                assert(not invoked and message == "unknown native NOT_A_NATIVE", message)
                error("caught Lua error", 0)
            end)
            assert(not ok and detail == "caught Lua error", detail)
            local width, height = vi.display_size()
            vi.log(string.format("%s %s on %s %s, %dx%d, ped=%s, natives=%s, capture=%s",
                vi.mod.id, tostring(vi.mutation), vi.host.name, vi.host.version, width, height,
                tostring(vi.player_ped()), tostring(vi.natives.PLAYER_PED_ID),
                tostring(vi.host.capabilities.input_capture)))
            vi.draw_text(10, 20, "hi")
        end"#,
    );
    let receipt = dir.path().join("receipt.jsonl");
    // SAFETY: this is the only test that reads or writes the environment;
    // the others build their `Config` directly.
    unsafe {
        std::env::set_var("PALMHOOK_LUA_DIR", &mods);
        std::env::set_var("PALMHOOK_LUA_LOG", &receipt);
        std::env::set_var("VICTORY_MODS_DISABLED_LUA", "[]");
        std::env::set_var("VICTORY_MODS_LUA_FRAME_BUDGET_US", "20000");
        std::env::remove_var("VICTORY_MODS_EXTRA_LUA_DIR");
        std::env::remove_var("VI_COMPANION_MUTATION");
    }

    // SAFETY: a host record that lives for the process, as the ABI asks.
    let (initialize, bind) = companion_under_test();
    assert_eq!(unsafe { bind(Some(host_input)) }, 1);
    let api = unsafe { initialize(abi_host::record()) };
    assert!(!api.is_null());
    let api = unsafe { &*api };
    assert_eq!(api.version, 3);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut active_ticks = 0;
    for sequence in 1.. {
        let tick = abi::TickV1 {
            size: 24,
            game_timer: sequence as u32 * 33,
            sequence,
            thread_id: 1,
            reserved: 0,
        };
        unsafe { (api.tick)(&tick) };
        if abi_host::LOG
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("probe: loaded"))
        {
            active_ticks += 1;
            if active_ticks == 4 {
                break;
            }
        } else {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the package scanner"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    unsafe { (api.shutdown)() };
    assert_eq!(unsafe { bind(None) }, 1);

    let log = abi_host::LOG.lock().unwrap().clone();
    let has = |part: &str| log.iter().any(|line| line.contains(part));
    assert!(has("palmhook-lua: hosted by FakeRuntime 0.0.1"), "{log:#?}");
    assert!(has("palmhook-lua: 1 Lua mod from"), "{log:#?}");
    assert!(has("0 natives callable"));
    assert!(has("palmhook-lua: probe: loaded 1.2.3 from probe"));
    // Nothing verified in the empty image: natives are absent, not broken.
    assert_eq!(
        log.iter()
            .filter(|line| line.as_str()
                == "palmhook-lua: probe: probe false on FakeRuntime 0.0.1, 1280x720, ped=nil, natives=nil, capture=false")
            .count(),
        3,
        "{log:#?}"
    );
    assert!(has("unknown native NOT_A_NATIVE"), "{log:#?}");
    assert!(has("palmhook-lua: stopped"));

    // One upload for three identical frames after the failed tick, then the
    // helper hides all four layers at shutdown.
    let submits = abi_host::SUBMITS.lock().unwrap().clone();
    assert_eq!(submits[0], (LAYER, 2 * 16 + 8, 24, 10, 20));
    assert_eq!(submits.len(), 5);
    assert!(submits[1..].iter().all(|submit| submit.1 == 0));

    let text = std::fs::read_to_string(&receipt).unwrap();
    let events: Vec<Json> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[0]["event"], "start");
    assert_eq!(events[0]["callable_natives"], 0);
    assert_eq!(events[1]["event"], "loaded");
    let last = events.last().unwrap();
    assert_eq!(last["event"], "shutdown");
    assert_eq!(last["mods"][0]["ticks"], 4);
    assert_eq!(last["mods"][0]["errors"], 1);
    assert_eq!(last["mods"][0]["state"], "running");
}

#[test]
fn a_mod_saves_on_its_first_run_and_loads_after_a_reload() {
    let mut rig = Rig::new("save");
    let id = format!("saver-{}", std::process::id());
    let data = crate::storage::data_dir(rig.dir.path(), &id);
    let _ = std::fs::remove_dir_all(&data);
    let source = r#"
        local saved = vi.load("spot.json")
        if saved then
            local spot = json.decode(saved)
            vi.log("loaded " .. tostring(vec3(spot.x, spot.y, spot.z)))
        else
            vi.save("spot.json", json.encode({ x = 1.5, y = -2, z = 3 }))
            vi.log("saved")
        end
        local ok, message = pcall(vi.save, "../escape.json", "x")
        assert(not ok and message:find("not a file name a mod may use", 1, true), message)
        assert(vi.load("never-saved") == nil)
        return nil
    "#;
    rig.add(&id, source);
    rig.tick();
    assert!(
        rig.host.logged(&format!("{id}: saved")),
        "{:?}",
        rig.host.lines()
    );
    assert!(data.join("spot.json").is_file());
    // An edit reloads the mod, which now finds what it saved.
    rig.add(&id, &format!("{source}\n-- edited"));
    rig.rescan();
    rig.tick();
    assert!(
        rig.host.logged(&format!("{id}: loaded vec3(1.5, -2, 3)")),
        "{:?}",
        rig.host.lines()
    );
    let _ = std::fs::remove_dir_all(&data);
}
