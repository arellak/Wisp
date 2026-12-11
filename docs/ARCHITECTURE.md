# Architecture

Wisp is the Rust host side around an unmodified Docker engine. The decisions behind this document are in [adr/](adr/README.md); the plan is in issue [#1](https://github.com/arellak/Wisp/issues/1).

## Components

| Component | Kind | Runs | Responsibility |
|---|---|---|---|
| `wispd` | binary | per user, from login, resident | engine lifecycle, `\\.\pipe\wisp_engine` Docker API relay, `\\.\pipe\wisp-<sid>` control IPC, tray, idle timer, metrics |
| `wisp` | binary | short-lived | CLI over control IPC |
| `wisp-gui` | binary | on demand, exits on close | Slint GUI; IPC to wispd, Docker API through the relay pipe |
| `wisp-agent` | binary (Linux musl) | inside the `wisp` distro as root | supervises containerd + dockerd, cgroups, reclaim, transport endpoint |
| `wisp-core` | library | | config, paths, errors, logging |
| `wisp-ipc` | library | | control protocol types, codec, client/server |
| `wisp-agent-proto` | library | | wispd ↔ wisp-agent wire format: mux frames, control messages, vsock preamble ([agent-protocol.md](agent-protocol.md)) |
| `wisp-platform` | library | | traits `EngineHost`, `Transport`, `ResourceControl`, `DiskControl`, `HostPaths`, `Endpoints`; `wsl` backend |
| `wisp-engine` | library | | HTTP-aware Docker API relay, request rewriters (paths, extra hosts), docker contexts |
| `wisp-migrate` | library | | Docker Desktop detection and import |

## Workspace layout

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
  wisp-agent-proto/ sans-I/O wire format between wispd and wisp-agent
  wisp-migrate/     Docker Desktop detection and import
xtask/              cargo xtask: check, build-distro, fetch-cli, bench, dist, roadmap-sync
distro/             rootfs recipe: Alpine minirootfs, pinned Moby static binaries, wsl.conf, daemon.json defaults
installer/          WiX/MSI sources
docs/               ARCHITECTURE.md, adr/, research/, benchmarks.md, guide/
```

## Runtime

```
docker.exe / docker compose / IDEs ──▶ \\.\pipe\wisp_engine ──────────────┐
wisp-gui (Slint, on demand) ──┬── bollard ───────────────────────────────┤
                              └── wisp-ipc ──▶ \\.\pipe\wisp ─┐           │
wisp CLI ──────────────────────── wisp-ipc ───────────────────┤           │
                                                              ▼           ▼
                 wispd (tray · engine supervisor · relay with path rewrite · idle timer · metrics)
                                                              │  transport (ADR-011)
                                                              ▼
        WSL2 VM ─ distro "wisp": wisp-agent ─▶ containerd + dockerd ─▶ containers   (cgroup /wisp)
```

## Host path translation

Linux `dockerd` cannot read `C:\src`, so the relay rewrites host paths in request bodies before forwarding them. The mapping rules, rejected forms, error messages and test matrix are in [research/path-translation.md](research/path-translation.md) (#18); the code follows that document.

- `wisp_platform::host_path` parses each host-path form a Windows client sends into a typed `HostPath` (drive, WSL share, Linux path) or a `PathError` with the research's message. Parsing is backend-neutral.
- The `HostPaths` trait maps a parsed `HostPath` to a guest path and a guest path back to a Windows path for display. `wisp_platform::wsl::WslHostPaths` maps drives to the distro's `[automount] root` (`/mnt/<drive>`), maps `\\wsl.localhost\wisp\…` into the distro and rejects other distros (#72). Another VM backend (#75) brings its own `HostPaths`.
- `wisp_engine::rewrite` holds the Docker API side: `ApiRoute` matches `POST /containers/create`, `/volumes/create` and `/services/{create,{id}/update}` (any `/vX.Y` prefix); `PathRewriter` implements the `RequestRewriter` trait and rewrites `HostConfig.Binds`, bind `Mounts[].Source`, `local` volume `device` options with `o=bind`, and swarm service mounts. Failures are a `RewriteError` that renders as a Docker-style `400 {"message": …}`. The relay (#26) calls `rewrite_body` for matching routes.
- Responses are not rewritten (research §9); translation is idempotent, so inspect output fed back into create still works.

## Engine lifecycle

`NotInstalled → Stopped → Starting → Running → Stopping → Stopped`, plus `Failed(reason)`.

- The engine is stopped by default. The first Docker API connection starts it (lazy start).
- It stops after the idle timeout when no container runs and no client is connected.
- Stopping sends the agent a graceful `Shutdown`, then terminates the distro.
