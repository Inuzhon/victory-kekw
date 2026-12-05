//! The `vi` table a mod sees, and the conversion between Lua values and
//! native arguments.
//!
//! Everything on `vi` lives as long as the mod's Lua state. Only native calls
//! need the game, and the game is only reachable during a tick: the engine
//! puts a function that borrows the tick's [`NativeContext`] in the Lua
//! registry for the length of the tick, and the native functions on `vi`
//! forward to it. Outside a tick they raise an error.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap},
    rc::Rc,
    sync::OnceLock,
    time::Instant,
};

use lua_host::{MenuFrame, vec3::Vec3};
use mlua::{AnyUserData, Error, Function, Lua, MetaMethod, MultiValue, Table, UserData, Value};
use palmhook::{
    EntityRef, ItemKey, ModelHash, NATIVES, Native, NativeContext, OutfitId, PersistentCharacterId,
    ValueKind, Vector3, WorldPosition, joaat, xbox_1_0_2_1,
};

use crate::{
    overlay::{self, Align, Fill, Font, Item, Keycap, Label, Style, TextItem, UiFonts, Writer},
    pad,
};

/// Registry slot holding the tick's native caller.
pub(crate) const CALL_KEY: &str = "palmhook.call";

/// `vi.log` lines per tick, and bytes per line.
pub(crate) const MAX_LOG_LINES: usize = 64;
pub(crate) const MAX_LOG_BYTES: usize = 1024;
/// `vi.draw_text` calls per tick.
pub(crate) const MAX_TEXTS: usize = 64;
/// `vi.draw_rect` calls per tick.
pub(crate) const MAX_RECTS: usize = 128;
/// `vi.draw_label` and `vi.draw_keycap` calls per tick, together.
pub(crate) const MAX_LABELS: usize = 96;
/// Native calls per tick.
pub(crate) const MAX_NATIVE_CALLS: u32 = 10_000;

/// What the runtime told the companion about itself.
#[derive(Clone, Debug, Default)]
pub(crate) struct HostInfo {
    pub name: String,
    pub version: String,
    pub capabilities: u64,
    pub overlay: bool,
    pub input_capture: bool,
    pub display_size: bool,
    pub mutation: bool,
    pub verified: usize,
}

/// State one mod's `vi` functions share with the engine.
pub(crate) struct Shared {
    pub id: String,
    pub version: String,
    pub host: HostInfo,
    /// Per entry of [`NATIVES`]: the backend supports it on this build.
    pub supported: Rc<[bool]>,
    pub keys: Rc<dyn Fn(u8) -> bool>,
    pub logs: RefCell<Vec<String>>,
    /// What the mod drew this tick, in call order.
    pub draws: RefCell<Vec<Item>>,
    /// The tick's `draw_text`, `draw_rect` and label or key cap calls.
    pub counts: Cell<[usize; 3]>,
    /// The TrueType fonts, shared by every mod.
    pub fonts: Rc<RefCell<UiFonts>>,
    pub menu: RefCell<Option<MenuFrame>>,
    pub capture: RefCell<BTreeSet<u8>>,
    /// XInput buttons the mod asked to keep from the game this tick.
    pub capture_pad: Cell<u16>,
    /// The pads on this tick and the device used last.
    pub pad: Cell<pad::Frame>,
    /// Keys the mod asked about with `vi.key_pressed`: (last tick, this tick).
    pub watched: RefCell<BTreeMap<u8, (bool, bool)>>,
    pub game_timer: Cell<u32>,
    pub display: Cell<Option<(u32, u32)>>,
    pub deadline: Cell<Option<Instant>>,
    pub native_time_exhausted: Cell<bool>,
    pub tick_native_calls: Cell<u32>,
    pub native_calls: Cell<u64>,
    pub native_errors: Cell<u64>,
    /// This mod's data folder for `vi.save`/`vi.load` (`crate::storage`); `None`: no saving.
    pub data: Option<std::path::PathBuf>,
}

impl Shared {
    pub(crate) fn new(
        id: String,
        version: String,
        host: HostInfo,
        supported: Rc<[bool]>,
        keys: Rc<dyn Fn(u8) -> bool>,
        fonts: Rc<RefCell<UiFonts>>,
    ) -> Self {
        Self {
            id,
            version,
            host,
            supported,
            keys,
            logs: RefCell::default(),
            draws: RefCell::default(),
            counts: Cell::new([0; 3]),
            fonts,
            menu: RefCell::default(),
            capture: RefCell::default(),
            capture_pad: Cell::new(0),
            pad: Cell::default(),
            watched: RefCell::default(),
            game_timer: Cell::new(0),
            display: Cell::new(None),
            deadline: Cell::new(None),
            native_time_exhausted: Cell::new(false),
            tick_native_calls: Cell::new(0),
            native_calls: Cell::new(0),
            native_errors: Cell::new(0),
            data: None,
        }
    }

    /// The same, with `dir` as the mod's data folder.
    pub(crate) fn with_data(mut self, dir: std::path::PathBuf) -> Self {
        self.data = Some(dir);
        self
    }

    /// Start a tick: forget the last tick's output, sample watched keys
    /// and take the tick's pad reading.
    pub(crate) fn begin_tick(&self, game_timer: u32, display: Option<(u32, u32)>, pad: pad::Frame) {
        self.logs.borrow_mut().clear();
        self.draws.borrow_mut().clear();
        self.counts.set([0; 3]);
        self.menu.borrow_mut().take();
        self.capture.borrow_mut().clear();
        self.capture_pad.set(0);
        self.pad.set(pad);
        self.game_timer.set(game_timer);
        self.display.set(display);
        self.tick_native_calls.set(0);
        self.native_time_exhausted.set(false);
        for (&key, state) in self.watched.borrow_mut().iter_mut() {
            *state = (state.1, (self.keys)(key));
        }
    }

    /// Count one drawing call of a kind (0 text, 1 rect, 2 label or key
    /// cap) against its per-tick budget.
    fn spend(&self, kind: usize, limit: usize, what: &str) -> mlua::Result<()> {
        let mut counts = self.counts.get();
        if counts[kind] >= limit {
            return Err(Error::runtime(format!(
                "{what} budget exceeded ({limit} per tick)"
            )));
        }
        counts[kind] += 1;
        self.counts.set(counts);
        Ok(())
    }

    /// A native a mod can see: supported here, or a state-changing one while
    /// mutation is off (it is shown so that calling it explains why it fails).
    fn present(&self, index: usize) -> bool {
        self.supported[index] || (NATIVES[index].info().mutates && !self.host.mutation)
    }
}

/// An entity handle as Lua sees it: opaque, comparable and printable.
#[derive(Clone, Copy)]
pub(crate) struct LuaEntity(pub EntityRef);

impl UserData for LuaEntity {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(format!("entity#{}", this.0.host_token()))
        });
        methods.add_meta_function(MetaMethod::Eq, |_, (a, b): (AnyUserData, AnyUserData)| {
            Ok(match (a.borrow::<LuaEntity>(), b.borrow::<LuaEntity>()) {
                (Ok(a), Ok(b)) => a.0 == b.0,
                _ => false,
            })
        });
    }
}

/// Catalog names to positions in [`NATIVES`]. A name with a leading
/// underscore (a name the community gave, not Rockstar) also answers without
/// it, unless another native already has that name.
fn names() -> &'static HashMap<&'static str, usize> {
    static NAMES: OnceLock<HashMap<&'static str, usize>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names = HashMap::with_capacity(NATIVES.len() * 2);
        for (index, native) in NATIVES.iter().enumerate() {
            names.insert(native.info().name, index);
        }
        for (index, native) in NATIVES.iter().enumerate() {
            if let Some(bare) = native.info().name.strip_prefix('_') {
                names.entry(bare).or_insert(index);
            }
        }
        names
    })
}

/// Position of a catalog name in [`NATIVES`].
pub(crate) fn index_of_name(name: &str) -> Option<usize> {
    names().get(name).copied()
}

fn index_of(native: Native) -> usize {
    index_of_name(native.info().name).expect("every native is in the catalog")
}

fn index_of_hash(hash: u64) -> Option<usize> {
    xbox_1_0_2_1::resolve_hash(hash).map(index_of)
}

/// How a native reads in Lua, such as `GET_ENTITY_COORDS(entity) -> position`.
pub(crate) fn signature(native: Native) -> String {
    let info = native.info();
    let arguments: Vec<&str> = info
        .arguments
        .iter()
        .map(|kind| match kind {
            ValueKind::Entity => "entity",
            ValueKind::Model => "model",
            ValueKind::PersistentCharacter => "character",
            ValueKind::Outfit => "outfit",
            ValueKind::WorldPosition => "position",
            ValueKind::Vector => "vector",
            ValueKind::Boolean => "boolean",
            ValueKind::Float => "number",
            ValueKind::Unsigned | ValueKind::Int => "integer",
            ValueKind::Hash => "hash",
            ValueKind::ItemKey => "item key",
            ValueKind::Unit | ValueKind::Projection | ValueKind::Ground | ValueKind::ItemKeys => {
                "?"
            }
        })
        .collect();
    let result = match info.result {
        ValueKind::Unit if !info.outputs.is_empty() => " ->",
        ValueKind::Unit => "",
        ValueKind::Entity => " -> entity or nil",
        ValueKind::Model => " -> model",
        ValueKind::PersistentCharacter => " -> character",
        ValueKind::Outfit => " -> outfit",
        ValueKind::WorldPosition => " -> position",
        ValueKind::Vector => " -> vector",
        ValueKind::Projection => " -> x, y or nil",
        ValueKind::Boolean => " -> boolean",
        ValueKind::Float => " -> number",
        ValueKind::Unsigned | ValueKind::Int => " -> integer",
        ValueKind::Hash => " -> hash",
        ValueKind::Ground => " -> z, normal or nil",
        ValueKind::ItemKey => " -> item key",
        ValueKind::ItemKeys => " -> item keys",
    };
    // Values written through pointers come after the result.
    let outputs: Vec<&str> = info
        .outputs
        .iter()
        .map(|kind| match kind {
            ValueKind::Entity => "entity or nil",
            ValueKind::WorldPosition => "position",
            ValueKind::Vector => "vector",
            ValueKind::Boolean => "boolean",
            ValueKind::Float => "number",
            ValueKind::Hash | ValueKind::Model => "hash",
            ValueKind::ItemKeys => "item keys",
            _ => "integer",
        })
        .collect();
    let separator = if info.result == ValueKind::Unit {
        " "
    } else {
        ", "
    };
    let outputs = if outputs.is_empty() {
        String::new()
    } else {
        format!("{separator}{}", outputs.join(", "))
    };
    // Known crashes and stubs, after a Lua comment marker.
    let hazard = palmhook::hazards::hazard(native)
        .map(|hazard| format!(" -- {}", hazard.note()))
        .unwrap_or_default();
    format!(
        "{}({}){result}{outputs}{hazard}",
        info.name,
        arguments.join(", ")
    )
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::UserData(data) if data.is::<LuaEntity>() => "entity",
        Value::UserData(data) if data.is::<Vec3>() => "vec3",
        other => other.type_name(),
    }
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Integer(i) => Some(*i as f64),
        Value::Number(n) => Some(*n),
        _ => None,
    }
}

/// A whole number, whether Lua holds it as an integer or a float.
fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Integer(i) => Some(*i),
        Value::Number(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => Some(*n as i64),
        _ => None,
    }
}

/// 32 bits from a Lua integer: `0..=0xFFFFFFFF`, or a negative `i32`, which
/// is how game scripts often print hashes.
fn bits32(value: &Value) -> Option<u32> {
    let value = integer(value)?;
    if (0..=i64::from(u32::MAX)).contains(&value) {
        Some(value as u32)
    } else {
        i32::try_from(value).ok().map(|value| value as u32)
    }
}

/// A hash: 32 bits, or a name to hash with JOAAT.
fn hash(value: &Value) -> Option<u32> {
    match value {
        Value::String(name) => Some(joaat(&name.to_string_lossy())),
        other => bits32(other),
    }
}

/// Lua arguments to native values, by the catalog's signature.
fn arguments(native: Native, values: &[Value]) -> mlua::Result<Vec<palmhook::Value>> {
    let info = native.info();
    let expected = info.arguments.len();
    if values.len() != expected {
        return Err(Error::runtime(format!(
            "{} takes {expected} argument{}, got {}; usage: {}",
            info.name,
            if expected == 1 { "" } else { "s" },
            values.len(),
            signature(native)
        )));
    }
    let mut out = Vec::with_capacity(info.arguments.len());
    for (at, &kind) in info.arguments.iter().enumerate() {
        let bad = |wanted: &str| {
            Error::runtime(format!(
                "{} argument {} must be {wanted}, got {}; usage: {}",
                info.name,
                at + 1,
                type_name(&values[at]),
                signature(native)
            ))
        };
        let value = &values[at];
        out.push(match kind {
            ValueKind::Entity => match value {
                Value::Nil => palmhook::Value::Entity(EntityRef::NONE),
                Value::UserData(data) => palmhook::Value::Entity(
                    data.borrow::<LuaEntity>()
                        .map_err(|_| bad("an entity or nil"))?
                        .0,
                ),
                _ => return Err(bad("an entity or nil")),
            },
            ValueKind::Model => palmhook::Value::Model(ModelHash(
                hash(value).ok_or_else(|| bad("a model hash or name"))?,
            )),
            ValueKind::Hash => {
                palmhook::Value::Hash(hash(value).ok_or_else(|| bad("a hash or name"))?)
            }
            ValueKind::PersistentCharacter => palmhook::Value::PersistentCharacter(
                PersistentCharacterId(bits32(value).ok_or_else(|| bad("a character number"))?),
            ),
            ValueKind::Outfit => palmhook::Value::Outfit(OutfitId(
                bits32(value).ok_or_else(|| bad("an outfit number"))?,
            )),
            ValueKind::Unsigned => {
                palmhook::Value::Unsigned(bits32(value).ok_or_else(|| bad("an integer"))?)
            }
            // Lua integers are 64-bit: pass the packed key as is.
            ValueKind::ItemKey => match value {
                Value::Integer(key) => palmhook::Value::ItemKey(ItemKey(*key as u64)),
                _ => return Err(bad("an item key integer (item | variant << 32)")),
            },
            ValueKind::Int => {
                palmhook::Value::Int(bits32(value).ok_or_else(|| bad("an integer"))? as i32)
            }
            ValueKind::Float => {
                palmhook::Value::Float(number(value).ok_or_else(|| bad("a number"))? as f32)
            }
            ValueKind::Boolean => palmhook::Value::Boolean(match value {
                Value::Boolean(flag) => *flag,
                Value::Integer(0) => false,
                Value::Integer(1) => true,
                _ => return Err(bad("true or false")),
            }),
            ValueKind::WorldPosition | ValueKind::Vector => {
                let v = Vec3::from_value(value)
                    .ok_or_else(|| bad("a vec3 (make one with vec3(x, y, z))"))?;
                let (x, y, z) = (v.x as f32, v.y as f32, v.z as f32);
                if kind == ValueKind::Vector {
                    palmhook::Value::Vector(Vector3::new(x, y, z))
                } else {
                    palmhook::Value::WorldPosition(WorldPosition { x, y, z })
                }
            }
            ValueKind::Unit | ValueKind::Projection | ValueKind::Ground | ValueKind::ItemKeys => {
                return Err(Error::runtime(format!(
                    "{} takes a {kind:?} argument, which Lua cannot pass",
                    info.name
                )));
            }
        });
    }
    Ok(out)
}

/// A native result as Lua values.
fn results(lua: &Lua, value: palmhook::Value) -> mlua::Result<MultiValue> {
    let float = |value: f32| Value::Number(f64::from(value));
    let unsigned = |value: u32| Value::Integer(i64::from(value));
    let vec3 =
        |x: f32, y: f32, z: f32| Vec3::new(f64::from(x), f64::from(y), f64::from(z)).into_lua(lua);
    Ok(MultiValue::from_vec(match value {
        palmhook::Value::Unit => Vec::new(),
        palmhook::Value::Entity(entity) if entity.is_none() => vec![Value::Nil],
        palmhook::Value::Entity(entity) => {
            vec![Value::UserData(lua.create_userdata(LuaEntity(entity))?)]
        }
        palmhook::Value::Model(model) => vec![unsigned(model.0)],
        palmhook::Value::PersistentCharacter(character) => vec![unsigned(character.0)],
        palmhook::Value::Outfit(outfit) => vec![unsigned(outfit.0)],
        palmhook::Value::Hash(hash) => vec![unsigned(hash)],
        palmhook::Value::Unsigned(value) => vec![unsigned(value)],
        palmhook::Value::Int(value) => vec![Value::Integer(i64::from(value))],
        palmhook::Value::Float(value) => vec![float(value)],
        palmhook::Value::Boolean(value) => vec![Value::Boolean(value)],
        palmhook::Value::WorldPosition(p) => vec![vec3(p.x, p.y, p.z)?],
        palmhook::Value::Vector(v) => vec![vec3(v.x, v.y, v.z)?],
        palmhook::Value::Projection(Some(point)) => vec![float(point.x), float(point.y)],
        palmhook::Value::Projection(None) => vec![Value::Nil, Value::Nil],
        palmhook::Value::Ground(Some(hit)) => vec![
            float(hit.z),
            vec3(hit.normal.x, hit.normal.y, hit.normal.z)?,
        ],
        palmhook::Value::Ground(None) => vec![Value::Nil],
        palmhook::Value::ItemKey(key) => vec![Value::Integer(key.0 as i64)],
        // A sequence of packed keys (integers).
        palmhook::Value::ItemKeys(list) => vec![Value::Table(
            lua.create_sequence_from(list.as_slice().iter().map(|key| key.0 as i64))?,
        )],
    }))
}

/// One native call from Lua, made by the tick's registry function.
pub(crate) fn call_native(
    lua: &Lua,
    shared: &Shared,
    game: &mut NativeContext<'_>,
    index: usize,
    values: MultiValue,
) -> mlua::Result<MultiValue> {
    let native = *NATIVES
        .get(index)
        .ok_or_else(|| Error::runtime("unknown native"))?;
    let info = native.info();
    if info.mutates && !shared.host.mutation {
        return Err(Error::runtime(format!(
            "{} changes the game and changes are off; start the runtime with VI_COMPANION_MUTATION=1",
            info.name
        )));
    }
    let calls = shared.tick_native_calls.get() + 1;
    shared.tick_native_calls.set(calls);
    if calls > MAX_NATIVE_CALLS {
        return Err(Error::runtime(format!(
            "native call budget exceeded ({MAX_NATIVE_CALLS} per tick)"
        )));
    }
    if shared
        .deadline
        .get()
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        shared.native_time_exhausted.set(true);
        return Err(Error::runtime("Lua time budget exceeded"));
    }
    let arguments = arguments(native, &values.into_vec())?;
    shared.native_calls.set(shared.native_calls.get() + 1);
    let outcome = if info.outputs.is_empty() {
        game.invoke(native, &arguments).map(|value| (value, None))
    } else {
        game.invoke_with_outputs(native, &arguments)
            .map(|all| (all.result, Some(all)))
    };
    match outcome {
        Ok((value, None)) => results(lua, value),
        // The result first, then each value written through a pointer.
        Ok((value, Some(all))) => {
            let mut out = results(lua, value)?.into_vec();
            for &output in all.outputs() {
                out.extend(results(lua, output)?.into_vec());
            }
            Ok(MultiValue::from_vec(out))
        }
        Err(error) => {
            shared.native_errors.set(shared.native_errors.get() + 1);
            Err(Error::runtime(format!("{}: {error}", info.name)))
        }
    }
}

/// Forward a call to the tick's native caller.
fn dispatch(lua: &Lua, index: usize, mut values: MultiValue) -> mlua::Result<MultiValue> {
    let Some(call) = lua.named_registry_value::<Option<Function>>(CALL_KEY)? else {
        return Err(Error::runtime(format!(
            "{} was called outside a tick; call natives from the tick function or a vi.every callback",
            NATIVES[index].info().name
        )));
    };
    values.push_front(Value::Integer(index as i64));
    call.call(values)
}

fn native_function(lua: &Lua, index: usize) -> mlua::Result<Function> {
    lua.create_function(move |lua, values: MultiValue| dispatch(lua, index, values))
}

fn colour(value: &Value) -> mlua::Result<u32> {
    bits32(value).ok_or_else(|| {
        Error::runtime("the colour is a number such as 0xFFFFFFFF (red, green, blue, alpha)")
    })
}

/// A drawing coordinate or length: finite, within the overlay's square.
fn position(value: f64) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, f64::from(overlay::MAX_POSITION)) as f32
    } else {
        0.0
    }
}

/// The options table of a drawing call, or none.
fn options(value: Option<Value>, call: &str) -> mlua::Result<Option<Table>> {
    match value {
        None | Some(Value::Nil) => Ok(None),
        Some(Value::Table(table)) => Ok(Some(table)),
        Some(other) => Err(Error::runtime(format!(
            "{call} options are a table, got {}",
            other.type_name()
        ))),
    }
}

/// A label or key cap size in pixels.
fn text_size(options: Option<&Table>) -> mlua::Result<f32> {
    let Some(options) = options else {
        return Ok(overlay::DEFAULT_SIZE);
    };
    match options.get::<Value>("size")? {
        Value::Nil => Ok(overlay::DEFAULT_SIZE),
        value => number(&value)
            .map(|size| size as f32)
            .filter(|size| (overlay::MIN_SIZE..=overlay::MAX_SIZE).contains(size))
            .ok_or_else(|| {
                Error::runtime(format!(
                    "size is {} to {} pixels",
                    overlay::MIN_SIZE,
                    overlay::MAX_SIZE
                ))
            }),
    }
}

/// Label or key cap text: printable and not too long.
fn label_text(text: &mlua::String) -> mlua::Result<String> {
    let bad = || {
        Error::runtime(format!(
            "label text is at most {} printable characters",
            overlay::MAX_LABEL_CHARS
        ))
    };
    let text = text.to_str().map_err(|_| bad())?;
    if text.chars().count() > overlay::MAX_LABEL_CHARS || text.chars().any(char::is_control) {
        return Err(bad());
    }
    Ok(text.to_owned())
}

/// A label's style from its options.
fn text_style(options: Option<&Table>) -> mlua::Result<Style> {
    let mut style = Style {
        size: text_size(options)?,
        ..Style::default()
    };
    let Some(options) = options else {
        return Ok(style);
    };
    let word = |key: &str| -> mlua::Result<Option<String>> {
        match options.get::<Value>(key)? {
            Value::Nil => Ok(None),
            Value::String(word) => Ok(Some(word.to_string_lossy())),
            other => Err(Error::runtime(format!(
                "{key} is a string, got {}",
                other.type_name()
            ))),
        }
    };
    if let Some(font) = word("font")? {
        style.font = match font.as_str() {
            "display" => Font::Display,
            "body" => Font::Body,
            "strong" => Font::Strong,
            _ => {
                return Err(Error::runtime(format!(
                    "font is \"display\", \"body\" or \"strong\", not {font:?}"
                )));
            }
        };
    }
    if let Some(align) = word("align")? {
        style.align = match align.as_str() {
            "left" => Align::Left,
            "center" | "centre" => Align::Center,
            "right" => Align::Right,
            _ => {
                return Err(Error::runtime(format!(
                    "align is \"left\", \"center\" or \"right\", not {align:?}"
                )));
            }
        };
    }
    match options.get::<Value>("color")? {
        Value::Nil => {}
        value => style.color = colour(&value)?,
    }
    style.shadow = match options.get::<Value>("shadow")? {
        Value::Nil => false,
        Value::Boolean(shadow) => shadow,
        _ => return Err(Error::runtime("shadow is true or false")),
    };
    match options.get::<Value>("tracking")? {
        Value::Nil => {}
        value => {
            style.tracking = number(&value)
                .filter(|tracking| tracking.is_finite())
                .ok_or_else(|| Error::runtime("tracking is a number of pixels"))?
                .clamp(-20.0, 40.0) as f32;
        }
    }
    Ok(style)
}

fn key_code(value: &Value) -> mlua::Result<u8> {
    integer(value)
        .and_then(|key| u8::try_from(key).ok())
        .filter(|key| (1..=254).contains(key))
        .ok_or_else(|| Error::runtime("a key is a Windows virtual-key code from 1 to 254"))
}

/// Pad buttons from a `vi.pad` value (several OR-ed together are a
/// combination) or names such as `"A"` or `"RB+LEFT"`.
fn pad_buttons(value: &Value) -> mlua::Result<u32> {
    let bits = match value {
        Value::String(text) => text.to_str().ok().and_then(|text| pad::parse(&text)),
        other => integer(other)
            .and_then(|bits| u32::try_from(bits).ok())
            .filter(|&bits| bits != 0 && bits & !pad::ALL == 0),
    };
    bits.ok_or_else(|| {
        Error::runtime(
            "a pad button is a vi.pad value such as vi.pad.A, or a name such as \"A\" or \"RB+LEFT\"",
        )
    })
}

/// The one pad button a key cap shows.
fn pad_glyph(value: &Value) -> mlua::Result<u32> {
    let bits = pad_buttons(value)?;
    if bits.count_ones() != 1 {
        return Err(Error::runtime(
            "a pad key cap shows one button, such as \"A\" or vi.pad.LB",
        ));
    }
    Ok(bits)
}

/// Build `vi` in a new state and run the prelude. Returns `vi` and the
/// function that runs due timers.
pub(crate) fn install(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<(Table, Function)> {
    let vi = lua.create_table()?;
    let host = &shared.host;

    vi.set("version", env!("CARGO_PKG_VERSION"))?;
    vi.set("mutation", host.mutation)?;
    let about = lua.create_table()?;
    about.set("name", host.name.as_str())?;
    about.set("version", host.version.as_str())?;
    about.set("capability_bits", host.capabilities as i64)?;
    about.set("verified_natives", host.verified)?;
    let capabilities = lua.create_table()?;
    capabilities.set("overlay", host.overlay)?;
    capabilities.set("input_capture", host.input_capture)?;
    capabilities.set("display_size", host.display_size)?;
    about.set("capabilities", capabilities)?;
    vi.set("host", about)?;
    let this = lua.create_table()?;
    this.set("id", shared.id.as_str())?;
    this.set("version", shared.version.as_str())?;
    vi.set("mod", this)?;

    let state = Rc::clone(shared);
    vi.set(
        "log",
        lua.create_function(move |_, message: mlua::String| {
            let mut logs = state.logs.borrow_mut();
            if logs.len() >= MAX_LOG_LINES || message.as_bytes().len() > MAX_LOG_BYTES {
                return Err(Error::runtime(format!(
                    "log budget exceeded ({MAX_LOG_LINES} lines per tick, {MAX_LOG_BYTES} bytes per line)"
                )));
            }
            logs.push(
                message
                    .to_string_lossy()
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect(),
            );
            Ok(())
        })?,
    )?;

    // Small files of this mod's own (`crate::storage`): text in, text out.
    let state = Rc::clone(shared);
    vi.set(
        "save",
        lua.create_function(move |_, (name, text): (String, mlua::String)| {
            let dir = state
                .data
                .as_deref()
                .ok_or_else(|| Error::runtime("this host gives mods no data folder"))?;
            crate::storage::save(dir, &name, &text.as_bytes()).map_err(Error::runtime)?;
            Ok(true)
        })?,
    )?;
    let state = Rc::clone(shared);
    vi.set(
        "load",
        lua.create_function(move |lua, name: String| {
            let dir = state
                .data
                .as_deref()
                .ok_or_else(|| Error::runtime("this host gives mods no data folder"))?;
            match crate::storage::load(dir, &name).map_err(Error::runtime)? {
                Some(bytes) => Ok(Value::String(lua.create_string(&bytes)?)),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    let state = Rc::clone(shared);
    vi.set(
        "remove",
        lua.create_function(move |_, name: String| {
            let dir = state
                .data
                .as_deref()
                .ok_or_else(|| Error::runtime("this host gives mods no data folder"))?;
            crate::storage::remove(dir, &name).map_err(Error::runtime)
        })?,
    )?;

    vi.set(
        "joaat",
        lua.create_function(|_, name: mlua::String| Ok(joaat(&name.to_string_lossy())))?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "game_timer",
        lua.create_function(move |_, ()| Ok(state.game_timer.get()))?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "display_size",
        lua.create_function(move |_, ()| {
            Ok(match state.display.get() {
                Some((width, height)) => (Some(width), Some(height)),
                None => (None, None),
            })
        })?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "key_down",
        lua.create_function(move |_, key: Value| Ok((state.keys)(key_code(&key)?)))?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "key_pressed",
        lua.create_function(move |_, key: Value| {
            let key = key_code(&key)?;
            let mut watched = state.watched.borrow_mut();
            let (before, now) = *watched.entry(key).or_insert_with(|| {
                // A key already held when first asked about is not a press.
                let down = (state.keys)(key);
                (down, down)
            });
            Ok(now && !before)
        })?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "capture_keys",
        lua.create_function(move |_, keys: mlua::Variadic<Value>| {
            let mut capture = state.capture.borrow_mut();
            for key in keys.iter() {
                capture.insert(key_code(key)?);
            }
            Ok(state.host.input_capture)
        })?,
    )?;

    // Controllers: `vi.pad` holds the button bits.
    let buttons = lua.create_table()?;
    for (name, bit) in pad::NAMES {
        buttons.set(name, bit)?;
    }
    vi.set("pad", buttons)?;

    let state = Rc::clone(shared);
    vi.set(
        "pad_down",
        lua.create_function(move |_, button: Value| {
            Ok(state.pad.get().down(pad_buttons(&button)?))
        })?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "pad_pressed",
        lua.create_function(move |_, button: Value| {
            Ok(state.pad.get().pressed(pad_buttons(&button)?))
        })?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "capture_pad",
        lua.create_function(move |_, buttons: mlua::Variadic<Value>| {
            let mut capture = state.capture_pad.get();
            for button in buttons.iter() {
                // Triggers cannot be kept from the game.
                capture |= (pad_buttons(button)? & pad::CAPTURABLE) as u16;
            }
            state.capture_pad.set(capture);
            Ok(state.host.input_capture)
        })?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "input_device",
        lua.create_function(move |_, ()| Ok(state.pad.get().device.name()))?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "draw_text",
        lua.create_function(
            move |_, (x, y, text, color): (f64, f64, mlua::String, Option<Value>)| {
                let color = match &color {
                    None | Some(Value::Nil) => 0xFFFF_FFFF,
                    Some(value) => bits32(value).ok_or_else(|| {
                        Error::runtime(
                            "the colour is a number such as 0xFFFFFFFF (red, green, blue, alpha)",
                        )
                    })?,
                };
                state.spend(0, MAX_TEXTS, "draw_text")?;
                let finite = |value: f64| if value.is_finite() { value as i32 } else { 0 };
                state.draws.borrow_mut().push(Item::Text(TextItem::new(
                    finite(x),
                    finite(y),
                    &text.to_string_lossy(),
                    overlay::rgba(color),
                )));
                Ok(state.host.overlay)
            },
        )?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "show_menu",
        lua.create_function(move |_, (title, selected, rows)| {
            let mut menu = state.menu.borrow_mut();
            if menu.is_some() {
                return Err(Error::runtime("one menu per tick is allowed"));
            }
            let frame = MenuFrame::from_lua(title, selected, rows)?;
            state
                .draws
                .borrow_mut()
                .push(Item::Menu(frame.clone(), state.pad.get().device));
            *menu = Some(frame);
            Ok(())
        })?,
    )?;

    // Styled drawing: rectangles, TrueType labels and key caps, in display
    // pixels, drawn in call order with the rest of the tick's overlay.
    let state = Rc::clone(shared);
    vi.set(
        "draw_rect",
        lua.create_function(
            move |_,
                  (x, y, w, h, color, bottom, radius): (
                f64,
                f64,
                f64,
                f64,
                Value,
                Option<Value>,
                Option<f64>,
            )| {
                let color = colour(&color)?;
                let bottom = match bottom {
                    None | Some(Value::Nil) => None,
                    Some(value) => Some(colour(&value)?),
                };
                state.spend(1, MAX_RECTS, "draw_rect")?;
                let (w, h) = (position(w), position(h));
                if w > 0.0 && h > 0.0 {
                    state.draws.borrow_mut().push(Item::Rect(Fill {
                        x: position(x),
                        y: position(y),
                        w,
                        h,
                        color,
                        bottom,
                        radius: radius.map_or(0.0, position),
                    }));
                }
                Ok(state.host.overlay)
            },
        )?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "draw_label",
        lua.create_function(
            move |_, (x, y, text, opts): (f64, f64, mlua::String, Option<Value>)| {
                let text = label_text(&text)?;
                let style = text_style(options(opts, "draw_label")?.as_ref())?;
                state.spend(2, MAX_LABELS, "draw_label and draw_keycap")?;
                let (width, _) =
                    overlay::measure(&mut Writer(state.fonts.borrow_mut().get()), &text, &style);
                let x = position(x);
                let left = match style.align {
                    Align::Left => x,
                    Align::Center => x - width / 2.0,
                    Align::Right => x - width,
                };
                state.draws.borrow_mut().push(Item::Label(Label {
                    left,
                    top: position(y),
                    text,
                    style,
                    width,
                }));
                Ok(f64::from(width))
            },
        )?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "measure_text",
        lua.create_function(move |_, (text, opts): (mlua::String, Option<Value>)| {
            let text = label_text(&text)?;
            let style = text_style(options(opts, "measure_text")?.as_ref())?;
            let (width, height) =
                overlay::measure(&mut Writer(state.fonts.borrow_mut().get()), &text, &style);
            Ok((f64::from(width), f64::from(height)))
        })?,
    )?;

    let state = Rc::clone(shared);
    vi.set(
        "draw_keycap",
        lua.create_function(
            move |_, (x, y, key, opts): (f64, f64, Value, Option<Value>)| {
                let opts = options(opts, "draw_keycap")?;
                let size = text_size(opts.as_ref())?;
                let flag = |name: &str| -> mlua::Result<Option<bool>> {
                    let Some(opts) = &opts else {
                        return Ok(None);
                    };
                    match opts.get::<Value>(name)? {
                        Value::Nil => Ok(None),
                        Value::Boolean(flag) => Ok(Some(flag)),
                        _ => Err(Error::runtime(format!("{name} is true or false"))),
                    }
                };
                let filled = flag("filled")?.unwrap_or(true);
                let colors = flag("colors")?.unwrap_or(false);
                let button = match flag("pad")? {
                    Some(true) => Some(pad_glyph(&key)?),
                    _ => None,
                };
                let text = match (button, &key) {
                    (Some(bit), _) => pad::name_of(bit).unwrap_or_default().to_owned(),
                    (None, Value::String(key)) => label_text(key)?,
                    (None, Value::Integer(_) | Value::Number(_)) => key.to_string()?,
                    (None, other) => {
                        return Err(Error::runtime(format!(
                            "the key label is a string, got {}",
                            other.type_name()
                        )));
                    }
                };
                state.spend(2, MAX_LABELS, "draw_label and draw_keycap")?;
                let width = overlay::keycap_width(
                    &mut Writer(state.fonts.borrow_mut().get()),
                    &text,
                    size,
                    button,
                );
                state.draws.borrow_mut().push(Item::Keycap(Keycap {
                    left: position(x),
                    top: position(y),
                    text,
                    size,
                    filled,
                    width,
                    pad: button,
                    colors,
                }));
                Ok(f64::from(width))
            },
        )?,
    )?;

    vi.set(
        "signature",
        lua.create_function(|_, name: mlua::String| {
            Ok(index_of_name(&name.to_string_lossy()).map(|index| signature(NATIVES[index])))
        })?,
    )?;

    // vi.natives.NAME: looked up once, then kept in the table.
    let natives = lua.create_table()?;
    let natives_meta = lua.create_table()?;
    let state = Rc::clone(shared);
    natives_meta.set(
        "__index",
        lua.create_function(move |lua, (table, key): (Table, Value)| {
            let Value::String(name) = &key else {
                return Ok(Value::Nil);
            };
            let Some(index) = index_of_name(&name.to_string_lossy()) else {
                return Ok(Value::Nil);
            };
            if !state.present(index) {
                return Ok(Value::Nil);
            }
            let canonical = NATIVES[index].info().name;
            let function = match table.raw_get::<Option<Function>>(canonical)? {
                Some(function) => function,
                None => {
                    let function = native_function(lua, index)?;
                    table.raw_set(canonical, &function)?;
                    function
                }
            };
            table.raw_set(key, &function)?;
            Ok(Value::Function(function))
        })?,
    )?;
    natives.set_metatable(Some(natives_meta))?;
    vi.set("natives", &natives)?;

    let state = Rc::clone(shared);
    vi.set(
        "invoke",
        lua.create_function(move |lua, (target, values): (Value, MultiValue)| {
            let index = match &target {
                Value::String(name) => {
                    let name = name.to_string_lossy();
                    index_of_name(&name)
                        .or_else(|| {
                            let digits = name.strip_prefix("0x").or(name.strip_prefix("0X"))?;
                            index_of_hash(u64::from_str_radix(digits, 16).ok()?)
                        })
                        .ok_or_else(|| Error::runtime(format!("unknown native {name}")))?
                }
                Value::Integer(hash) => index_of_hash(*hash as u64).ok_or_else(|| {
                    Error::runtime(format!("unknown native hash {:#018X}", *hash as u64))
                })?,
                other => {
                    return Err(Error::runtime(format!(
                        "vi.invoke needs a native name or hash, got {}",
                        other.type_name()
                    )));
                }
            };
            if !state.present(index) {
                return Err(Error::runtime(format!(
                    "{} is not available on this build (its wrapper did not verify)",
                    NATIVES[index].info().name
                )));
            }
            dispatch(lua, index, values)
        })?,
    )?;

    // The player's ped, or nil while there is none or it cannot be asked for.
    let state = Rc::clone(shared);
    vi.set(
        "player_ped",
        lua.create_function(move |lua, ()| {
            let index = index_of(Native::PlayerPedId);
            if !state.present(index) {
                return Ok(Value::Nil);
            }
            Ok(dispatch(lua, index, MultiValue::new())
                .ok()
                .and_then(|values| values.into_iter().next())
                .unwrap_or(Value::Nil))
        })?,
    )?;

    // Anything else on vi: the two values the preview host shares
    // (vi.entity, vi.character) and lower-case native names such as
    // vi.get_entity_coords.
    let vi_meta = lua.create_table()?;
    let state = Rc::clone(shared);
    let natives_table = natives.clone();
    vi_meta.set(
        "__index",
        lua.create_function(move |lua, (table, key): (Table, Value)| {
            let Value::String(name) = &key else {
                return Ok(Value::Nil);
            };
            let name = name.to_string_lossy();
            let call = |native: Native, values: MultiValue| -> Option<Value> {
                let index = index_of(native);
                if !state.present(index) {
                    return None;
                }
                dispatch(lua, index, values).ok()?.into_iter().next()
            };
            match name.as_ref() {
                "entity" => Ok(call(Native::PlayerPedId, MultiValue::new()).unwrap_or(Value::Nil)),
                "character" => Ok(call(Native::GetPlayerIndex, MultiValue::new())
                    .and_then(|player| {
                        call(
                            Native::GetPlayerCharacterNameHash,
                            MultiValue::from_vec(vec![player]),
                        )
                    })
                    .unwrap_or(Value::Nil)),
                lower
                    if lower
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') =>
                {
                    let function: Value = natives_table.get(lower.to_ascii_uppercase())?;
                    if !function.is_nil() {
                        table.raw_set(key, &function)?;
                    }
                    Ok(function)
                }
                _ => Ok(Value::Nil),
            }
        })?,
    )?;
    vi.set_metatable(Some(vi_meta))?;

    let timers = lua
        .load(include_str!("prelude.lua"))
        .set_name("=palmhook prelude")
        .call::<Function>(&vi)?;
    lua.globals().set("vi", &vi)?;
    Ok((vi, timers))
}
