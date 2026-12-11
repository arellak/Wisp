# ADR-001: Cargo workspace layout and crate boundaries

- Status: Accepted (2026-12-11)
- Issue: [#2](https://github.com/arellak/Wisp/issues/2)

## Context
Wisp is a lightweight replacement for Docker Desktop on Windows, written in Rust. It has several binaries: a host daemon, a GUI, a CLI and an agent that runs inside the Linux distro. They share types (config, IPC protocol, platform abstraction). Keeping everything in one Cargo workspace lets one commit change the protocol and every side of it together. The main dev machine runs Windows, so tooling must not depend on bash-only scripts.

## Decision
- One repository with one Cargo workspace (`resolver = "3"`, edition 2024) and this layout:
  ```
  crates/
    wisp-core/        config (TOML), paths, errors, tracing/log setup, shared types
    wisp-ipc/         control protocol types + named-pipe client/server (wispd <-> GUI/CLI)
    wisp-platform/    Platform trait: VM/distro lifecycle, resource limits, disk; `wsl` backend (later `macos`)
    wisp-engine/      Docker API relay, Windows path translation, host.docker.internal, activity tracking, docker contexts
    wispd/            per-user host daemon: engine supervisor, \\.\pipe\wisp_engine, \\.\pipe\wisp, tray icon
    wisp-cli/         `wisp` binary: start/stop/status/logs/doctor/disk/migrate/config
    wisp-gui/         Slint desktop app, started on demand
    wisp-agent/       Linux binary inside the distro: supervises containerd + dockerd, transport endpoint, reclaim
    wisp-migrate/     Docker Desktop detection and import
  xtask/              cargo xtask: check, build-distro, fetch-cli, bench, dist, roadmap-sync
  distro/             rootfs recipe: Alpine minirootfs, pinned Moby static binaries, wsl.conf, daemon.json defaults
  installer/          WiX/MSI sources
  docs/               ARCHITECTURE.md, adr/, research/, benchmarks.md, guide/
  ```
- Binary crates stay thin: `main.rs` wires things together, and logic lives in library crates so it can be tested without a running engine.
- Shared dependency versions go in `[workspace.dependencies]`, and shared lints in `[workspace.lints]`.
- Repo tasks use the `cargo xtask` pattern (a Rust binary in `xtask/`, aliased in `.cargo/config.toml`). There are no shell or PowerShell build scripts.
- `wisp-agent` is built for `x86_64-unknown-linux-musl`, and every other crate for `x86_64-pc-windows-msvc`. Crates that only make sense on one OS gate their code with `cfg(target_os)`, so `cargo check --workspace` passes on Windows.

## Alternatives considered
- Several repositories (daemon, GUI, distro): the protocol would drift between them.
- Scripts via `just` or `make`: an extra tool to install, and poor on Windows. xtask needs only cargo.
- One big binary (daemon + GUI): the GUI's memory would stay resident, which defeats the main goal (#10).

## Consequences
- Cross-compiling the agent to musl needs a linker on Windows (see #9 and #22).
- `cargo xtask check` (#16) is the single entry point for local checks.

## Related
- Implemented by [#13](https://github.com/arellak/Wisp/issues/13). Related: [#9](https://github.com/arellak/Wisp/issues/9) (toolchain), [#22](https://github.com/arellak/Wisp/issues/22) (agent cross-build).
