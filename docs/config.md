# Configuration

Wisp reads `%APPDATA%\Wisp\config.toml`. With `WISP_HOME` set, it reads `%WISP_HOME%\config\config.toml` instead (used by tests). A missing file means all defaults.

Unknown keys produce a warning in the log and are otherwise ignored. Invalid values (for example `memory_high` above `memory_max`) are rejected. A running wispd keeps its last valid config in that case, and `wisp doctor` reports the error. Writes are atomic: the file is written to `.config.toml.tmp` first, then renamed.

wispd watches the file and applies changes live where possible. Settings that need an engine restart say so in the GUI.

## Defaults

```toml
[general]
start_at_login = true          # start wispd (tray only) at Windows login
notifications = true           # toast notifications

[engine]
lazy_start = true              # the first Docker API connection starts the engine
start_at_login = false         # start the engine itself at login, not just wispd
idle_timeout = "5m"            # stop the engine after this long without containers or clients; "0" = never
start_timeout = "1m"           # give up starting the engine after this long (min 5s)
keep_running_with_restart_policies = true  # containers with a restart policy keep the engine running

[resources]
# memory_max = "4GiB"          # hard cap for the engine and all containers (cgroup memory.max, min 256MiB)
# memory_high = "3GiB"         # soft limit: reclaim starts above this (cgroup memory.high)
# swap_max = "1GiB"
# cpus = 2.0                   # CPU quota in cores (cgroup cpu.max)
reclaim = "gentle"             # off | gentle | aggressive: give freed memory back to Windows

[docker]
manage_context = true          # create the `wisp` docker context and keep it up to date
serve_default_pipe = false     # also serve \\.\pipe\docker_engine when no other process owns it
inject_host_docker_internal = true
[docker.daemon]                # merged over Wisp's dockerd defaults (see ADR-010); protected keys are refused

[ui]
theme = "system"               # system | light | dark
# window = { x = 100, y = 80, width = 1180, height = 720 }  # written by the GUI on close, physical pixels

[updates]
check = true
channel = "stable"             # stable | beta
```

Durations are written as `90s`, `5m`, `1h30m`, `1h 30m`, `2d` (units `ms`, `s`, `m`, `h`, `d`) or plain seconds; `0` means zero. Sizes accept `B`, `KiB`, `MiB`, `GiB`, `TiB` or plain bytes. `K`/`KB`, `M`/`MB`, `G`/`GB` and `T`/`TB` are treated as the same **binary** units (1 GB = 1 GiB), matching how Docker and WSL read memory sizes. Decimals are allowed (`1.5GiB`); values above 2^64 bytes are rejected. Sizes are written back exactly (`4GiB`, or plain bytes such as `1000001B`).

## Environment variables

| Variable | Effect |
|---|---|
| `WISP_HOME` | Put config under `<dir>\config` and data under `<dir>\data` |
| `WISP_RESOURCES` | Directory with bundled resources (distro tarball, CLI binaries); default: next to the executable |
| `WISP_LOG` | Log filter, e.g. `debug` or `wispd=debug,wisp_engine=trace` |

## Data layout

```
%LOCALAPPDATA%\Wisp\
  distro\     ext4.vhdx of the `wisp` WSL distro
  logs\       wispd.YYYY-MM-DD.log, wisp-cli.…, wisp-gui.…, kept 7 files per app
  cache\
  state\      runtime state (migration progress, installed versions)
  diag\       diagnostics bundles
  bin\        bundled docker CLI
```
