# LARP Ultimate — integration roadmap

Base: `LaVolpeDiPippo/larpers` branch `main` at the time `larp-ultimate` was created.
Target hardware: Windows x64, AMD RDNA4 Radeon RX 9060 XT (16 GB), D3D12.

This branch is an integration track, not a blind replacement of the current code. Keep the existing local changes (launcher, diagnostics, pipeline handling and PresentX queue work) and port upstream changes in small, reviewable groups.

## Release audit: LarpCity AMD 1.2.4 → 1.3.1-amd-rc.1

The upstream comparison contains 151 commits and 149 changed paths. The 1.3.1 AMD build is a test release candidate, not a stable release. The major groups to audit and port are:

- [ ] **Stability and D3D12 ordering:** sparse-unmap ordering after copy-queue writes (#2378, #3219), fence lifetime while queued/waited (#3033), big-block realloc bookkeeping (#2537), descriptor-table bounds (#3844), enhanced-barrier scope normalization (#2389), ray-tracing index sizing (#2282), readback synchronization (#1774), and later queue/fence regressions.
- [ ] **AMD memory and uploads:** pack small host copies into 256 KiB heaps on AMD adapters with a reported budget below 10 GB (#3169); retain the AMD `LARP_OWNED_SLAB` fallback; audit staging/upload arena reclamation and residency priority before enabling any new policy on 16 GB adapters. Do not apply a low-memory-only path unconditionally.
- [ ] **Shader translation/cache:** scoped shader-cache keys (#3099, #3683, #3875, #3755, #4129), AMD wave32 retry identity, the CFG simplification pass (#3758) only with its required full cache invalidation, and correctness fixes that affect AMD (SSR 4x4 squares #3251, typed buffer format support #4179, negative ray-query TMin #3586). Preserve the current cache folder where keys remain byte-identical.
- [ ] **CPU/loading performance:** archive reads about 4x faster (#3951), less CPU work in the submit path (#1230, #1557, #1448, #2338, #2226, #3986), and prevent pipeline workers compiling the same new shader twice (#4434).
- [ ] **FSR / frame generation:** retain AMD's FSR runtime and version pin, verify FSR FG pacing, preserve the camera/reprojection fixes relevant to Streamline without regressing AMD FidelityFX, make missing runtime errors actionable (#4191), and ensure the HUD distinguishes native from generated FPS correctly.
- [x] **Session watch:** ported the once-per-minute FPS/GPU-wait/memory-pool monitor; enabled by default, disabled with `LARP_SESSION_WATCH=0`/`off`/`false`/`no`. It is diagnostic only and does not change budgets.
- [x] **Streaming starvation warning:** when a non-default `--stream-budget` leads to at least 10,000 streamed-load refusals in one report period, LARP emits one actionable warning naming the configured budget and how to raise it or return to automatic.
- [x] **Missing FSR/DLSS runtime hint:** when neither upscaler can be prepared and neither runtime folder exists beside `larp.exe`, the startup log now explains the FULL-versus-UPDATE package requirement; no runtime loading policy changed.
- [ ] **Other logs and diagnostics:** clear version/system/GPU header in `play.log`, crash instruction/register details (#3345), robust `zip-logs` including pipeline notes and `BUILD.txt`, and remaining runtime/streaming telemetry.
- [ ] **Display/game settings:** F10/INI rows for vignette, film grain, lens flares, motion blur, HDR output/paper-white/peak brightness, plus four per-camera FOV rows (#3929). Keep experimental title-build-specific hooks gated and default to the game's original image.
- [ ] **Input/audio/other:** Classic PC aircraft W/S throttle (#3864), flight-trigger fixes (#3212), Opus empty-drain fix (#2036), spatial audio fallback (#3179), optional CPU reverb bypass (#2023), and any additional AMD-relevant input fixes.
- [ ] **Build/package:** preserve FSR/FG runtime folders in FULL packaging, keep UPDATE semantics clear, isolate user overrides in `user.ps1`/`user.env` rather than editing the generated launcher script, and remove build-machine paths from binaries/logs.

### AMD caveats from 1.3.1-amd-rc.1

The release notes explicitly say that translated AMD shader programs remain byte-identical to 1.3.0 (1,110/1,110 on a 64-lane AMD host), so this update should reuse pipelines after one re-translation. It does **not** claim to fix AMD black roads/blocky shadows, tree flicker/outlines, FSR frame-generation pacing, pause/map closing, long-session FPS collapse, or audio crackle. Do not mark those bugs fixed just because a change is present in the NVIDIA release.

## Menu, map, phone and in-game UI stall — still open

Tracked upstream: [larpcity/larp#2094](https://github.com/larpcity/larp/issues/2094).

Related queue-ordering candidate: [larpcity/larp#4032](https://github.com/larpcity/larp/pull/4032).

- [x] Port the core PresentX wait-scoping fix into this repository's `main`: only the presenting queue may override its unmet wait; unrelated compute/direct queues remain gated. The local port also has the 120-present liveness backstop. The current local deterministic test covers a fence `Held::Wait`, but not yet the upstream `Held::Value` case.
- [x] Add deterministic local `Held::Value` coverage for both same-kind DIRECT and different-kind COMPUTE non-presenting queues. The test injects the memory-value result and verifies an unrelated present cannot release that queue before its own wait is satisfied.
- [ ] Add/execute a Windows D3D12 hardware address-wait test comparable to upstream #4032 and then retest the real menu/map stall in-game; upstream's test passed on RTX 5070 Ti, but no in-game confirmation exists.
- [ ] Do not call #2094 fixed: it remained open and had reports on v1.3.0, including AMD. Symptoms vary: delayed/empty menu or map, frozen/gray image while audio/presents continue, shop UI failing to appear, and map/phone transitions stuck.
- [ ] Capture a synchronized reproduction trace: frame/draw count, GPU busy and GPU time, PresentMon present rate, dedicated/shared VRAM budget, process private bytes/working set, system commit and pagefile activity, stream-pool use/refusals, plus queue/fence progress at the exact menu/map input time.
- [ ] A few reporters found relief by increasing `stream_budget` from 2000 to 2500–2800 MB; another used a 30 FPS game cap. These are workarounds, not a proven root-cause fix. Do not impose a hard FPS or memory cap by default, especially on the RX 9060 XT 16 GB target. Test one variable at a time and measure the trade-off.
- [ ] Retest with FSR frame generation both on and off, proprietary AMD swap chain both on and off, and with default versus measured stream budget. Separate present-queue deadlocks from streaming starvation and GPU saturation.

## XStore / purchased add-on compatibility

- [ ] Investigate why an add-on purchased on Xbox is not recognized in the offline Windows build; establish whether that Xbox purchase actually maps to an entitlement/package license available to this PC installation.
- [ ] Document the platform boundary and supported ownership path. Xbox purchase ownership is not proof that the Windows/XStore API can see a PC package entitlement; do not infer one from the Store ID alone.
- [ ] Implement only genuine entitlement discovery/validation exposed by the platform or supplied by an authenticated license record, with explicit logging for unavailable/offline identity.
- [ ] Keep unverified add-ons unlicensed. Do not convert a configured Store ID, a local text file, or an arbitrary plugin response into a positive ownership result.

The supplied unlocker package contains a proxy `xinput1_4.dll`, a loader for arbitrary `.dll`/`.asi` files, and an `xstore-durables.dll` plugin that reads Store IDs and makes the offline XStore stub return a valid result for those IDs by delegating through LARP's own package-license path. Its behavior is an entitlement override, not a check of the user's purchase. The safe target is native, authenticated entitlement handling—not embedding that override.

## Validation gates

- [ ] Rebase each port onto this branch and retain the local launcher and PresentX changes.
- [ ] Run formatting, Windows MSVC workspace tests, diagnostics build, release build, and the project's shader/cache correctness tests.
- [ ] Record shader/pipeline cache impact explicitly for every shader or translator change.
- [ ] Do not mark performance, menu stability, FSR pacing, or add-on recognition as verified until tested on the RX 9060 XT and the user's actual game build.
