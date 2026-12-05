//! Type definitions for the Lua language server (LuaLS), so editors can
//! complete `vi`, every native and `vec3`, and check argument types.
//!
//! The hand-written part is `definitions.lua`; the natives are generated
//! from the catalog. A test keeps `templates/lua-mod/types/palmhook.lua`
//! equal to the output (`PALMHOOK_WRITE_DEFINITIONS=1` rewrites it).

use std::{collections::HashSet, fmt::Write};

use palmhook::{NATIVES, Native, ValueKind, xbox_1_0_2_1};

/// Names `vi` already has; a native's lower-case alias never shadows them.
const VI_FIELDS: &[&str] = &[
    "version",
    "mutation",
    "host",
    "mod",
    "natives",
    "keys",
    "menu_input",
    "entity",
    "character",
    "log",
    "joaat",
    "game_timer",
    "display_size",
    "key_down",
    "key_pressed",
    "capture_keys",
    "pad",
    "pad_down",
    "pad_pressed",
    "capture_pad",
    "input_device",
    "draw_text",
    "show_menu",
    "draw_rect",
    "draw_label",
    "measure_text",
    "draw_keycap",
    "signature",
    "invoke",
    "player_ped",
    "every",
    "cancel",
];

/// The parameter name and LuaLS type for an argument kind.
fn parameter(kind: ValueKind) -> (&'static str, &'static str) {
    match kind {
        ValueKind::Entity => ("entity", "Entity?"),
        ValueKind::Model => ("model", "integer|string"),
        ValueKind::Hash => ("hash", "integer|string"),
        ValueKind::PersistentCharacter => ("character", "integer"),
        ValueKind::Outfit => ("outfit", "integer"),
        ValueKind::WorldPosition => ("position", "vec3"),
        ValueKind::Vector => ("vector", "vec3"),
        ValueKind::Boolean => ("flag", "boolean"),
        ValueKind::Float => ("number", "number"),
        ValueKind::Unsigned | ValueKind::Int => ("value", "integer"),
        ValueKind::ItemKey => ("key", "integer"),
        ValueKind::Unit | ValueKind::Projection | ValueKind::Ground | ValueKind::ItemKeys => {
            ("value", "any")
        }
    }
}

/// `---@return` lines for a result kind.
fn returns(kind: ValueKind) -> &'static [&'static str] {
    match kind {
        ValueKind::Unit => &[],
        ValueKind::Entity => &["Entity? entity"],
        ValueKind::Model => &["integer model"],
        ValueKind::Hash => &["integer hash"],
        ValueKind::PersistentCharacter => &["integer character"],
        ValueKind::Outfit => &["integer outfit"],
        ValueKind::WorldPosition => &["vec3 position"],
        ValueKind::Vector => &["vec3 vector"],
        ValueKind::Projection => &["number? x", "number? y"],
        ValueKind::Ground => &["number? z", "vec3? normal"],
        ValueKind::ItemKey => &["integer key"],
        ValueKind::ItemKeys => &["integer[] keys"],
        ValueKind::Boolean => &["boolean"],
        ValueKind::Float => &["number"],
        ValueKind::Unsigned | ValueKind::Int => &["integer"],
    }
}

fn hash_of(native: Native) -> Option<u64> {
    xbox_1_0_2_1::HASHES
        .iter()
        .find(|(_, candidate)| *candidate == native)
        .map(|(hash, _)| *hash)
}

/// The whole definitions file.
pub(crate) fn definitions() -> String {
    let mut out = String::from(include_str!("definitions.lua"));
    let names: HashSet<&str> = NATIVES.iter().map(|native| native.info().name).collect();
    let mut aliases = String::new();
    for &native in NATIVES {
        let info = native.info();
        let mut about = format!("---{} · {}", info.namespace, info.name);
        if let Some(hash) = hash_of(native) {
            let _ = write!(about, " · `0x{hash:016X}`");
        }
        let _ = writeln!(out, "\n{about}");
        let _ = writeln!(
            out,
            "---{}",
            if info.mutates {
                "Changes the game: needs `VI_COMPANION_MUTATION=1`."
            } else {
                "Reads the game."
            }
        );
        let mut seen: Vec<&str> = Vec::new();
        let mut parameters = Vec::new();
        for &kind in info.arguments {
            let (name, lua_type) = parameter(kind);
            let count = seen.iter().filter(|seen| **seen == name).count();
            seen.push(name);
            let name = if count == 0 {
                name.to_owned()
            } else {
                format!("{name}{}", count + 1)
            };
            let _ = writeln!(out, "---@param {name} {lua_type}");
            parameters.push(name);
        }
        for line in returns(info.result) {
            let _ = writeln!(out, "---@return {line}");
        }
        // Values the native writes through pointers follow its result.
        for &kind in info.outputs {
            for line in returns(kind) {
                let _ = writeln!(out, "---@return {line}");
            }
        }
        let _ = writeln!(
            out,
            "function natives.{}({}) end",
            info.name,
            parameters.join(", ")
        );

        // A community name with a leading underscore also answers without it.
        let bare = info.name.strip_prefix('_').unwrap_or(info.name);
        // Natives known only by hash (`_0x...`) have no other name.
        if !bare.starts_with(|c: char| c.is_ascii_alphabetic()) {
            continue;
        }
        if bare != info.name && !names.contains(bare) {
            let _ = writeln!(out, "natives.{bare} = natives.{}", info.name);
        }
        let lower = bare.to_ascii_lowercase();
        if !VI_FIELDS.contains(&lower.as_str()) {
            let _ = writeln!(aliases, "vi.{lower} = natives.{}", info.name);
        }
    }
    out.push_str(
        "\n---------------------------------------------------------------------------\n\
         -- Lower-case names: vi.get_entity_coords is vi.natives.GET_ENTITY_COORDS\n\
         ---------------------------------------------------------------------------\n\n",
    );
    out.push_str(&aliases);
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn committed() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("sdk/templates/lua-mod/types/palmhook.lua")
    }

    #[test]
    fn definitions_file_is_current() {
        let generated = definitions();
        // It is valid Lua.
        mlua::Lua::new()
            .load(&generated)
            .set_name("@palmhook.lua")
            .into_function()
            .unwrap();
        assert!(generated.len() < 2 * 1024 * 1024);
        let path = committed();
        if std::env::var_os("PALMHOOK_WRITE_DEFINITIONS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &generated).unwrap();
        }
        let on_disk = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .replace("\r\n", "\n");
        assert!(
            on_disk == generated,
            "{} is out of date; run the tests with PALMHOOK_WRITE_DEFINITIONS=1",
            path.display()
        );
    }

    #[test]
    fn every_native_and_alias_is_described() {
        let generated = definitions();
        for native in NATIVES {
            let name = native.info().name;
            assert!(
                generated.contains(&format!("function natives.{name}(")),
                "{name}"
            );
        }
        assert!(generated.contains("vi.get_entity_coords = natives.GET_ENTITY_COORDS\n"));
        assert!(
            generated.contains(
                "---@return vec3 position\nfunction natives.GET_ENTITY_COORDS(entity) end"
            )
        );
        assert!(generated.contains("natives.GET_PERSCHAR_OUTFIT = natives._GET_PERSCHAR_OUTFIT\n"));
    }
}
