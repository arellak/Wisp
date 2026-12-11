# ADR-007: Platform abstraction for a later macOS backend

- Status: Accepted (2026-12-11)
- Issue: [#8](https://github.com/arellak/Wisp/issues/8)

## Context
The owner wants Windows first and macOS later (M6). On macOS there is no WSL, so the engine must run in a VM (Apple Virtualization.framework). Designing the abstraction now avoids a rewrite later.

## Decision
- `wisp-platform` defines the OS-specific surface as traits:
  - `EngineHost`: install or upgrade the engine image, start, stop, state, and an exec channel to the agent.
  - `Transport`: open a byte stream to `dockerd` inside the guest (#17).
  - `ResourceControl`: apply memory and CPU caps, trigger reclaim, report VM-level usage.
  - `DiskControl`: report size, compact, make sparse.
  - `HostPaths`: translate host paths to guest paths (Windows `C:\x` → `/mnt/c/x`; macOS a virtiofs mount).
  - `Endpoints`: the local endpoint kind (named pipe vs. Unix socket) for the Docker and control APIs.
- The Windows implementation is `wsl` (module `wisp_platform::wsl`). `macos` is added in #71.
- Everything above the traits (relay, IPC, GUI, CLI, migration) is platform-agnostic, apart from clearly isolated `cfg` blocks.
- `wisp-agent` is shared. The guest is Linux on both platforms.

## Alternatives considered
- Writing Windows-only code now and abstracting later: the WSL assumptions would leak everywhere (paths, `wsl.exe`, named pipes).

## Consequences
- There is some indirection now that has only one implementation. Keep the traits minimal and grow them with real needs.

## Related
- Related: [#24](https://github.com/arellak/Wisp/issues/24), [#70](https://github.com/arellak/Wisp/issues/70), [#71](https://github.com/arellak/Wisp/issues/71).
