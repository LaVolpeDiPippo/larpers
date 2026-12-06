# LARP Launcher (Windows)

This is a standalone launcher for the LARP AMD 1.1.8 source tree. It does not depend on Vesper.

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

## Actions

**Avvia LARP** runs:

```text
larp.exe run "<game-folder>\game_scarlett_master.exe" --console series-s|series-x --execute
```

**Precarica shader + pipeline** runs the same LARP command with `LARP_PRELOAD=1`. Per LARP's documented behavior, this visits pipelines listed by earlier runs, saves their list and compiled blobs, then exits before input. It is not a guaranteed cold-start compile of every possible pipeline: launch the game normally at least once first so LARP can record the pipelines seen during play. The optional thread selector sets `LARP_PRELOAD_THREADS`; **Automatico** leaves LARP's CPU/RAM-aware default untouched.

## Source build vs. ready-to-run package

The supplied source ZIP does not contain a compiled Windows executable or the packaged `bin\` runtime folders. In a source checkout, build the executable with:

```powershell
cargo build --release -p larp
```

The launcher then detects `target\release\larp.exe`. For a ready-to-run package, it detects `bin\larp.exe` and the adjacent runtime folders.

The launcher has not been runtime-tested on Windows in this environment.
