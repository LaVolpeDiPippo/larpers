# NVIDIA profile — RTX 4060 + Core i5-13400F

Hardware target:

- NVIDIA GeForce RTX 4060 (Ada Lovelace, 8 GB GDDR6, 128-bit).
- Intel Core i5-13400F (6 P-cores + 4 E-cores, 16 logical processors).
- 16 GB system RAM.

## What this branch changes

- CPU detection recognises the i5-13400F hybrid layout and uses a separate pipeline-worker profile: 8 workers requested during bulk compilation, 2 background workers during gameplay, and up to 3 workers for pipelines the render thread is waiting on. The game's separate render-recording pool remains on its existing CPU-aware default, which selects 8 threads on a 16-logical-processor CPU.
- The pipeline manager still caps that request by installed and currently free RAM. With 16 GB installed, no more than 5 pipeline compilers can run at once; the dynamic physical-RAM check may reduce that further.
- D3D12 adapter discovery prefers a compatible discrete NVIDIA adapter before any other high-performance adapter. If no compatible NVIDIA adapter is present, it falls back to the first compatible hardware adapter rather than failing to start.
- AMD Zen-specific CPU tuning, RDNA4 shader lowering, RX 9060 fixed-tile quarantine, AMD learned pixel-shader fallbacks, the AMD FSR replacement swap chain and Radeon Anti-Lag 2 are disabled/removed from this branch. NVIDIA DLSS Frame Generation remains available through the existing NGX/Streamline paths.
- Generic D3D12 paths remain: memory-budget tracking, residency, streaming, PSO/shader caches, upload batching, command-list reuse and synchronization.
- The NVIDIA driver background-thread limiter ported from the uploaded Vodka Continued source is opt-in. It only targets threads named `D3D Background Thread`; it never lowers their priority or pins the game's render thread.

## Optional NVIDIA driver tuning

### Driver shader heap

The repository already contains an NVAPI DRS command for the NVIDIA driver shader heap (`0x001ABC0F`). The command accepts 1024 or 2048 MiB. On an 8 GB RTX 4060, use 1024 MiB as the first troubleshooting step only when logs show driver device-removal errors such as `0x887A0005`; do not increase it automatically.

Run from an Administrator PowerShell/CMD opened in the folder containing `larp.exe`:

```powershell
.\larp.exe nv-profile --mb 1024
.\larp.exe nv-profile
```

Remove the custom driver profile with `.\larp.exe nv-profile --remove`.

### Background compiler threads (A/B test)

The ZIP's `driver_threads.rs` implementation was adapted as an opt-in control. To ask the NVIDIA driver's background shader compiler threads to use four logical processors while the game is in the world, put this before launching LARP:

```cmd
set LARP_DRIVER_CORES=4
```

During bulk pipeline compilation the limiter gives those threads the full process affinity mask again. The default is off. Keep the setting only if repeated tests improve frame-time spikes without making pipeline waits longer; Windows topology and driver behavior vary between systems.

### CPU-visible VRAM

`LARP_CVV` remains off by default. It is a fallback path for cases where D3D12 GPU-upload heaps are unavailable and NVAPI reports an expanded Resizable-BAR aperture. Do not turn it on as a generic FPS tweak.

## Starting in-game settings for 8 GB VRAM

These are conservative test starting points, not a measured preset for this exact PC:

- Start with the **Performance** graphics preset for a GPU with up to 8 GB VRAM (the uploaded Vodka Continued guide recommends this tier), then raise settings only after checking memory use.
- Prefer DLSS Super Resolution over FSR when both are available. Start at 1920×1080 with DLSS Quality; use Balanced or Performance at 2560×1440 if GPU load or VRAM pressure is high. For texture streaming, begin at **Medium**; for 8 GB cards Vodka Continued recommends its Performance preset rather than its higher-memory presets.
- Treat DLSS Frame Generation as optional and test it separately: the uploaded Vodka 1.1.2 notes say its attempted NVIDIA FG crash workaround did not help and was disabled again. Frame Generation increases displayed FPS, not the underlying simulation/render rate.
- Begin with ray-traced local and directional shadows on Low and avoid Ultra local shadows until testing shows enough headroom. Tequila's current guidance notes that Ultra local shadows can consume about 1.8 GB of additional static VRAM; its suggested mip-cache tier for 8–12 GB cards is Auto. These are comparison-project settings, not LARP settings that this branch forces.
- With 16 GB system RAM, leave the automatic pipeline worker and streaming limits enabled. Avoid forcing `LARP_PRELOAD_THREADS=max` or keeping large pipeline sets resident if Windows starts paging.

## Research and source comparison

### NVIDIA / Microsoft D3D12 recommendations

- NVIDIA's [Advanced API Performance: Memory and Resources](https://developer.nvidia.com/blog/advanced-api-performance-memory-and-resources/) recommends querying the DXGI video-memory budget, reacting to budget changes, and assigning residency priority to resources. This LARP branch keeps the existing budget-aware `cardmem` and residency paths rather than adding a vendor-specific hard-coded VRAM limit.
- Microsoft's [Direct3D 12 pipeline-state cache sample](https://learn.microsoft.com/en-us/samples/microsoft/directx-graphics-samples/d3d12-pipeline-state-cache-sample-win32/) demonstrates disk PSO libraries and a precompiled fallback pipeline to reduce shader-compilation hitches. LARP already has persistent shader and pipeline caches plus background pipeline preparation; those shared paths are retained.

### GTA VI PC projects reviewed

- [Tequila](https://github.com/recompdev/tequila) is a separate GTA VI recompilation project. Its recommended-configuration guide covers NVIDIA, AMD Radeon and Intel Arc GPUs, and 6-core through 16-core-plus CPUs. Relevant comparison points for this target are its medium texture-streaming recommendation for 8–12 GB VRAM, automatic mip-cache tier for 8–12 GB GPUs, hybrid P/E-core scheduling and advice to disable RAM-heavy pipeline retention if a 16 GB system starts running short. Its exact settings and renderer are not interchangeable with LARP, so they informed the profile notes rather than being copied blindly.
- [Vodka Continued](https://github.com/vodka-continued/vodka-continued) is the source ZIP supplied for this task. Its README says 1.1.2 was tested on one PC only: RTX 4070 SUPER, Ryzen 9 7900X3D and 32 GB RAM. Its 1.1.0 notes say the Performance preset for cards up to 8 GB delivered 18% more FPS and used 0.4 GB less VRAM in one city flight. This is useful guidance for an 8 GB card, but it is not an RTX 4060 benchmark and does not predict this PC's FPS.
- The ZIP's `driver_threads.rs` was adapted here. The much larger `drivercache.rs` is tightly coupled to Vodka's different RAM controller, pipeline scheduler and startup hooks. This branch does **not** claim that file is integrated; a safe port needs to map those contracts to LARP's current memory-pressure and pipeline APIs and then compile/test them.
- [PC Games Hardware's Tequila report](https://www.pcgameshardware.de/GTA-6-Spiel-55239/News/C-Port-Tequila-Ray-Tracing-GeForce-RTX-1563301/) covers the project's ray-tracing work; Tequila's current recommended-configuration guide is the better source for its latest cross-vendor hardware and memory recommendations.

## Validation status

The branch's source changes and unit tests are committed, but a full Windows build and in-game benchmark on the exact RTX 4060 + i5-13400F machine are still required. No FPS gain is claimed until that hardware is tested.