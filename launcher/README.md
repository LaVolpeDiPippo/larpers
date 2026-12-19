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

## Actions

**Avvia LARP** runs:

```text
larp.exe run "<game-folder>\game_scarlett_master.exe" --console series-s|series-x --execute
```

**Precarica offline shader + pipeline** runs the separate command:

```text
larp.exe preload
```

This command **does not start, read, map, or load the game executable**. It creates a D3D12 device for the selected GPU, reads LARP's on-disk catalog (`created-pipelines.bin`, `created-shaders.bin` and any recorded quad variants), translates the recorded shaders, and creates the corresponding D3D12 pipeline states. LARP's pipeline cache writer saves the driver's PSO blobs to the configured pipeline folder. The short-lived preloader process then exits, releasing its temporary shader/translation memory before the game is launched.

During this operation, the launcher shows a live counter (`processed / total`), percentage, pipelines per second, estimated remaining time, newly created pipelines, cache reuse and failures. The counter tracks completed unique queue items, not merely items submitted to the queue. After the counter reaches 100%, the launcher shows a separate **saving driver cache** phase until pending blobs have been written to disk. When running `larp.exe preload` directly from a terminal, the same periodic progress is written to the LARP log. The launcher also keeps the latest machine-readable status in `preload-progress.txt` inside the configured pipeline cache folder.

**Important first-use requirement:** LARP cannot invent every title pipeline in advance. Start the game normally at least once, let it reach the menu/world so LARP can observe the real pipeline creations, then close it normally so the catalog is saved. From the next start onward, run **Precarica offline shader + pipeline** before **Avvia LARP**. It warms only the variants recorded by earlier runs; a pipeline never seen before can still be compiled by the normal runtime later.

The offline preloader still uses RAM for shader containers, translations and simultaneous driver compiles, but it does not load the game's executable/assets/working set. The optional thread selector sets `LARP_PRELOAD_THREADS`; use **low** or **medium** to reduce compile concurrency and memory pressure, or **Automatico** to let LARP choose based on CPU and system RAM.

## Runtime logs and diagnostic ZIP

When you start the game or the offline preloader from the launcher, it captures both process streams automatically. Choose the **Logs** mode in the launcher:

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

### CPU-specific release build

The normal build remains portable and targets `x86-64-v3`. To compile for the CPU in this PC, run:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\\scripts\\Build-LarpOptimized.ps1 -CpuTarget Auto
```

`Auto` selects `znver5` when Windows identifies a Ryzen 9000 desktop CPU (for example, Ryzen 5 9600X); otherwise it selects `x86-64-v3`. You may also pass `-CpuTarget znver5`, `znver4`, `znver3`, `znver2` or `x86-64-v3` explicitly. The output remains `target\\release\\larp.exe`, which the launcher detects. Add `-Profile Diag` for the diagnostic profile.

A `znver5` binary is intended for Zen 5 CPUs only; do not copy it to older PCs. CPU-specific code generation can improve CPU-bound translation and runtime paths, but does not guarantee a fixed FPS gain. Compare it in the same game scene and with the same graphics settings. The ordinary portable build is unchanged.


The launcher then detects `target\release\larp.exe`. For a ready-to-run package, it detects `bin\larp.exe` and the adjacent runtime folders.

The launcher has not been runtime-tested on Windows in this environment.
