# FSR: native game-input audit

LARP does not try to infer the scene from filenames, model assets, controller
buttons, or screenshots. The title has already rendered the scene. The
FidelityFX upscaler receives the game's actual colour, depth and motion-vector
textures, plus exposure and optional reactive / transparency-composition masks.
Those per-pixel buffers are the information FSR needs to reconstruct detail and
stabilise moving edges.

Frame generation has a separate camera path. On supported title builds, LARP
reads the active viewport record on the thread recording the upscaler dispatch,
checks its matrix and projection against the dispatch's near/far/FOV values,
and forwards the resulting camera axes and the depth/motion-vector inputs to
the selected frame-generation provider. Player movement is represented through
the resulting camera transform and the rendered motion vectors; controller
buttons are not a substitute for these image-space inputs.

## What the audit records

The FSR dispatch now compares the title-side FidelityFX resource description
with the actual D3D12 texture handed to the runtime. It records width, height,
format, resource dimension, mip count, sample count/quality, flags and state
for colour, depth, motion vectors, exposure, both optional masks and output.
It also records the render/output sizes, motion-vector resolution/jitter flags,
motion-vector scale, jitter, depth convention, exposure mode, frame time,
pre-exposure, reset, projection planes and field of view.

The first input contract is logged, and a new line is logged when any part of
that contract changes (for example resolution, format or resource identity
metadata). The audit warns when colour/depth/motion-vector/output textures are
smaller than the dimensions the dispatch says FSR will use, and when temporal
or projection parameters are non-finite. Optional masks being absent are
reported, not treated as an error.

Set `LARP_FSR_INPUT_AUDIT=1` to add a periodic detailed sample (every 120
upscaler dispatches). It is intentionally sampled rather than logged every
frame to avoid flooding VISE/runtime logs.

## Reading the result

- **Depth smaller than render size:** the game/port is not supplying enough
  depth pixels for the declared input resolution. Do not scale or fabricate
  depth; identify the source render-target allocation or dispatch metadata.
- **Motion vectors smaller than render size:** expected unless the context
  declares display-resolution vectors. If that flag is set, they must cover
  the output size.
- **Motion-vector scale or jitter changes:** compare the exact values with the
  title's resolution and its FFX context flags. A scale/space mismatch can
  cause ghosting or unstable edges even when the texture dimensions fit.
- **Non-finite frame time, jitter, scale, exposure or projection values:**
  investigate the game's dispatch and reset path before changing provider
  flags.
- **Resource metadata changes with a scene/quality change:** compare the
  frame immediately before and after the change. The audit is intended to
  expose which actual resources the title binds, not to guess at their
  semantic contents.

The audit is observational. It does not rewrite depth, motion vectors,
exposure, jitter, camera matrices, reactive masks or shader output. FSR quality
changes should only be attempted after the audit identifies a concrete input
contract error and a fix can be made at the point where the game produces that
input. Compare image sequences from the same scene, camera path and driver
before claiming an improvement.
