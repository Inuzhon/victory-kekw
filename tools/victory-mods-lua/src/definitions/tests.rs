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
