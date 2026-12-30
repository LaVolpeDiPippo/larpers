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
- ABI: two C-ABI exports with caller-owned slices. Both Blood kernels allocate no heap memory,
  starts no tasks, performs no I/O, and does not call GPU APIs.
- Fallback: if the DLL is unavailable, has the wrong export, or rejects a buffer layout, Rust
  executes the original implementation.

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

- `LARP_BLOOD_IMDCT=1`: enable the Blood IMDCT path.
- `LARP_BLOOD_DLL=<absolute path>`: override the DLL location.

The DLL is loaded at most once and remains loaded for the process lifetime. If it cannot be loaded,
the Rust transform is used.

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
5. Keep Blood enabled only if the DLL path passes correctness and improves measured end-to-end
   performance without regressions.

No GPU-facing code has been moved to Blood because the D3D12 backend, COM interfaces, resource
lifetimes, and queue/fence integration are host-specific. Blood's `pkg/gpu` is a backend-neutral
contract; it does not replace LARP's existing D3D12 implementation.
