# Notice and credits

The VIctory Lua companion in this directory adapts the source of
`crates/palmhook-lua-mod`, the Lua SDK template and the examples from
[Palmhook by ifBars and its contributors](https://github.com/ifBars/palmhook/tree/36dc523d1f6cfae6d94fe9be61ae6f90f3e84a37).
VIctory adds its frame scheduler, profile selection and host input bridge.
The original licensing notice follows.

Palmhook is licensed GPL-3.0-or-later (see [LICENSE](LICENSE)). It builds on the work below.

## Runtimes

Palmhook integrates with VIctory and compatible runtimes. Its host code began in the runtime integrations below.

- **ScarlettPort** by ZigZagBoi1, https://github.com/ZigZagBoi1/ScarlettPort (GPL-3.0-or-later). `crates/palmhook-host` and `crates/palmhook-overlay-d3d12` were ported from ScarlettPort's `scarlett-mods`, `scarlett-modio` and `scarlett-gpu` mod layer, which were developed against ScarlettPort. `adapters/scarlettport` modifies ScarlettPort.
- **The VIctory lineage**, whose engine code the adapters live in and derive from:
  - VIctory by Marvisak, https://github.com/Marvisak/VIctory
  - fxceless's fork of VIctory
  - cool_fox's work on the lineage
  - foxhound by readmet3xt-lab, https://github.com/readmet3xt-lab/foxhound
  - VIctory-NVIDIA by trustno1-coder, https://github.com/trustno1-coder/VIctory-NVIDIA (GPL-3.0-or-later). `adapters/victory-nvidia` modifies VIctory-NVIDIA.

Check each project's repository for its current licence and authors. The adapter patches are offered under the licence of the runtime they modify, GPL-3.0-or-later.

## Inspiration

- **FiveM** (Cfx.re), for its native reference and the checked call-by-hash API (`Citizen.InvokeNative`) that Palmhook's `invoke_native` follows.
- **ScriptHookV** by Alexander Blade, for the model of a native script hook with a per-frame script callback and the convention of community hash lists.

No code from either project is included.

## Native types

`tools/gen_named_natives.py` and `tools/infer_native_names.py` match native signatures by name using **alloc8or's rdr3-nativedb-data**, https://github.com/alloc8or/rdr3-nativedb-data, and **alloc8or's gta5-nativedb-data**, https://github.com/alloc8or/gta5-nativedb-data. Neither repository publishes a licence file; both describe themselves as "strictly for educational purposes". Palmhook does not include their `natives.json` files; the tools take them as input paths that you download yourself. The generated catalog and the explorer's inferred names carry native names and parameter kinds derived from them, fitted to this build's cells and checked against the executable.

## Fonts

The website ships Overpass and Overpass Mono, each with its SIL Open Font License 1.1 text in `website/src/assets/`.

The mod menu ships no fonts. It reads Bahnschrift and Segoe UI from the Windows fonts folder at run time.

## Rust and JavaScript dependencies

Crates and packages are listed in `Cargo.lock` and `website/bun.lock`, each under its own licence. `templates/hello-mod` uses the `font8x8` crate (MIT; glyph data in the public domain).

## Lua

The Lua companion embeds Lua 5.4.8. Its license follows.

```text
Copyright (C) 1994-2025 Lua.org, PUC-Rio.

Permission is hereby granted, free of charge, to any person obtaining
a copy of this software and associated documentation files (the
"Software"), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish,
distribute, sublicense, and/or sell copies of the Software, and to
permit persons to whom the Software is furnished to do so, subject to
the following conditions:

The above copyright notice and this permission notice shall be
included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
```

## Game

Grand Theft Auto VI is © Rockstar Games and Take-Two Interactive. This repository contains no game files. It contains native names and hashes, wrapper addresses (RVAs) and argument layouts found by static analysis of the executable, and names and hashes of game data entries. See [docs/legal.md](docs/legal.md).

The native explorer's names and labels for natives the scripts call only by hash (`website/native-names.json`, through `tools/merge_native_names.py`) include data from two other projects. Palmhook keeps only official-style names that sort inside each native's wrapper-order window, keeps community labels as given, and records each entry's project, confidence and source commit.

- **openrage**, https://github.com/ragetools/openrage, `assets/gta6_script_names/natives-gta6-merged.json` at commit b2350c9fa9f9. MIT License, Copyright (c) 2026 OpenRage contributors. Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions: The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
- **scripthook-vi native database** by modpapi, https://github.com/modpapi/scripthook-vi, `nativedb/db/1794606036/natives.json` at commit 175ae3132df8. Licensed under Creative Commons Attribution 4.0 International, https://creativecommons.org/licenses/by/4.0/. Changes: entries were filtered by Palmhook's wrapper-order check and reformatted into Palmhook's name file.
