# Architecture

Wisp is the Rust host side around an unmodified Docker engine. Every component below is Rust. Go is reserved for the host-side helper of the later opt-in HCS backend, which runs as a separate process behind `EngineHost` ([ADR-015](adr/015-implementation-language.md)). The decisions behind this document are in [adr/](adr/README.md); the plan is in issue [#1](https://github.com/arellak/Wisp/issues/1).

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

## GUI container detail

The container detail view (#49) runs one service on the GUI's services thread, `wisp_gui::services::docker::detail_service`. It owns every stream the view opens and talks to the Docker API only while wispd reports the engine as `Running`.

- **Lifecycle:** opening a container starts an inspect and a followed log stream; the stats stream runs only while the Stats tab is visible. Closing the view, leaving the Containers page, or the engine leaving `Running` drops every stream. When the engine runs again, the log resumes after the newest line shown, so no line repeats.
- **Logs:** batches go to the UI at most every 50 ms, and at most two batches wait to be applied; past that the service keeps only the newest 10 000 lines and counts the rest as dropped. The UI keeps a 10 000-line ring buffer (`state::logs::LogBuffer`), parses ANSI SGR colors, and searches it. "Since" is computed on the engine's clock (`/info` `SystemTime`), not on Windows' clock (#86).
- **Open terminal:** runs `docker --host npipe:////./pipe/<docker pipe> exec -it <id> sh -c "command -v bash >/dev/null 2>&1 && exec bash || exec sh"`, which picks bash when the image has it. `docker.exe` is the bundled CLI (`<data>\bin`, then the install's `bin`, then `PATH`). The `--host` flag targets the same pipe as the `wisp` context but does not need the context to exist. With Windows Terminal installed (`wt.exe` on `PATH`), the command opens in a new tab (`wt.exe new-tab --title "<name> (Wisp)" …`); otherwise it starts in a new console window (conhost).
- **Save:** "Save" writes the visible log, with timestamps when they are shown, to `%USERPROFILE%\Downloads\<name>-<yyyymmdd-hhmmss UTC>.log`. The buffer holds the newest 10 000 lines.

## GUI volumes and networks

The Volumes and Networks pages (#51) send their requests to the action service, which refuses them while wispd does not report the engine as `Running`.

The [scheduled volume backup guide](guide/volume-backups.md) covers setup, retention and restore. The standard daemon checks local schedules once a minute while the engine runs. A due schedule launches `wisp-gui --scheduled-backups` without initializing Slint. The worker takes an exclusive lock in the user's state directory and exports one volume through the existing read-only helper.

- **In use:** a volume's users are the containers that mount it by name, counted from the containers list, so the column follows the events feed. Sizes come from `GET /system/df?verbose=1` when "Measure sizes" is clicked, not on every refresh, because the engine walks every volume to measure it.
- **Prune:** "Unused anonymous volumes" is `docker volume prune`; "All unused volumes" adds `all=true`, which also removes named volumes. The dialog lists what each choice removes and how much space it frees when sizes were measured.
- **Export and import:** a helper container that is created but never started mounts the volume at `/wisp-vol` (no network, read-only for an export). An export streams `GET /containers/{id}/archive?path=/wisp-vol/.` into `<file>.part` and renames it when complete; an import streams the file into `PUT /containers/{id}/archive?path=/wisp-vol`, creating the volume when it does not exist. The helper uses the smallest local image, or an empty image imported for the purpose and removed again. Files, modes, owners, mtimes and links round-trip; the volume's root directory keeps the time of the import.
- **Networks:** `bridge`, `host` and `none` cannot be removed and are never sent. Create makes a bridge network with an optional IPv4 subnet and gateway. The detail lists the connected containers and their addresses from `GET /networks/{id}`; connecting or disconnecting a container does not refresh the list.

## GUI Compose projects

The Compose page (#52) groups containers by their `com.docker.compose.*` labels and runs the bundled compose CLI for project actions, through `wisp_gui::services::compose`, which starts nothing while wispd does not report the engine as `Running` (compose would start it itself).

- **CLI:** the standalone `docker-compose.exe` from `<data>\bin`, the install's `cli-plugins`, `%USERPROFILE%\.docker\cli-plugins` or `PATH`; otherwise `docker.exe compose`. It gets `DOCKER_HOST=npipe:////./pipe/<docker pipe>` and no `DOCKER_CONTEXT`, so it targets Wisp's engine whatever context is current, and runs without a console window (`CREATE_NO_WINDOW`). Paths are passed as separate arguments, never through a shell, so spaces and non-ASCII characters need no quoting.
- **Actions:** `--project-name <name>`, plus `--file` for every recorded config file and `--project-directory <working_dir>` while they exist, then `up --detach`, `pull`, `restart`, `stop` or `down [--volumes]`. Output streams into the run dialog (at most every 50 ms, newest 5 000 lines kept); closing the dialog leaves the action running and a toast reports the result. Cancel kills the process. One action runs at a time.
- **Missing files:** when a config file is gone, Up and Pull are disabled. Stop, Restart and Down still work with the project name alone, because compose finds the containers, networks and volumes by their labels.
- **Detail:** the services list reuses the containers table cells; a double-click opens the container's own detail. The log is `compose logs --follow --tail 500 --ansi always`, so lines carry compose's colored service prefixes, parsed like container logs. It ends when no container of the project runs and starts again after the next successful action or when the engine runs again.
- **Limits:** the project's CPU and memory are not shown yet. Projects are only known while they have containers: after `down`, a project leaves the list. Profiles, `--env-file` and other options given on the original command line are not recorded in the labels and are not passed again.
