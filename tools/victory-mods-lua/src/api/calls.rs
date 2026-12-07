use super::*;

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
pub(crate) fn dispatch(lua: &Lua, index: usize, mut values: MultiValue) -> mlua::Result<MultiValue> {
    let Some(call) = lua.named_registry_value::<Option<Function>>(CALL_KEY)? else {
        return Err(Error::runtime(format!(
            "{} was called outside a tick; call natives from the tick function or a vi.every callback",
            NATIVES[index].info().name
        )));
    };
    values.push_front(Value::Integer(index as i64));
    call.call(values)
}

pub(crate) fn native_function(lua: &Lua, index: usize) -> mlua::Result<Function> {
    lua.create_function(move |lua, values: MultiValue| dispatch(lua, index, values))
}

pub(crate) fn colour(value: &Value) -> mlua::Result<u32> {
    bits32(value).ok_or_else(|| {
        Error::runtime("the colour is a number such as 0xFFFFFFFF (red, green, blue, alpha)")
    })
}

/// A drawing coordinate or length: finite, within the overlay's square.
pub(crate) fn position(value: f64) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, f64::from(overlay::MAX_POSITION)) as f32
    } else {
        0.0
    }
}

/// The options table of a drawing call, or none.
pub(crate) fn options(value: Option<Value>, call: &str) -> mlua::Result<Option<Table>> {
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
pub(crate) fn text_size(options: Option<&Table>) -> mlua::Result<f32> {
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
pub(crate) fn label_text(text: &mlua::String) -> mlua::Result<String> {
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
pub(crate) fn text_style(options: Option<&Table>) -> mlua::Result<Style> {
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

pub(crate) fn key_code(value: &Value) -> mlua::Result<u8> {
    integer(value)
        .and_then(|key| u8::try_from(key).ok())
        .filter(|key| (1..=254).contains(key))
        .ok_or_else(|| Error::runtime("a key is a Windows virtual-key code from 1 to 254"))
}

/// Pad buttons from a `vi.pad` value (several OR-ed together are a
/// combination) or names such as `"A"` or `"RB+LEFT"`.
pub(crate) fn pad_buttons(value: &Value) -> mlua::Result<u32> {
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
pub(crate) fn pad_glyph(value: &Value) -> mlua::Result<u32> {
    let bits = pad_buttons(value)?;
    if bits.count_ones() != 1 {
        return Err(Error::runtime(
            "a pad key cap shows one button, such as \"A\" or vi.pad.LB",
        ));
    }
    Ok(bits)
}
