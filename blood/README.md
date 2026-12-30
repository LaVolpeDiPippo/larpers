# Blood CPU backend (experimental)

This directory contains small, opt-in Blood CPU kernels used by the XMA audio decoder.
It is loaded as an optional native DLL by the Rust XMA decoder.

## Scope

- Ported: the table-driven radix-2 IMDCT hot loop and the symmetric XMA window-overlap kernel
  in `crates/larp-formats/src/xma.rs`.
- IMDCT FFT butterfly stages use `std.simd.f64x4` (four double-precision butterflies per
  iteration); the two narrowest stages and the bit-reversed pre/post rotations remain scalar.
- Window overlap uses `std.simd.f32x8` (eight sample pairs per iteration), including a reversed
  lane permutation for the mirrored half.
- Kept in Rust: audio packet parsing, VLC decoding, channel state, PCM conversion,
  DirectStorage, shader translation, D3D12/COM, hooks, and all other runtime code.
- BCPack rANS and BC7 decompression remain in Rust: their existing AVX2/POPCNT and BMI2 paths
  are already architecture-specific, so replacing them without measured evidence could regress.
  Texture detiling also remains Rust because its hot path is memory-copy/parallelism bound.
- ABI: two C-ABI exports with caller-owned slices. Both Blood kernels allocate no heap memory,
  start no tasks, perform no I/O, and call no GPU APIs.
- Fallback is per export: if the DLL or a specific export is unavailable, or rejects a buffer
  layout, that operation executes the original Rust implementation.

This is not a claim that Blood is faster. Rust already caches the trigonometric tables and uses
stack scratch for the supported 128/256/512-sample transforms. The port is opt-in so it can be
measured against that baseline on the same machine.

## Build

Install the native Windows x64 Blood release (currently v0.0.28) and its prerequisites. Blood's
Windows x64 target is experimental in 0.x; see
[Blood's Windows guide](https://github.com/anomalyco/blood/blob/dev/docs/windows-bootstrap.md).

From the repository root, build the Rust runtime and the optional Blood DLL:

```powershell
.\build.ps1 -Blood
```

This writes:

- `target\release\larp.exe` (and the normal Rust build outputs)
- `target\release\larp_blood.dll`
- `target\release\larp_blood.h`

To build only the DLL after the Rust runtime is already built:

```powershell
.\scripts\build-blood.ps1
```

The generic x86-64-v3 DLL is always built. With `-Zen5 -Blood`, the builder also probes the
 installed Clang and, when it supports `znver5`, produces
 `target\release\larp_blood_znver5.dll`. The launcher selects it only after the same CPU/OS
 feature check that selects `larp-znver5.exe`; otherwise it keeps the portable DLL.
 Clang added `-march=znver5` support in LLVM 19, so older toolchains safely skip this extra DLL.

The Blood package's focused test is:

```powershell
blood test blood\imdct
```

## Run

Use the separate batch launcher:

```powershell
.\launcher\Start-Larp-Blood.bat
```

It sets `LARP_BLOOD_IMDCT=1` and points `LARP_BLOOD_DLL` at
`target\release\larp_blood.dll`. The usual `launcher\Start-Larp.bat` is unchanged and always
uses the Rust path unless the environment is explicitly configured.

The runtime also supports these environment variables:

- `LARP_BLOOD_IMDCT=1`: enable both Blood XMA CPU kernels (IMDCT and window overlap).
- `LARP_BLOOD_DLL=<absolute path>`: override the DLL location.

The DLL is loaded at most once and remains loaded for the process lifetime. Each unavailable
export independently falls back to its Rust implementation.

## Validation still required

On a Windows x64 machine with Blood installed:

1. Run `blood test blood\imdct`.
2. Run the forced DLL test with `LARP_BLOOD_DLL` pointing to the generated DLL:
   `cargo test --release -p larp-formats blood_imdct_matches_the_direct_sum_when_requested -- --ignored --nocapture`.
   Unlike the normal fallback test, this fails when the DLL cannot be loaded and checks all
   supported transform sizes against the direct-sum reference and the window-overlap export
   against its scalar reference.
3. Run the regular `fast_imdct_matches_the_direct_sum` test with `LARP_BLOOD_IMDCT=1` set
   to verify the normal opt-in dispatch path.
4. Compare `xma_throughput` and in-game frametimes with Blood disabled/enabled, interleaving runs.
5. Compare the isolated kernels without the full decoder's VLC and packet costs:
   `cargo test --release -p larp-formats blood_xma_kernel_throughput -- --ignored --nocapture`.
   It prints Rust/Blood nanoseconds and speedup for each IMDCT and overlap size.
6. Keep Blood enabled only if both isolated kernels and end-to-end XMA decode improve on the target
   machine without regressions.

No GPU-facing code has been moved to Blood because the D3D12 backend, COM interfaces, resource
lifetimes, and queue/fence integration are host-specific. Blood's `pkg/gpu` is a backend-neutral
contract; it does not replace LARP's existing D3D12 implementation.
