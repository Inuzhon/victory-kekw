use super::*;

/// Catalog names to positions in [`NATIVES`]. A name with a leading
/// underscore (a name the community gave, not Rockstar) also answers without
/// it, unless another native already has that name.
pub(crate) fn names() -> &'static HashMap<&'static str, usize> {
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

pub(crate) fn index_of(native: Native) -> usize {
    index_of_name(native.info().name).expect("every native is in the catalog")
}

pub(crate) fn index_of_hash(hash: u64) -> Option<usize> {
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

pub(crate) fn type_name(value: &Value) -> &'static str {
    match value {
        Value::UserData(data) if data.is::<LuaEntity>() => "entity",
        Value::UserData(data) if data.is::<Vec3>() => "vec3",
        other => other.type_name(),
    }
}

pub(crate) fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Integer(i) => Some(*i as f64),
        Value::Number(n) => Some(*n),
        _ => None,
    }
}

/// A whole number, whether Lua holds it as an integer or a float.
pub(crate) fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Integer(i) => Some(*i),
        Value::Number(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => Some(*n as i64),
        _ => None,
    }
}

/// 32 bits from a Lua integer: `0..=0xFFFFFFFF`, or a negative `i32`, which
/// is how game scripts often print hashes.
pub(crate) fn bits32(value: &Value) -> Option<u32> {
    let value = integer(value)?;
    if (0..=i64::from(u32::MAX)).contains(&value) {
        Some(value as u32)
    } else {
        i32::try_from(value).ok().map(|value| value as u32)
    }
}

/// A hash: 32 bits, or a name to hash with JOAAT.
pub(crate) fn hash(value: &Value) -> Option<u32> {
    match value {
        Value::String(name) => Some(joaat(&name.to_string_lossy())),
        other => bits32(other),
    }
}

/// Lua arguments to native values, by the catalog's signature.
pub(crate) fn arguments(native: Native, values: &[Value]) -> mlua::Result<Vec<palmhook::Value>> {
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
pub(crate) fn results(lua: &Lua, value: palmhook::Value) -> mlua::Result<MultiValue> {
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
