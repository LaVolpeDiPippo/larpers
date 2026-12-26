# OptiScaler-ILION integration

This branch can pass LARP's existing frame-generation inputs to OptiScaler-ILION on Windows. The bridge loads ILION as **OptiScaler.dll** and keeps NVIDIA's real **sl.interposer.dll** as the Streamline implementation. Do not rename OptiScaler.dll to sl.interposer.dll.

## Install and configure ILION

Place OptiScaler.dll beside the title executable passed to `larp run`, or in that folder's `plugins` or `OptiScaler` subfolder. It can also be placed beside larp.exe. For another installation path, set `LARP_OPTISCALER_PATH` to the full path of OptiScaler.dll or to the directory containing it.

In the OptiScaler.ini beside OptiScaler.dll, select Streamline as the FG input and choose an output implementation that is actually installed and supported by the machine. For an AMD GPU, FSR frame generation is a typical output choice:

```ini
[FrameGen]
Enabled=auto
FGInput=DLSSG
FGOutput=FSRFG
```

Keep `Enabled=auto` (or omit it) so ILION follows the on/off state that LARP sends. Do not leave `FGOutput` at `NoFG`; choose a valid installed output. The input must be `DLSSG`: ILION hooks the Streamline DLSS-G entry points and interprets them as the game's FG input, even though the generated frames are produced by ILION's selected output.

## Streamline runtime

The original Streamline runtime must remain installed separately from OptiScaler. LARP looks for it in the title folder's `streamline` or `dlss` subfolder, beside OptiScaler, and beside larp.exe. The runtime folder should contain:

- `sl.interposer.dll`
- `sl.common.dll`
- `sl.dlss_g.dll`
- `sl.reflex.dll`
- `sl.pcl.dll`

An explicit `LARP_STREAMLINE_DIR` or existing `LARP_DLSS_PATH` takes precedence over automatic discovery.

## What the bridge does

When OptiScaler.dll is found, LARP loads it early, before creating its host D3D12 device. Unless `LARP_FG_BACKEND` is explicitly set to another backend, LARP selects its existing Streamline backend. On presents, that backend sends:

- `slSetConstants`: the title camera, projection, jitter, and motion-vector scale.
- `slSetTagForFrame`: the depth and motion-vector resources produced from LARP's upscaler dispatch.
- `slDLSSGSetOptions`: the requested frame-generation state and interpolation count.

ILION hooks those Streamline functions. With `FGInput=DLSSG`, its `FGFollowsGame` path follows LARP's on/off request and consumes the depth/motion-vector inputs. This is why ILION must be loaded separately, before the D3D12/Streamline device is initialized.

If LARP has no explicit `frame_generation` setting and no `LARP_FRAME_GENERATION` environment override, detection of ILION requests one generated frame per game frame (2x). An explicit LARP choice always wins: for example, `frame_generation = off` or `LARP_FRAME_GENERATION=0` keeps FG off. Set `LARP_ILION_AUTO_FG=0` to disable only the automatic request. Setting `LARP_FG_BACKEND=ngx` or another non-Streamline value intentionally bypasses the ILION input bridge.

LARP must also have an active upscaler to obtain depth and motion vectors. On AMD, keep LARP's FSR upscaler enabled; disabling the upscaler means the FG input resources are unavailable.

## Diagnostics and limits

The LARP log should report that OptiScaler/ILION was loaded and that Streamline is the selected backend. During rendering, look for the Streamline message that depth and motion vectors were tagged. If ILION does not start FG, first verify `OptiScaler.ini` (`FGInput=DLSSG`, `FGOutput` not `NoFG`, and `Enabled=auto`), then verify the Streamline runtime files and that the title's upscaler is active.

The integration is implemented in LARP; it does not modify the upstream ENE4S/Optiscaler-ILION repository. Windows/D3D12 runtime validation with a real title and the matching OptiScaler/Streamline binaries is still required.
