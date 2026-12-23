# LARP Launcher (Windows)

This is a standalone launcher for the LARP AMD 1.1.8 source tree.

## Requirements

- Windows 10/11.
- Windows PowerShell 5.1 or newer.
- A built or packaged `larp.exe`.
- Your own extracted game folder containing `game_scarlett_master.exe`.

## Start

Double-click `Start-Larp.bat` inside this directory, or run:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -STA -File .\launcher\Start-Larp.ps1
```

The launcher stores its settings outside the repository in `%APPDATA%\LarpLauncher\settings.json`.

## Automatic path detection

On startup it tries to find `larp.exe` in:

- `bin\larp.exe`
- `target\release\larp.exe`
- `target\debug\larp.exe`
- The repository root

For the game folder, it checks the saved path, the legacy `game-dir.txt`, common user game folders, Rockstar Games folders and likely `Games` / `GameDumps` folders on fixed drives. The **Rileva percorsi** button repeats detection. Every path remains editable with **Sfoglia...**.

## Configurable paths

- LARP executable and game folder.
- Shader/cache root (`LARP_CACHE_DIR`).
- Pipeline cache (`LARP_PIPELINE_CACHE_DIR`).
- Persistent data and saves (`LARP_DATA_DIR`).
- Replacement shaders (`LARP_SHADER_REPLACE`).
- Optional DLSS and FSR runtime folders (`LARP_DLSS_PATH`, `LARP_FSR_PATH`).

Shader replacements are searched beside the selected executable first, then in the package's `bin\shader-replace`, the source build output `target\shader-replace`, and the repository root. DLSS and FSR are searched beside the executable and in `bin\dlss` / `bin\fsr`.

The default cache and data folders are `%LOCALAPPDATA%\larp\cache` and `%LOCALAPPDATA%\larp\data`. Pipeline files default to `%LOCALAPPDATA%\larp\cache\pipelines`. They are kept outside the source tree.

In the Tauri launcher, **Settings → Game & Paths** exposes the game folder, LARP executable, saves/data folder, shader cache, pipeline cache, shader replacements, bindings, and optional DLSS / AMD FSR runtime folders. Use **Detect Paths Automatically** to search common game-library locations and the checkout/build folders for `game_scarlett_master.exe` and `larp.exe`. Detection keeps valid custom paths and fills only missing or stale entries. The game-folder scan is bounded to likely library locations rather than walking every folder on every drive.

The **Graphics → Post-Processing & Screen Effects** section also exposes the runtime's first-person camera switch. The game build supported by this setting uses **F7** as its in-game toggle. HUD placement, HUD scale, and exposure are exposed there as well.

The Play page has separate **Prepare Shaders** and **Preload Pipelines** actions: the first translates game shader archives and prepares the pipeline cache; the second warms previously recorded pipelines offline from the saved catalog. Both use the selected shader cache, pipeline cache, shader replacement folder, and the configured preload concurrency.

## AMD FSR SDK 2.4 (FSR Upscaling 4.1.2 + Frame Generation 4.0.2)

The FSR integration is already present in LARP. To use AMD's current DX12 effects, download the official [AMD FSR SDK 2.4](https://gpuopen.com/amd-fsr-sdk/) package and copy these **signed** files from `Kits\FidelityFX\signedbin\` into one folder, for example `bin\fsr\`:

- `amd_fidelityfx_loader_dx12.dll`
- `amd_fidelityfx_upscaler_dx12.dll`
- `amd_fidelityfx_framegeneration_dx12.dll`

Select that folder in the launcher's **AMD FSR SDK 2.4** field. The launcher passes it to LARP as `LARP_FSR_PATH` and reports which of the three expected DLLs are present. Keep the loader and both effect DLLs together; the binaries are supplied by AMD and are intentionally not committed to this repository.

LARP queries the versions offered by the AMD runtime and, by default, lets it select the newest available implementation. For the 4.1.2 upscaler it sends the SDK 2.4 API header version required by AMD. Leave `LARP_FSR_VERSION` unset to preserve automatic selection and future driver-provided upgrades.

For AMD frame generation, the launcher reads the optional `fsr_fg_version` key from `options.ini` in the Larp root and passes it as `LARP_FSR_FG_VERSION`. Use `fsr_fg_version = 4.0` for the current 4.0.2 provider, or `fsr_fg_version = 3.1` to roll back to the analytical provider. Omit the line to use the launcher's existing automatic/default selection. This pin is separate from the upscaler version and from the swap-chain wrapper version. AMD documents Adrenalin Edition 26.10.1 or later for driver-provided automatic upgrades to these FSR 4 effects on supported RX 9000 Series hardware. The runtime log reports the upscaler and frame-generation versions available, and the context log reports the actual upscaler provider.

FSR Frame Generation 4.0.2 uses AMD's required `Configure` → `PrepareV2` → `Generate` order and supplies the camera position and basis vectors. AMD requires Windows 11, an RX 9000 Series GPU or later, and D3D12 Agility SDK 1.4.9 or later for the ML 4.0.2 provider. LARP's Windows build declares the Agility SDK runtime version 1.620.2; keep the adjacent `D3D12\` runtime folder and do not force `LARP_AGILITY=0` when testing this feature. For a source build, the launcher downloads the official NuGet package `Microsoft.Direct3D.D3D12` version `1.620.2` when the selected executable has no suitable Agility runtime. It verifies the package's pinned SHA-512 before extracting `D3D12Core.dll` and `d3d12SDKLayers.dll` into a `D3D12` subfolder beside that `larp.exe`. No Microsoft runtime DLLs are committed to this repository. For a ready-to-run package, it detects the adjacent `bin\D3D12\` runtime and leaves a suitable newer runtime in place. The launcher also enables `LARP_D3D12_DRED` for runs and offline preloads; this adds low-overhead breadcrumbs and GPU page-fault data to the next device-removal log. Where 4.0.2 is not offered, the AMD runtime may provide the analytical FSR Frame Generation 3.1.6 fallback instead.

On AMD GPUs, LARP's default frame-generation choice falls back to FSR when DLSS is unavailable. The exact provider remains dependent on the installed AMD DLLs, GPU, OS and driver; finding the DLL files alone does not prove that the GPU has selected 4.1.2 / 4.0.2.

## DirectStorage scheduling

Both launcher frontends expose **Ordinamento DirectStorage** with two choices:
- **Weighted** keeps the existing weighted-fair scheduler (default).
- **FIFO (Vodka)** enables FIFO ordering for the DirectStorage real-time streaming class, with bounded staging bypass and bounded synchronous-read overrides.

The setting is saved with the launcher configuration and passed as `LARP_DSTORAGE_ORDERING` on the next game launch. It does not reduce read sizes, transferred bytes, or the amount of streamed game data. It changes request scheduling only.

## Actions

**Avvia LARP** runs:

```text
larp.exe run "<game-folder>\game_scarlett_master.exe" --console series-s|series-x --execute
```

**Precarica offline shader + pipeline** runs the separate command:

```text
larp.exe preload
```

This command **does not start, read, map, or load the game executable**. It creates a D3D12 device for the selected GPU, reads LARP's on-disk catalog (`created-pipelines.bin`, `created-shaders.bin` and any recorded quad variants), and prepares the recorded pipeline cache.

On native Windows AMD drivers, offline preload also materializes the recorded **compute** PSOs from their existing per-PSO driver blobs and stores them in a persistent D3D12 pipeline library (`compute-library-v1.bin`) in the adapter/driver-scoped pipeline-cache folder. This is intentionally a one-time cost after the library is empty or invalid. At gameplay startup, LARP tries `ID3D12PipelineLibrary::LoadComputePipeline` first for those compute PSOs, then falls back to the existing cached-blob path if the library is unavailable or the entry does not match. Graphics and mesh PSOs keep using the per-PSO blob cache. Wine/vkd3d-proton keeps its existing cache path.

The library path is enabled by default on native AMD. Set `LARP_PIPELINE_LIBRARY=0` to disable it, or `LARP_PIPELINE_LIBRARY=1` to opt in on another native Windows adapter. The override does not enable it under Wine. If the driver does not support D3D12 pipeline libraries, LARP automatically keeps using per-PSO blobs. The short-lived preloader process exits after persisting both the individual blobs and the compute library, releasing its temporary shader/translation and PSO memory before the game is launched.

During this operation, the launcher shows a live counter (`processed / total`), percentage, pipelines per second, estimated remaining time, newly created pipelines, cache reuse and failures. The counter tracks completed unique queue items, not merely items submitted to the queue. After the counter reaches 100%, the launcher shows a separate **saving driver cache** phase until pending blobs have been written to disk. When running `larp.exe preload` directly from a terminal, the same periodic progress is written to the LARP log. The launcher also keeps the latest machine-readable status in `preload-progress.txt` inside the configured pipeline cache folder.

**Important first-use requirement:** LARP cannot invent every title pipeline in advance. Start the game normally at least once, let it reach the menu/world so LARP can observe the real pipeline creations, then close it normally so the catalog is saved. From the next start onward, run **Precarica offline shader + pipeline** before **Avvia LARP**. It warms only the variants recorded by earlier runs; a pipeline never seen before can still be compiled by the normal runtime later.

On `mainv2`, the offline preloader checkpoints the warm manifest every 512 completed pipeline items. An interrupted preload can therefore resume from completed mappings instead of rebuilding the whole manifest. A manifest entry is still skipped only when its corresponding driver blob is present, so a checkpoint made just before a blob write finishes is safe. LARP also takes per-cache Windows mutexes: a game run and an offline preload using the same pipeline cache cannot overlap, and a second concurrent operation is rejected with a clear message.

The offline preloader still uses RAM for shader containers, translations and simultaneous driver compiles, but it does not load the game's executable/assets/working set. The optional thread selector sets `LARP_PRELOAD_THREADS`; use **low** or **medium** to reduce compile concurrency and memory pressure, or **Automatico** to let LARP choose based on CPU and system RAM.

AMD recommends D3D12 pipeline libraries over supplying individual cached blobs because the driver can use a dedicated fast path. This is an optimization path, not a promise that every driver entry loads instantly; the runtime logs library hits, misses and loads over 250 ms so a slow library implementation can be measured. See AMD's [RDNA Performance Guide](https://gpuopen.com/learn/rdna-performance-guide/) and Microsoft's [ID3D12PipelineLibrary documentation](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nn-d3d12-id3d12pipelinelibrary).

## Runtime logs and diagnostic ZIP

When you start the game or the offline preloader from the launcher, it captures both process streams automatically. Choose the **Logs** mode in the launcher:

For a short AMD gameplay capture, start **`Start-Larp-GPU-Profile.bat`** instead of `Start-Larp.bat`. It sets `LARP_CARD_TIMES=1` (GPU timestamps around draws, dispatches and queue gaps), keeps DRED on for device-removal breadcrumbs/page faults, and keeps the once-per-minute session watch enabled. The desktop launcher deliberately passes these diagnostic overrides through to `larp.exe`. Reproduce the hitch in a normal gameplay session, close the game cleanly, then use **Crea ZIP log**. Return to `Start-Larp.bat` for ordinary play: GPU timestamp profiling adds measurement work. This wrapper does **not** enable the D3D12 debug layer, GPU-based validation, or synchronous `LARP_GPU_TIMING` mode.

The runtime also emits a warning for any individual D3D12 pipeline-state creation call that takes at least 250 ms. The line includes the stable driver-blob key, pipeline kind and time spent inside the D3D12 driver call. Compare it with the adjacent pipeline-blob messages to see whether the blob was loaded or the pipeline had to be made without one. These warnings identify slow driver calls; they are diagnostic evidence, not an automatic workaround.

- **Disattivati** sets `LARP_LOG_MODE=off` and disables runtime tracing. Crash reports and captured process output remain available.
- **Normali** sets `LARP_LOG_MODE=normal` and writes runtime output to `logs\log-<timestamp>.log`.
- **Ultimate** sets `LARP_LOG_MODE=ultimate`, enables every instrumented TRACE event without intentional queue drops, and writes runtime output to `logs\ulog-<timestamp>.log` (the leading `u` distinguishes it from normal logs).

Console output is captured separately in `logs\larp-console-<timestamp>.log`. Ultimate can generate much larger files and increase CPU/disk activity, so use it for diagnostic sessions and return to Normali for ordinary gameplay. The release build is capped at INFO in Normali; diagnostic builds can also show DEBUG counters. For periodic DEBUG counters (including generated/presented frame statistics), build the diagnostic profile:

```powershell
cargo build --profile diag -p larp --features diagnostics
```

The diagnostic executable is `target\diag\larp.exe`. Use **Rileva percorsi** after building it; the launcher checks the diagnostic executable before the ordinary release build.

After closing the game, use **Apri cartella log** to inspect the two files or **Crea ZIP log** to generate a redacted diagnostic archive in the same `logs` folder. The ZIP command also includes available LARP settings and crash logs; it removes the current Windows username from text files before packaging. Send me the ZIP rather than only the launcher status text.

## Source build vs. ready-to-run package

The supplied source ZIP does not contain a compiled Windows executable or the packaged `bin\` runtime folders. In a source checkout, build the executable with:

```powershell
cargo build --release -p larp
```

The launcher then detects `target\release\larp.exe`. For a ready-to-run package, it detects `bin\larp.exe` and the adjacent runtime folders.

The launcher has not been runtime-tested on Windows in this environment.


## Build the Tauri desktop launcher

On Windows, double-click `Build-Tauri-Launcher.bat` in this folder. The script:

1. Checks that Node.js and Rust/Cargo are available.
2. Runs `pnpm install --frozen-lockfile` to install or verify the frontend dependencies.
3. Builds the frontend and the Tauri launcher with `pnpm tauri build`.

If pnpm is not installed but Corepack is available, the script runs pnpm 10 through Corepack. Node.js and Rust are prerequisites and are not installed automatically; the script prints the official installation links if either is missing. The build output is produced under the Tauri Rust project's `target\\release` directory.
