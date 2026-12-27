# Memory and GPU heap policy

LARP keeps its native streaming budgets and graphics quality. The controls below
change host-side retention and allocator heap sizes; they do not lower texture
quality, shader precision, or rendering resolution.

## Automatic memory pressure

The runtime samples Windows physical-memory and commit headroom once per
second. The default physical-RAM reserve is one eighth of installed RAM,
bounded to 768–2,048 MiB. The process-commit reserve defaults to 3,072 MiB.
Cache-pressure state has 1 GiB of recovery hysteresis so it does not flap at a
single threshold. A failed Windows memory query preserves the last pressure
state rather than declaring memory safe.

- `LARP_HOST_RAM_FLOOR_MB`: override the physical-RAM reserve; `0` disables
  the physical-RAM gate.
- `LARP_HOST_COMMIT_FLOOR_MB`: override the process-commit reserve; `0`
  disables the commit gate.

The commit value is the amount the current process can still commit, as
reported by `MEMORYSTATUSEX.ullAvailPageFile`. It is not the pagefile's
configured maximum size.

## Buffer heap sizing

The runtime uses smaller heaps where large reserves tend to stay mostly empty:

- `ReadBack` and `Shared`: 32 MiB heaps.
- `Card`: 32 MiB below 14 GiB of dedicated VRAM; otherwise 128 MiB.
- `Upload`: 64 MiB below 10 GiB of dedicated VRAM; otherwise 128 MiB.
- Fixed ray-tracing tile heaps remain 4 MiB.

`LARP_CARD_HEAP_MB` overrides the automatic `Card` heap size. Supported
values are `32`, `64`, and `128`. An unknown value is ignored and logged.

Completely empty `ReadBack` and `Shared` heaps are eligible for release after
10 seconds. The sweep skips a busy allocator and releases resources on a
background worker; active heaps and pieces are never trimmed.

## MIP read buffers

The bounded 128 MiB mip-read buffer pool is enabled by default to reuse
completed storage-read destinations without zeroing and committing fresh
buffers for every read. Set `LARP_MIPS_READ_POOL=0` to disable reuse.

Under memory pressure, inactive pool blocks are detached in batches whose
budget grows from 32 MiB to 128 MiB over successive one-second sweeps. The
pool lock is released before the blocks are deallocated; active reads are
never reclaimed.

## Upload staging

Each staging queue retains at most four idle spare upload arenas. During
physical-RAM or commit pressure, its current arena can also be released after
10 seconds, but only when no queued upload is waiting and every submission
that used the arena has completed.

- `LARP_UPLOAD_TAILS=1`: optionally pack uploads into the best-fitting
  unsubmitted tail of an existing arena. This is off unless explicitly set.

These policies should be compared with the same game scene, shader-cache
state, and frame-time capture. No expected FPS or RAM saving is guaranteed
without measurements on the target machine.
