# LARP

See [OptiScaler-ILION frame-generation integration](OPTISCALER-ILION.md) for automatic ILION discovery, Streamline input routing, and configuration.

See [FSR native game-input audit](docs/fsr-input-audit.md) for the actual D3D12 resources passed to FSR and the optional `LARP_FSR_INPUT_AUDIT=1` telemetry.

## Build on Windows

Use 64-bit Windows PowerShell 5.1 from the repository root:

```powershell
.\build.ps1
```

On the first run, the script checks for the exact MSVC components needed by the Rust `x86_64-pc-windows-msvc` target. If they are missing, it asks for UAC approval and downloads the official Microsoft Visual Studio Build Tools bootstrapper. It installs only:

- `Microsoft.VisualStudio.Component.VC.Tools.x86.x64` — MSVC compiler, linker and x64/x86 libraries.
- `Microsoft.VisualStudio.Component.Windows11SDK.26100` — Windows headers, SDK libraries and tools.

It does not install the Visual Studio IDE, the full C++ workload, CMake, ATL/MFC, ARM64 tools, or optional/recommended workloads. Existing Visual Studio or Build Tools installations that already contain both components are reused.

The build runs inside `VsDevCmd.bat`, which provides the compiler/linker and SDK environment only to the build process. It does not permanently change the user's or system's `PATH`, `LIB`, or `INCLUDE` variables.

To build both the standard x86-64-v3 binary and the AMD Zen 5 binary:

```powershell
.\build.ps1 -Zen5
```

The direct `cargo build --release -p larp` command remains available when run from a Visual Studio Developer PowerShell/Command Prompt that already has the MSVC environment initialized. For a normal PowerShell window, use `build.ps1` so prerequisite detection and environment setup happen before Cargo starts.
