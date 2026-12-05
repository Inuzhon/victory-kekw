# Lua examples

Copy each mod folder you want into your profile's `mods\lua\`. See the [companion and SDK guide](../../../README.md).

| Folder | What it does | Changes the game |
| --- | --- | --- |
| `hello` | Logs the player's position once a second and keeps it on screen | No |
| `heal-key` | Fills the player's health when you press F6 | Yes: needs `VI_COMPANION_MUTATION=1` |
| `speedometer` | Shows the speed of the vehicle the player is in | No |
| `selftest` | Checks the Lua host against the running game and logs `SELFTEST` lines | Only with `VI_COMPANION_MUTATION=1`: it writes the player's health back unchanged |

The host's tests run every example against a stand-in for the game. To run the self-test in game, install the `selftest` folder and set `PALMHOOK_LUA_LOG` to a fresh file. It waits for the player ped and logs each check. On a runtime that exposes the tested natives, the expected summary is `SELFTEST DONE 23/23`. Check the game window separately for the summary overlay.

To start your own mod with editor completion, copy [`templates/lua-mod`](../../templates/lua-mod) instead.

[`inspector-menu`](../inspector-menu/mod.lua) is a complete Lua menu example.
