//! `victory_mods_lua.dll` hosts Palmhook Lua mods for VIctory.
//!
//! This is an ordinary Palmhook companion. The runtime's Palmhook host loads
//! it from the `mods` folder like any other mod DLL; it then loads every Lua
//! mod in `mods\lua` (a folder with a `mod.json` and a `.lua` file, or a
//! ZIP), gives each one its own sandboxed Lua 5.4 state and schedules its
//! callback on the game's script thread with the `vi` table.
//!
//! See the local README and the SDK's annotated `types/palmhook.lua`.

#[cfg(all(windows, target_env = "msvc", panic = "abort"))]
compile_error!("the Lua companion requires panic = \"unwind\" on Windows MSVC");

mod api;
#[cfg(test)]
mod definitions;
mod engine;
mod input;
mod menu;
mod overlay;
mod pad;
mod receipt;
mod scanner;
mod storage;
#[cfg(test)]
mod tests;

use std::path::PathBuf;

use engine::{Config, Engine};
use palmhook::{
    NativeContext,
    companion::{Host, Mod, Tick},
};

struct LuaMods(Engine);

// SAFETY: the engine owns every Lua state and every `Rc` it creates; none
// of them leaves it. The companion helper keeps the value behind a mutex, so
// it is used by one thread at a time, and Lua states are not tied to the
// thread that made them.
unsafe impl Send for LuaMods {}

impl Mod for LuaMods {
    fn tick(&mut self, game: &mut NativeContext<'_>, host: &Host, tick: Tick) {
        input::refresh();
        self.0.tick(game, host, tick);
    }

    fn shutdown(&mut self, host: &Host) {
        self.0.shutdown(host);
    }
}

/// The folder this DLL was loaded from.
#[cfg(windows)]
fn module_folder() -> Option<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};

    const FROM_ADDRESS: u32 = 0x4;
    const UNCHANGED_REFCOUNT: u32 = 0x2;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleExW(flags: u32, address: *const u8, module: *mut *mut u8) -> i32;
        fn GetModuleFileNameW(module: *mut u8, name: *mut u16, size: u32) -> u32;
    }
    let mut module = std::ptr::null_mut();
    let mut name = [0_u16; 1024];
    // SAFETY: asks which module holds this function, then for that module's
    // path, into a buffer of the stated size.
    let len = unsafe {
        if GetModuleHandleExW(
            FROM_ADDRESS | UNCHANGED_REFCOUNT,
            module_folder as *const u8,
            &mut module,
        ) == 0
        {
            return None;
        }
        GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) as usize
    };
    if len == 0 || len >= name.len() {
        return None;
    }
    PathBuf::from(OsString::from_wide(&name[..len]))
        .parent()
        .map(PathBuf::from)
}

#[cfg(not(windows))]
fn module_folder() -> Option<PathBuf> {
    None
}

palmhook::export_mod!(
    "palmhook-lua",
    LuaMods(Engine::new(Config::from_env(module_folder())))
);
