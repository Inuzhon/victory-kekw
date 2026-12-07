# victory-assets

A standalone tool for looking at the title's shaders and frame geometry with
readable names. It is its own Cargo workspace, so building it does not change
the engine's `Cargo.lock` (whose hash is part of every user's shader cache
key).

Nothing it writes goes into a VIctory source tree: every output folder is
checked with `victory_core::ensure_outside_repo` first.

## Build

    cargo build --release -p victory-assets
    cargo test --release -p victory-assets

## Shaders

The runtime names a shader by the first 16 hex digits of the BLAKE3 of its
container (`Vs 1a567ae8e69216cd`); the title's own name for it
(`PS_ClearMulti4_f05fef9c_Wrapped`) sits in the SGD5 record around it.

    victory-assets shaders index --game <the title's folder> --out <folder outside the repo>
    victory-assets shaders find PedTransform --index <folder>/shaders.tsv
    victory-assets shaders show <hash|name> --index <folder>/shaders.tsv [--isa]
    victory-assets shaders dump <hash|name> --out <folder> [--isa] [--dxil]

`index` writes `shaders.tsv` (one row a container: hash16, stages, family,
name, carrier, offset, size, kind, flags) and `shaders.json`. `--game`
defaults to `VICTORY_GAME_DIR`. `find`, `show` and `dump` take `--index`
(default `VICTORY_ASSETS_INDEX`), else they scan the title's files.

A name can belong to many containers (one a build of the shader): `find`
lists them by hash, `show` and `dump` want the hash when a name is not
unique. `dump` writes `<name>__<hash16>.bin`, with `--isa` the listing as
`.isa.txt` and with `--dxil` the translated shader as `.<Stage>.dxil`.
For `--dxil`, set `VICTORY_HOST_MAX_WAVE`, `VICTORY_VIEW_LIMIT` and
`VICTORY_VIEW_REMAP` to reproduce a host's shader translation offline.
Add `--bindings` to write the user-data slots, immediate samplers and
top-level acceleration structure bindings of that translation.

## A captured frame

The engine's recorder writes a frame (`docs/replay.md` of the engine:
`VICTORY_RECORD=<folder>` in a diagnostics build). This tool reads the same
files without the engine.

    victory-assets capture info <capture>
    victory-assets capture frames <capture> [--json]
    victory-assets capture contents <capture> --resource <id> [--resource <id>] --out <folder>
    victory-assets capture draws <capture> [--shader <text>] [--kind mesh|draw|drawindexed|indirect|dispatch] [--list a..b] [--json]
    victory-assets capture probe <capture> --draw <list>:<command>
    victory-assets capture mesh <capture> --draw <list>:<command> --out <folder>

Commands are numbered `<list>:<command>` as `victory replay --listing` numbers
them. `frames` tells which submissions and lists each captured frame was made
of (a capture holds one frame or several: `VICTORY_RECORD_FRAMES`), with the
picture the recorder saved for it. `draws` lists every draw with the names of its shaders, its counts, its
vertex and index buffers and its targets. `probe` prints what a draw has
bound (root signature, constants, views, tables) and which descriptors its
shaders read. `mesh` writes the geometry of a draw that has an input layout as
`<family>__b<buffer>__l<list>c<command>.glb`, and what it was read from as
`.json`.

`contents` exports the resources' saved bytes from the start of the frame, including texture row padding.
The output gives the format, base dimensions, each piece's first subresource and count,
and its offset in `contents.bin` (or `zero` for an all-zero piece).
For buffers, `first` is a byte offset. Use `victory replay --images` for the results of commands
executed during the frame.

The capture's layout is the engine's `replay::wire` version 1; a capture of
another version is refused, not misread.

## What is not there yet

- Geometry of draws whose shaders fetch their own vertices (mesh shaders, most
  of the title's geometry): `probe` shows what they read; the decoder is not
  written.
- The title's archives (RPF9): no reader.
- Conversion of saved textures to images.
