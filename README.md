# LARP — NVIDIA profile

This branch is the NVIDIA-targeted profile based on `mainv3`, with the OptiScaler-ILION integration preserved. Its target machine profile is an NVIDIA GeForce RTX 4060 (8 GB) with an Intel Core i5-13400F and 16 GB of system RAM.

See [NVIDIA RTX 4060 + Core i5-13400F profile](NVIDIA-RTX4060-I5-13400F.md) for the hardware-specific scheduling, memory policy, optional NVIDIA driver-thread A/B setting and configuration notes.

See [OptiScaler-ILION frame-generation integration](OPTISCALER-ILION.md) for automatic ILION discovery, Streamline input routing and configuration.

## Build on Windows

Use 64-bit Windows PowerShell 5.1 from the repository root:

```powershell
.\build.ps1
```

On the first run, the script checks for the exact MSVC components needed by the Rust `x86_64-pc-windows-msvc` target. If they are missing, it asks for UAC approval and downloads the official Microsoft Visual Studio Build Tools bootstrapper. It installs only:

- `Microsoft.VisualStudio.Component.VC.Tools.x86.x64` — MSVC compiler, linker and x64/x86 libraries.
- `Microsoft.VisualStudio.Component.Windows11SDK.26100` — Windows headers, SDK libraries and tools.

It does not install the Visual Studio IDE, the full C++ workload, CMake, ATL/MFC, ARM64 tools or optional/recommended workloads. Existing Visual Studio or Build Tools installations that already contain both components are reused.

The build runs inside `VsDevCmd.bat`, which provides the compiler/linker and SDK environment only to the build process. It does not permanently change the user's or system's `PATH`, `LIB` or `INCLUDE` variables.

This branch builds the standard `target/release/larp.exe`; it does not select or produce the AMD Zen 5-specific `larp-znver5.exe`.

The direct `cargo build --release -p larp` command remains available when run from a Visual Studio Developer PowerShell/Command Prompt that already has the MSVC environment initialized. For a normal PowerShell window, use `build.ps1` so prerequisite detection and environment setup happen before Cargo starts.
