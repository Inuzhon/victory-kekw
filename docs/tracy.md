# Profiling VIctory with Tracy

The Tracy 0.15.0 Windows profiler and CLI tools use the protocol pinned by `Cargo.lock`. The `tracy` Cargo feature enables instrumentation. [Tracy release and source](https://github.com/wolfpld/tracy/releases/tag/v0.15.0)

## Windows build

Use the shared Tracy client for the tested Windows launch. Set `$tracySource` to the extracted Tracy 0.15.0 source and `$tracyBuild` to an empty build directory. This configuration listens on loopback and records the explicit VIctory zones on demand.

```powershell
cmake -S $tracySource -B $tracyBuild -A x64 `
  -DTRACY_STATIC=OFF -DTRACY_ENABLE=ON -DTRACY_MANUAL_LIFETIME=ON -DTRACY_ON_DEMAND=ON `
  -DTRACY_ONLY_LOCALHOST=ON -DTRACY_ONLY_IPV4=ON -DTRACY_NO_BROADCAST=ON `
  -DTRACY_NO_CODE_TRANSFER=ON -DTRACY_NO_CONTEXT_SWITCH=ON -DTRACY_NO_WAIT_STACKS=ON `
  -DTRACY_NO_SAMPLING=ON -DTRACY_NO_SYSTEM_TRACING=ON -DTRACY_NO_CRASH_HANDLER=ON `
  -DTRACY_NO_CALLSTACK_INLINES=ON -DTRACY_NO_VERIFY=ON
cmake --build $tracyBuild --config Release --target TracyClient

$env:TRACY_CLIENT_LIB = 'TracyClient'
$env:TRACY_CLIENT_LIB_PATH = Join-Path $tracyBuild 'Release'
$env:TRACY_CLIENT_STATIC = '0'
cargo build --release --locked -p victory --features tracy --target-dir target/tracy
Copy-Item (Join-Path $env:TRACY_CLIENT_LIB_PATH 'TracyClient.dll') target/tracy/release/
```

## Direct launch

Set `$game` to your `game_scarlett_master.exe`. For an isolated session, set `VICTORY_HOME`, `VICTORY_CACHE_DIR` and `VICTORY_DATA_DIR` to the separate settings, shader cache and copy of your save. A fresh cache can preload shaders before the game window opens.

```powershell
.\target\tracy\release\victory.exe play $game --series-s --dlss quality --set VICTORY_MFG_UNLOCKER=0 --set VICTORY_WC_NO_BACK=0
```

This command uses the memory setting from `Play-Optimized.cmd`. Connect Tracy Profiler to `127.0.0.1:8086` once VIctory presents its first frame. `TRACY_PORT` selects another local port.

## Reading the timeline

- Start at a long frame boundary. `Present frame`, `Prepare D3D12 submission`, `Send D3D12 submission` and `Wait for D3D12 fence` show where the CPU spent the interval. `Build D3D12 pipeline`, `Translate GPU shader`, `DirectStorage request` and `Streamline upscale` show where each operation ran.
- Expand `Prepare D3D12 submission` on the submitting thread. `Synchronize title writes` checks writes to title memory against work still in flight and covers the waits and refreshes needed to reconcile them. `Process D3D12 command lists` covers deferred list work, prelude recording and the final batch flush.
- The `VIctory D3D12 direct queue` row uses the card meter's existing GPU timestamps. It shows title and present lists, uploading and syncing copies, and comparing and fetching copies. The readback arrives about one second after recording. `VICTORY_CARD_METER=0` disables the card meter and this GPU row.
- `Pending pipelines`, `Frame interval (ms)`, `VRAM used (MiB)`, `Shared GPU memory (MiB)` and process memory put queue depth and memory pressure beside the frame. The memory samples come once per second.

### Streaming and texture transitions

The streaming plots report work observed between successful presents. `Scene draws per frame` helps find a change of scene activity. The streaming counters start sampling on the first present that sees a connected profiler.

| What to inspect | Plots and zones |
|---|---|
| An asset arrives late | Compare `DirectStorage / longest queue wait (ms)` and the worker's `DirectStorage request` zone. The nested zones identify source reads, disk-cache reads and validation, zlib, BCPack and delivery to the destination. The queue wait starts when the read is submitted and ends when a worker takes it. |
| The scene reloads data on a return visit | Compare RAM hits, disk hits and file decodes. The RAM plots distinguish TTL expiry, budget eviction and memory pressure. Disk occupancy, writes, dropped writes, invalid records and queue peaks show what the background writer managed to retain. |
| A road or material blinks when the view changes | Inspect texture holds, placeholder changes and evicted slots. Placeholder changes count replacements of previously shown textures. Evictions have their own plot. A delayed publication that waited at least three frames can add a message with the slot number. Messages are limited to three per successful present. |
| A new texture waits for upload or publication | Compare uploads ahead in flight, delayed publications and the longest published wait. The wait in frames is sampled when the descriptor is finally published. CPU zones show mip-byte verification, preparation of the COPY batch, waits on its fence and publication after the wait. |
| Objects arrive during camera movement | Compare announced, copied and reused spans under `Geometry /`. Reused MiB measures requested bytes served by an existing shadow of the same generation. Invalidated ranges count placements dropped on a release or a write. `Geometry read and fill announced span` times the first fill. |

To record from a terminal, run `tracy-capture.exe` from the directory with the matching Tracy tools and open the resulting file in Tracy Profiler.

```powershell
.\tracy-capture.exe -a 127.0.0.1 -p 8086 -s 30 -o victory-scene.tracy
```

You can also open an existing VIctory queue timeline in Tracy. Importing the Chrome trace preserves its recorded events and thread lanes.

```powershell
.\tracy-import-chrome.exe queue-timeline.json victory-queue.tracy
```

The zones, frame markers and GPU track adapt the approach in the GPLv3 `cnf-tracy` crate. [CNF source](https://github.com/Oryx89/cnf/blob/116b6af38989777bdde072c37cf260c0de44cf9c/crates/cnf-tracy/src/lib.rs)
