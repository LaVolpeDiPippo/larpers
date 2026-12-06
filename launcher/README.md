# Vesper Launcher (Windows)

A small Windows PowerShell GUI for configuring a local Vesper build, preparing the
game's shaders and D3D12 pipelines, and launching the title.

## Requirements

- Windows 10/11.
- A built Vesper executable (normally `target\\release\\vesper.exe`).
- The game's own executable and extracted game/dump directory.
- PowerShell 5.1 or newer.

## Start

From the repository root:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\launcher\Start-Vesper.ps1
```

The launcher stores the selected paths in the repository-root `vesper.toml`.
That file is ignored by Git and contains only local paths, not game data.

## Paths

- **Vesper executable**: the built `vesper.exe`.
- **Game executable**: exact title executable; used by `warm --title-exe` and `run`.
- **Game folder / dump**: folder scanned by `vesper shaders` and used as
  `[paths].game_dir`.
- **Profile folder**: optional folder containing the game's `profile.toml`
  and its verified pipeline table. If left blank, Vesper performs its normal
  profile discovery beside the title and in its profile caches.
- **Shader/pipeline cache**: Vesper's derived cache directory.
- **Data/saves**: persistent title data directory, kept separate from disposable cache.
- **AMD FidelityFX**: optional SDK DLL directory for features that require it.

All cache and data paths should remain outside the source repository, matching
Vesper's asset policy.

## Actions

**Preload shaders + pipelines** runs these operations in order:

1. `vesper shaders <game-folder> --jobs N` — translates discovered shader
   containers into Vesper's shader cache.
2. `vesper warm --title-exe <game.exe> --jobs N` — builds known host D3D12
   pipelines ahead of gameplay. It uses the profile discovery and verification
   already implemented by Vesper and shares the AMD driver cache with normal runs.

**Avvia gioco** runs `vesper run <game.exe> --execute`.

The launcher does not fabricate pipeline entries: pipeline warming depends on
pipeline keys recorded by prior runs/profile data. A first run may therefore
have fewer pipelines to warm; run the title with pipeline-book recording as
documented by Vesper, then run the preload action again.

## Notes

- The launcher is a frontend for Vesper's existing commands; it does not change
  shader translation or driver behavior.
- Shader translation and pipeline warming can take a long time. Keep the
  launcher open until the operation completes.
- Logs from both commands are displayed in the launcher.
