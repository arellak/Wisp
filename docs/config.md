# Configuration

Wisp reads `%APPDATA%\Wisp\config.toml`. With `WISP_HOME` set, it reads `%WISP_HOME%\config\config.toml` instead (used by tests). A missing file means all defaults.

Unknown keys produce a warning in the log and are otherwise ignored. Invalid values (for example `memory_high` above `memory_max`) are rejected. A running wispd keeps its last valid config in that case, and `wisp doctor` reports the error. Writes are atomic: the file is written to `.config.toml.tmp` first, then renamed.

wispd reads the file at start. Changes saved through wispd (GUI or CLI) take effect at once where possible; the others wait for the next engine start. wispd does not watch the file yet, so an edit by hand applies when wispd restarts.

## Editing and inspecting settings

`wisp config edit` opens a temporary TOML copy in `EDITOR` or Notepad. For an editor that normally returns immediately, set a wait flag such as `code --wait`. Save and close the editor. Wisp checks the values and rejects unknown keys or a concurrent change before saving. A running daemon writes the validated settings in its standard format, which drops comments. Offline edits retain the original formatting.

`wisp status` shows memory and cumulative CPU time for the running engine. When available, it names the active transport and the configured preference separately. In JSON, compare `active_transport` with `settings.transport`. `wisp doctor` reports the allocated engine disk size and free space on the host drive even with the daemon stopped.

## Container domains

Use the optional [container domains setup](research/container-domains.md) to
reach selected containers and Compose services through `.wisp.local`. The
`docker.domains` table defaults to empty. Adding names and changing their HTTP
or HTTPS ports through `wisp config edit` applies without restarting the engine.

## Shared WSL settings

Use `[resources]` for Wisp-only limits. The values in `%USERPROFILE%\.wslconfig` affect **every WSL 2 distro**. The Shared WSL settings row of `wisp doctor` reports configured values, which may differ from a running VM.

`wisp config wsl memory 8GB` previews a change without writing anything. Supported keys are `memory`, `swap` (MB or GB), `processors`, `vmIdleTimeout`, `networkingMode`, `autoMemoryReclaim` and `hostAddressLoopback`. The last two go in `[experimental]`. Use `--apply` to see the diff again and type `APPLY` in an interactive terminal. A changed file requires a fresh preview. An existing file is backed up as `.wslconfig.wisp-backup-<timestamp>`. Wisp preserves unrelated UTF-8 content and refuses duplicate target keys or sections.

Restart WSL only after saving work in all distros. `wsl --shutdown` stops them all. Wisp never runs this command.

## Windows bind mounts

WSL's drive mount delivers no Linux file-change event when a Windows editor saves a file on `C:\`. Traversing many small files across it also slows down installs and builds ([research](research/bind-mounts.md)).

- **File events.** With `mounts.file_events = "auto"` (the default), wispd bridges the events. It watches the Windows bind sources of created and running containers with `ReadDirectoryChangesW`. For each change, the agent sets the path's mode to its current mode inside the engine, which raises `IN_ATTRIB` (a change for node's `fs.watch`, chokidar, vite and webpack). Content and times stay unchanged. With the distro's `metadata` mount option, the mode is stored as WSL metadata on the file.
  - **What is watched.** The agent keeps directories open, prioritizing the roots of Windows bind mounts. It skips `node_modules` and `.git`. Watches start at container creation. After the last user of a source stops, the agent releases its directories. A start or restart can keep them briefly, for up to ten seconds while Wisp confirms the container state.
  - **Large trees.** The limit is 20,000 directories across all sources and can be lower to leave file descriptors available for the API, logs and stats. The daemon log reports `truncated=true` when coverage is partial. Files remain mounted. If hot reload misses changes, mount a narrower source or use polling in the affected service.
  - **Container starts wait for it.** The Docker API relay holds the start of a container with drive bind sources (`docker start`, the start step of `docker run` and `docker compose up`) until the agent has opened the source's directories, so a watcher that starts with the container sees every directory. The hold ends after 2 s at the latest; wispd then logs a warning and the start goes ahead. Starts of other containers, and all starts with `off`, are not held.
  - **Turning it off.** `off` stops the bridge at once. Turning it on applies to dev servers started afterwards. The setting is also in the app under Settings > Docker > Windows bind mounts.
  - **Polling.** Polling (`CHOKIDAR_USEPOLLING=true`, `WATCHPACK_POLLING=true`) still works, and is the fallback with `off`. It costs CPU, so exclude generated directories.
- **Speed.** Keep busy directories such as `node_modules` or `vendor` in a named volume; `npm ci` then runs as fast as on the engine's own disk (see the [FAQ](guide/faq.md#why-is-my-bind-mount-slow)). For Linux-native I/O, keep the project on the engine distro's Linux filesystem, for example `\\wsl.localhost\wisp\home\dev\project`. Back up that work before removing the distro. Wisp cannot directly bind another distro's files yet.

With the engine running, `wisp doctor` and Troubleshoot check bind sources such as `/mnt/c/src`. Set `docker.bind_mount_warn_mib` to the warning threshold in MiB per source, or to 0 to disable the scan. The default is 512 MiB. The check adds file lengths from metadata, skips reparse points and stops at the threshold. The scan budget is 50,000 entries or two seconds across all sources. An incomplete scan with no large source confirmed shows as skipped. Use `docker --context wisp inspect <container> --format '{{json .Mounts}}'` to find the sources.

## Defaults

```toml
[general]
start_at_login = false         # start wispd (tray only) at Windows login; see `wisp autostart`
notifications = true           # toast notifications
telemetry = true               # share performance reports with Wisp when a receiver is configured

[engine]
lazy_start = true              # the first Docker API connection starts the engine
start_at_login = false         # start the engine itself at login, not just wispd
idle_timeout = "5m"            # stop the engine after this long without containers or clients; "0" = never
start_timeout = "1m"           # give up starting the engine after this long (min 5s)
keep_running_with_restart_policies = true  # start the engine with wispd when containers with a restart policy ran
transport = "auto"             # auto | hvsocket | stdio: data path for the Docker API (ADR-011)

[resources]
# memory_max = "4GiB"          # hard cap for the engine and all containers; default half the VM, min 2GiB; "unlimited"
# memory_high = "3GiB"         # soft limit for containers only; needs swap_max > 0
# swap_max = "1GiB"            # default 0 (no swap); "unlimited"
# cpus = 2.0                   # CPU quota in cores for the engine and all containers (min 0.5)
reclaim = "gentle"             # off | gentle | aggressive: give freed memory back to Windows

[docker]
bind_mount_warn_mib = 512      # warn in doctor at this size in MiB per Windows bind source, 0 disables
manage_context = true          # create the `wisp` docker context and keep it up to date
serve_default_pipe = false     # also serve \\.\pipe\docker_engine when no other process owns it
inject_host_docker_internal = true   # add host.docker.internal and gateway.docker.internal to every new container and swarm service
forward_udp = true             # relay published UDP ports to Windows 127.0.0.1 and [::1], see below
[docker.daemon]                # dockerd settings merged into daemon.json, see below

[mounts]
file_events = "auto"           # auto | off: bridge Windows changes under bind sources to inotify in containers

[ui]
theme = "system"               # system | light | dark
tray = true                    # show the tray icon (read when wispd starts)
notify_idle_stop = false       # notify when the idle shutdown stops the engine
# window = { x = 100, y = 80, width = 1180, height = 720 }  # written by the GUI on close, physical pixels

[updates]
check = true                   # check GitHub Releases for a new version; false turns off the automatic check
channel = "stable"             # stable | beta
interval = "1d"                # time between automatic checks (min 1h)
```

### Performance telemetry

`general.telemetry` defaults to `true`, including for older configuration files that omit this key. Reports group startup and resource measurements by Wisp version and broad machine characteristics such as CPU count, memory range, Windows version and WSL version. Reports exclude identifiers, logs, commands and workload names. See [Performance telemetry](telemetry.md) for the fields, destination and retention policy.

To opt out, turn off **Settings → General → Privacy → Share performance telemetry** and click **Apply**, or run the first command below. The second command checks your saved choice. You can also set the option before starting Wisp for the first time.

```powershell
wisp config set general.telemetry false
wisp config get general.telemetry
```

Applying the change stops future reports immediately and discards pending reports. Resetting settings from Settings or Troubleshoot preserves this preference. To opt back in, turn the switch on and apply it, or run `wisp config set general.telemetry true`. Automatic update checks have a separate setting.

### Updates

The [v0.3.1 installer](https://github.com/arellak/Wisp/releases/tag/v0.3.1) requires manual updates. These settings apply to builds with a configured update key and signed release manifests.

With `updates.check = true`, the installed wispd reads the signed release manifest from `https://github.com/arellak/Wisp/releases` two minutes after it starts and then every `updates.interval` (default one day, minimum one hour). A failed check is retried after an hour. `channel = "beta"` follows the release tagged `beta` instead of the latest one. With `check = false`, Wisp checks for updates only when you press **Check now** in Settings → About. A test instance (custom `WISP_HOME`, endpoint, pipe, distro or bundle) and a wispd that does not run from `%LOCALAPPDATA%\Wisp\bin` never update. See [install.md](install.md#automatic-updates) for what an update does.

wispd keeps its update files in `%LOCALAPPDATA%\Wisp\updates`: `downloads\` (the verified MSI of the offered version, and of the installed one until its engine passed a start), `logs\` (the msiexec logs), `checked.json`, and while an update is in progress `pending.json`, `plan.json`, `result.json` and `wisp-updater.exe` (a copy of wispd that runs msiexec while wispd is closed).

### Docker context

With `docker.manage_context = true`, wispd creates or repairs the `wisp` context at startup after binding its Docker pipe. It leaves the active context and `config.json` unchanged. Run `wisp context use` to select it. A foreign context with the same name and a different endpoint is left alone. Setting this option to false disables maintenance on the next launch and leaves any existing context in place.

An isolated daemon with a custom home, endpoint, Docker pipe, distro or bundle only maintains a context when the Docker configuration directory is inside its `WISP_HOME`.

### Start at login

`wisp autostart on` registers wispd under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` as `"<install dir>\wispd.exe" --background` and sets `general.start_at_login = true`; `wisp autostart off` removes the value and sets it to `false`; `wisp autostart status` (`--json`) shows both. The value is named `Wisp`. Neither needs admin rights. The first-run setup of the installer asks before turning it on (#58), so the default is `false`.

To test the login path without changing the Run key or signing out, set `WISP_TEST_LOGIN=1` and `WISP_TEST_DISTRO_TARBALL` to the built archive. With the bundled CLI and plugins in `dist`, run `cargo test -p wispd docker_cli_through_the_relay_on_both_transports -- --ignored --nocapture`. The short fixture uses a temporary home, a unique endpoint and a copy of the distro that runs the agent in a private network namespace with `unshare -n`. It checks that the distro is absent before the first `docker ps` and the engine is running afterwards. A real login is still needed to check the notification area.

At login, `wispd --background` starts only the tray and the pipes, without a window. The engine starts lazily on the first Docker request, or right away with `engine.start_at_login = true` or when containers with a restart policy ran ([below](#lazy-start-and-idle-shutdown)). When `general.start_at_login` is `false` by then (config.toml edited by hand), wispd removes the value and exits instead.

- **Windows' choice wins.** Settings > Apps > Startup and Task Manager's *Startup apps* keep their own on/off state in `HKCU\…\Explorer\StartupApproved\Run`. Wisp reads it and never writes it: `wisp autostart status` reports *turned off in Windows*, and `wisp autostart on` registers the value but tells the user to turn it on there.
- **Moved installs.** At each start, wispd checks the value. When it points to a `wispd.exe` that no longer exists, or to this wispd with an older command line, wispd rewrites it for itself, or removes it when `general.start_at_login` is `false`. A value for another `wispd.exe` that exists (a second install) is left alone; `wisp autostart on` switches it to the running install. wispd never creates the value at start, only when `general.start_at_login` changes to `true` through wispd (GUI or `wisp config set`) or through `wisp autostart on`.
- **Why the Run key, not Task Scheduler.** The Run key needs no admin rights and no COM, and it is the entry users see and switch in Settings and Task Manager. A scheduled task offers delays and conditions Wisp does not need, and it does not show up there.
- **No console.** Release builds of wispd are Windows GUI-subsystem programs, so a login start opens no console window; they log only to `logs\`. Debug builds keep their console.


With `engine.lazy_start = true`, the first request on `\\.\pipe\wisp_engine` starts a stopped engine and is held until it is ready. Clients that connect during the start wait for the same start. Each gives up after `start_timeout` (plus two minutes when the engine is not installed yet) with HTTP 503 and a JSON body `{"message": "Wisp engine did not start within 60s; …"}`; a failed start gives every waiting client a 503 with the reason, and the next request tries again. With `false`, clients get HTTP 503 with "Wisp engine is stopped. Run `wisp start`." The engine state (`starting`, `running`, …) is published over IPC.

wispd names the process behind the request that starts the engine, and the request without its query, in its log: `the engine is starting, started by docker.exe (pwsh.exe): GET /containers/json`. For the docker CLI, compose and `wisp.exe`, the program that ran them follows in brackets. A process wispd cannot name shows as `pid 1234`, one whose id it cannot read as `unknown client`; naming it never delays or fails the request. While that engine run lasts, `wisp status` (`started` row), the tray's tooltip and `get_stats` ([ipc.md](ipc.md)) show it too; an engine started by `wisp start`, the GUI or the tray shows none.

After a successful ping, wispd answers bodyless `GET /_ping` and `HEAD /_ping` from its cache while the engine is stopped. It reuses dockerd's headers (`Api-Version`, `Ostype`, …) for API negotiation. Until that first success a ping can start the engine. Pings never reset the idle timer. Queries for `/version`, `/info` and resource lists start the engine and count as use, including [requests from IDEs](research/ide-polling.md). With notifications enabled, the tray announces a client-initiated start if it is still pending after one second.

`GET /events` does not start a stopped engine either. wispd holds the request without an answer until something else starts the engine (a docker command, `wisp start`, the GUI's start button) and then forwards it, so `docker events` and watchers such as Portainer or lazydocker show events again once the engine runs. Holding is preferred over an immediate HTTP 503 because watchers reconnect when a request fails: each retry would either start the engine (with lazy start) or turn into a retry loop. A held client can give up at any time by closing the connection. An events request that arrives during an idle stop waits for the stop and is then held the same way, so a reconnecting watcher does not restart the engine it just stopped. With `engine.lazy_start = false`, an events request to a stopped engine gets the same 503 as every other request.

The engine stops after `engine.idle_timeout` (`0` turns this off) when all of these hold for the whole period:

- no running, paused or restarting containers (wispd asks dockerd every `idle_timeout / 5`, between 1 s and 30 s). A container in `restarting` state counts as running.
- no Docker API request in flight: a pull, a build or `logs -f` keeps it running for as long as the response streams. `GET /events` is the exception: passive watchers (the Wisp GUI, IDE plugins, Portainer) keep it open all the time, so an open events stream neither blocks the idle stop nor counts as activity. The stop ends the stream, and watchers see the engine as stopped.
- no open attach, exec or BuildKit session.
- no request other than a ping started or ended.

An idle keep-alive connection without a request does not count, so connection pools (Go SDK, IDEs) do not pin the engine; wispd closes those connections when the engine stops, and the client's next request starts it again. Before it stops the engine, wispd trims the engine disk (`wisp disk trim`, [disk.md](research/disk.md)) while requests still pass through: a request during the trim reaches the running engine and starts the idle period over. Only then does wispd hold new requests and stop the engine. A request that arrives while the stop is under way waits for the stop to finish and then starts the engine; on a keep-alive connection, wispd sends it to the restarted engine over a new upstream connection, so the client gets its response. Pings wait for the stop as well and are then answered from the cache. The stop is the same as `wisp stop`: wisp-agent stops dockerd and containerd, then the distro is terminated. Neither stop compacts the disk; an old disk that is not sparse yet is compacted only by `wisp disk compact`.

`engine.keep_running_with_restart_policies = true` makes wispd start the engine when it starts (at login) if containers with a restart policy (`always`, `unless-stopped`, `on-failure`) were running the last time wispd looked, so dockerd brings them back as it would after a reboot with Docker Desktop. wispd keeps that count in `state\engine.json`. With `false`, such containers come back only when the engine starts for another reason. `engine.start_at_login = true` starts the engine with wispd regardless. Containers that run always keep the engine from idling, whatever this setting says.

`engine.transport` picks how wispd reaches dockerd in the engine VM. `auto` uses Hyper-V sockets when the VM can be found and falls back to the stdio mux over the `wsl.exe` anchor otherwise (logged at start). `hvsocket` fails the start instead of falling back; `stdio` never tries Hyper-V sockets. Like the `[resources]` limits and `[docker.daemon]`, it is sent to the agent at each engine start, so a change applies on the next start or restart.

### Memory and CPU limits

`[resources]` caps the engine as a whole: dockerd, containerd, every container, builds, pulls and their page cache share one cgroup, `/wisp` inside the engine VM ([ADR-012](adr/012-resource-limits-and-reclaim.md)). Nothing VM-wide changes: the limits do not touch `.wslconfig` or the user's other distros.

| Key | Default | Applies as |
|---|---|---|
| `memory_max` | half of the VM's memory, at least 2 GiB | `memory.max` of `/wisp`. A container that goes over is OOM-killed; the engine survives. |
| `swap_max` | `0` | `memory.swap.max` of `/wisp` |
| `memory_high` | none | `memory.high` of `/wisp/containers` only, never of the engine, which stalls under it |
| `cpus` | none | `cpu.max` of `/wisp`, `cpus × 100ms` per 100 ms |

- **VM memory.** The VM's memory is `MemTotal` of the engine VM, which wisp-agent reports when it starts. On WSL that is the shared utility VM: `memory` in `.wslconfig`, or half of the host's RAM by default. With a VM of 16 GiB, the default `memory_max` is 8 GiB; with 3 GiB it is 2 GiB.
- **Checks.** These are rejected with `config_invalid`, and a running wispd keeps the limits it has:
  - `memory_max` below 512 MiB: the engine alone needs about 200 MiB, and pulls and builds need room on top;
  - `memory_high` without `swap_max` above 0, or above `memory_max` (also above the default `memory_max` once wispd knows the VM's size);
  - `cpus` that is not a positive number, or below 0.5.
- **Applying.** A change takes effect at once on a running engine, without a restart: wispd sends the new limits to wisp-agent, which writes the cgroup files. Lowering `memory_max` below what the engine uses makes the kernel reclaim page cache first and OOM-kill a container when that is not enough. At each start wispd sends the limits for that VM again.
- **OOM kills.** wispd checks `/wisp`'s `oom_kill` counter every 10 s. When it rises, wispd logs a warning and publishes an `oom` event over IPC for the tray and the GUI ([ipc.md](ipc.md#topics-and-events)). `wisp status` shows `memory.current`, the limit and the kills since the engine started.

### Memory reclaim

Linux keeps freed memory as page cache, so after a start, a pull or a build the WSL VM (`vmmemWSL` in Task Manager) stays large. `resources.reclaim` makes wispd give the engine's page cache back ([ADR-012](adr/012-resource-limits-and-reclaim.md)):

- `gentle` (default): 60 s after the engine is ready and 60 s after the last pull, build, image load or prune, each time with no Docker API request since, wisp-agent writes the unmapped page cache of `/wisp` minus 32 MiB to `memory.reclaim` (`swappiness=0`, so nothing is swapped). WSL returns the freed pages to Windows within seconds. Only Wisp's cache is touched, never other distros'. Containers keep running. The start-up reclaim runs once per engine start; a pull or build before it takes its place. It frees the parts of the engine binaries the start read in but does not keep mapped, about 80 MiB.
- `aggressive`: as `gentle`, plus every 5 min while more than 256 MiB of cache could be freed, for containers that read a lot of files.
- `off`: never.

There is no reclaim while a pull, build, image load, save, push, commit, export, archive copy or prune is in flight, none when less than 64 MiB could be freed, and at most one per minute. wispd logs `memory.current` before and after each run and the `vmmemWSL` working set before and 10 s after. `vmmemWSL` holds all running WSL distros, not only Wisp. `get_stats` reports the last run ([ipc.md](ipc.md#methods)). The VM-wide `full` reclaim (`compact_memory`) is not used on WSL because the VM is shared with the user's other distros. WSL's own `autoMemoryReclaim` stays as it is.

Durations are written as `90s`, `5m`, `1h30m`, `1h 30m`, `2d` (units `ms`, `s`, `m`, `h`, `d`) or plain seconds; `0` means zero. Sizes accept `B`, `KiB`, `MiB`, `GiB`, `TiB` or plain bytes. `K`/`KB`, `M`/`MB`, `G`/`GB` and `T`/`TB` are treated as the same **binary** units (1 GB = 1 GiB), matching how Docker and WSL read memory sizes. Decimals are allowed (`1.5GiB`); values above 2^64 bytes are rejected. Sizes are written back exactly (`4GiB`, or plain bytes such as `1000001B`).

### Tray icon and notifications

wispd shows an icon in the notification area while it runs (`ui.tray`, read when wispd starts). Its color and shape follow the engine state: a gray ring with a slash when the engine is not installed, a gray ring when it is stopped, an amber ring with a dot while it starts, an amber ring while it stops, a green disc while it runs and a red disc with an exclamation mark when it failed. The tooltip and the first menu line spell the state out. While the engine runs, the tooltip also shows its memory use and limit (`memory.current` and `memory.max` of the engine's cgroup), taken from wispd's stats poll every 10 s, so the tray adds no polling of its own.

A click on the icon opens the Wisp app, or brings it to the front when it is open. The context menu has *Open Wisp*, *Start engine*, *Stop engine*, *Restart engine* (enabled when the state allows it), *Troubleshoot* (opens the app on its Troubleshoot page) and *Quit Wisp*. Quitting stops the engine, like `wisp shutdown`; while the engine runs or starts, wispd asks first.

Each time the menu opens it follows the Windows app color setting. High contrast keeps the native menu. When the engine is running, *Pause idle shutdown for 1 h* temporarily suspends the idle timer. *Resume idle shutdown* ends the pause early. Neither changes the configured timeout.

With the bundled CLI and Docker pipe available, *Containers* lists running containers from the last idle check. Choose *Open logs* to follow the latest 200 lines in a console, *Restart* to restart a container or *Stop* to stop it. For more than 50 containers, open Wisp from the end of the list.

Notifications are shown through the tray icon, so they need `ui.tray = true`. With `general.notifications = true` wispd notifies when the engine fails, when a start took 20 s or longer, and when the kernel kills processes in the engine for going over `resources.memory_max` (the IPC `oom` event). `ui.notify_idle_stop = true` also announces each idle shutdown; it is off by default because the next Docker command starts the engine again anyway. Windows shows them as toasts and holds them back during Focus / Do not disturb. Both notification settings apply at once when saved through wispd.

### `host.docker.internal`

Containers reach the Windows host as `host.docker.internal` and `gateway.docker.internal`, as with Docker Desktop (#28).

- **Address.** At every engine start, wispd takes the host's address from the guest's routes, which the agent reports in its `hello`. The networking mode is read from the routes too, never from `.wslconfig`, and is never changed.
  - **NAT** (WSL's default) uses the VM's default gateway on the Windows `vEthernet (WSL…)` adapter (for example `192.168.208.1`). Wisp checks that Windows can bind that address before treating it as the host.
  - **Mirrored** (`networkingMode = mirrored`): the VM shares the host's addresses, so wispd uses the guest address that is also a Windows address. WSL hands connections to it to Windows only with `hostAddressLoopback = true` in the `[experimental]` section of `.wslconfig`; wispd logs a warning without it. The address comes from any interface with a default route, so a VPN that owns the first route does not hide the LAN address ([GH-280](https://github.com/arellak/Wisp/issues/280)). Verified on Windows 11 with a VPN active on 13 December 2026.
- **Names.** dockerd gets the address as `host-gateway-ip` in `daemon.json`, unless `[docker.daemon]` sets `host-gateway-ip` or `host-gateway-ips`. With `docker.inject_host_docker_internal = true`, the Docker API relay adds `host.docker.internal:host-gateway` and `gateway.docker.internal:host-gateway` to `HostConfig.ExtraHosts` of every `POST /containers/create`: `docker run`, compose and any other client. A name the request maps itself (`--add-host host.docker.internal:10.0.0.5`, in any letter case, `:` or `=`) is kept, and containers that share another container's network (`--network container:…`) get nothing, because dockerd refuses extra hosts there. The switch applies to the next container without a restart. With it off, `--add-host host.docker.internal:host-gateway` uses the address configured in dockerd at startup.
- **Swarm services.** `POST /services/create` and `POST /services/{id}/update` get `host-gateway host.docker.internal` and `host-gateway gateway.docker.internal` in `TaskTemplate.ContainerSpec.Hosts` (`docker service create --host`, compose's `extra_hosts` in `docker stack deploy`). Swarm turns each line into an extra host of the task's container, where dockerd resolves `host-gateway` as for `docker run`. A name the spec maps itself is kept. A service created before Wisp or with the switch off gets the names at its next update, which is a spec change and so replaces its tasks.
- **Builds.** `RUN` steps do not see the container entries or the distro's `/etc/hosts`; BuildKit writes its own `/etc/hosts`. Pass `--add-host host.docker.internal:host-gateway` to `docker build` (compose: `build.extra_hosts`). Without it, the name goes to WSL's DNS, which answers from the Windows hosts file; Docker Desktop leaves `host.docker.internal` there with the LAN address it saw last.

Limits:

- **Windows firewall (NAT).** Connections arrive on the `vEthernet (WSL…)` adapter, and the Windows firewall filters them like traffic from another machine: a server bound to `0.0.0.0` without a matching allow rule refuses them, and a server bound only to `127.0.0.1` cannot be reached at all. Allow the port on that adapter once, as administrator, for example `New-NetFirewallRule -DisplayName "Wisp: host port 8080" -Direction Inbound -InterfaceAlias "vEthernet (WSL (Hyper-V firewall))" -Protocol TCP -LocalPort 8080 -Action Allow` (the alias is `vEthernet (WSL)` on older WSL versions; `Get-NetIPInterface` lists it). Docker Desktop needs no rule because its connections leave from a host process.
- **Checking the settings.** `wisp doctor` reports when mirrored networking is requested without [hostAddressLoopback](https://learn.microsoft.com/en-us/windows/wsl/wsl-config#experimental-settings) or networking is configured off. WSL may fall back to NAT. The settings check cannot confirm service bindings or firewall access.
- **Checking Windows Firewall.** The Windows Firewall row lists inbound policy for each active profile, even when the engine is stopped. A [default block](https://learn.microsoft.com/en-us/windows/win32/api/netfw/nf-netfw-inetfwpolicy2-get_defaultinboundaction) still permits exceptions. A [block on all inbound connections](https://learn.microsoft.com/en-us/windows/win32/api/netfw/nf-netfw-inetfwpolicy2-get_blockallinboundtraffic) overrides allow rules on that profile. Check which profile applies to the WSL interface. Wisp leaves the firewall unchanged.
- **Checking the path.** On a test machine with an allowed TCP port, set `WISP_TEST_HOST_HTTP_PORT` to that port and `WISP_TEST_DISTRO_TARBALL` to the built distro archive. With the bundled Docker CLI and plugins in `dist`, run `cargo test -p wispd docker_cli_through_the_relay_on_both_transports -- --ignored --nocapture`. This selects the short host test in place of the transport benchmarks. It checks both aliases in Alpine, listens on one Windows port and checks an alias-specific HTTP response from a fresh container for each name. It leaves network settings and firewall rules unchanged. Run separately on NAT and mirrored hosts.
- **Address changes.** A verified NAT gateway stays in effect until the WSL VM restarts. In mirrored mode, or when the host address is still unknown at startup, protocol 1.3 peers refresh the guest addresses every 15 seconds. Wisp skips automatic mappings while the host address is unverified. When a match appears, Wisp uses it for missing aliases on new container and service requests. Existing containers and saved service mappings stay unchanged. Explicit Docker gateway settings take precedence and disable refresh. Older agents, BuildKit and explicit `host-gateway` entries use dockerd's startup address until `wisp restart`.

### Published UDP ports

In WSL's NAT mode, Windows `localhost` reaches published TCP ports but not UDP ones ([#275](https://github.com/arellak/Wisp/issues/275)). With `docker.forward_udp = true`, wispd fills that gap:

- It follows container starts and stops and reads each running container's published UDP ports. A port published on `0.0.0.0` or `127.0.0.1` is served on Windows `127.0.0.1`, one published on `::` or `::1` on `[::1]`. Ports bound to other addresses are left alone.
- The first datagram starts `wisp-agent udp-relay` in the engine, which sends it to the same port on the VM's loopback. Replies go back to the Windows client that sent it. After 2 minutes without traffic the relay ends; it starts again with the next datagram. While it runs, the engine counts as in use and does not stop for idleness.
- The listeners use Windows loopback only. Other machines on the network do not reach them.
- If another Windows program already holds the port, wispd logs a warning and skips it. In mirrored mode, where WSL shares ports with Windows, this also happens and WSL serves the port itself.

## Engine settings (`[docker.daemon]`)

`[docker.daemon]` holds dockerd settings in [`daemon.json`](https://docs.docker.com/reference/cli/dockerd/#daemon-configuration-file) syntax, written as TOML:

```toml
[docker.daemon]
registry-mirrors = ["https://mirror.gcr.io"]
insecure-registries = ["registry.local:5000", "10.0.0.0/8"]
log-driver = "json-file"
dns = ["1.1.1.1"]
default-address-pools = [{ base = "172.80.0.0/16", size = 24 }]

[docker.daemon.log-opts]
max-size = "20m"
max-file = "5"                 # log-opts values are strings, as dockerd requires

[docker.daemon.features]
buildkit = true

[docker.daemon.builder.gc]
enabled = true
defaultKeepStorage = "20GB"
```

These keys are typed and checked when the config is loaded or saved:

| Key | Type | Checked |
|---|---|---|
| `registry-mirrors` | list of strings | `http://` or `https://` URLs |
| `insecure-registries` | list of strings | `host[:port]` or a CIDR, no scheme other than `http://`/`https://` |
| `log-driver` | string | a name without spaces |
| `log-opts` | table of strings | |
| `log-level` | `debug`, `info`, `warn`, `error`, `fatal` | |
| `debug`, `experimental`, `live-restore` | boolean | |
| `features` | table of booleans | `containerd-snapshotter` is owned (below) |
| `dns` | list of IP addresses | |
| `dns-opts`, `dns-search` | list of strings | |
| `default-address-pools` | list of `{base, size}` | `base` is a CIDR, `size` between its prefix and 32 (IPv4) or 128 |
| `max-concurrent-downloads`, `max-concurrent-uploads` | integer | at least 1 |
| `storage-driver` | string | a name without spaces |
| `firewall-backend` | `nftables` or `iptables` | |
| `ip-forward` | boolean | |
| `exec-opts` | list of strings | `opt=value` entries; no `native.cgroupdriver` entry in any letter case |
| `builder` | table | `gc.enabled` boolean, `gc.defaultKeepStorage` a size such as `20GB`; other builder keys pass through |

Every other key passes through to `daemon.json` unchanged (no `null` values). dockerd refuses to start on keys it does not know, so check the spelling against the dockerd reference.

### Precedence

`daemon.json` is rendered from three layers, later layers win:

1. **Wisp's defaults:** `storage-driver = "overlay2"`, `firewall-backend = "iptables"` ([below](#firewall-backend)), `log-driver = "local"` with `log-opts = {max-size = "10m", max-file = "3"}`.
2. **`[docker.daemon]`:** a key replaces the default as a whole, except `features`, which merges key by key. Setting `log-driver` without `log-opts` drops the default `log-opts`, which belong to the `local` driver.
3. **`host-gateway-ip`**: the Windows host's address ([`host.docker.internal`](#hostdockerinternal)), unless the user set `host-gateway-ip` or `host-gateway-ips`.
4. **Keys Wisp owns**, below. `exec-opts` keeps the user's entries and gets `native.cgroupdriver=cgroupfs` appended as the last entry: dockerd lowercases the option names and the last entry for a name wins (`parseExecOptions` in moby's `daemon/config/config.go`).

The file is written with sorted keys, so the same settings always give the same file.

### Firewall backend

Wisp runs dockerd with `firewall-backend = "iptables"`, Docker's default, so Swarm and the `DOCKER-USER` chain work as usual. dockerd's iptables backend enables IPv4 forwarding and, when an IPv6 network is created, IPv6 forwarding (`net.ipv6.conf.all.forwarding` and `net.ipv6.conf.default.forwarding`) itself, and sets the policy of the `FORWARD` chain to `DROP` when it turns forwarding on.

The nftables backend is opt-in: *Settings > Docker > Container networking > Firewall backend* in the app (with an explanation of the trade-offs), or in config.toml:

```toml
[docker.daemon]
firewall-backend = "nftables"
```

dockerd then writes its bridge rules in one `nft` transaction instead of one `iptables` call per rule. That cut dockerd's firewall setup at every engine start from 0.71 s to 0.25 s, and the warm start from 2.02 s to 1.53 s (medians of 15 starts each, [warm start per firewall backend](benchmarks.md#warm-start-per-firewall-backend), [#191](https://github.com/arellak/Wisp/issues/191)).

It applies at the next engine start; the app offers the restart after the change is applied. To switch back, choose iptables (or remove the key) and restart the engine. The backend is experimental in Docker Engine 29, and it behaves differently from the iptables backend:

- **Swarm** cannot be enabled (`docker swarm init` fails, per Docker's documentation; not tried with Wisp).
- **`DOCKER-USER`** does not exist. Own rules go into your own nftables table; see Docker's [nftables documentation](https://docs.docker.com/engine/network/firewall-nftables/).
- **IP forwarding.** dockerd only checks it, so wisp-agent enables `net.ipv4.ip_forward`, `net.ipv6.conf.all.forwarding` and `net.ipv6.conf.default.forwarding` before dockerd starts, unless `ip-forward = false`. These are the switches the iptables backend sets itself; it sets the IPv6 ones only when the first IPv6 network is created, Wisp at every engine start, because dockerd gives it no hook for the network creation. A failed IPv6 write is a warning: the engine starts, only IPv6 networks fail.
- **IPv6 networks** (`docker network create --ipv6`, `enable_ipv6` in compose) work. With `ip-forward = false` they fail with `IPv6 global forwarding is disabled`.
- The `FORWARD` chain's policy is left alone; the nftables backend adds no `DROP` policy for other forwarded traffic.
- **Switching.** Starting with nftables, dockerd removes most of its iptables chains; the `ip filter`, `ip nat` and `ip raw` tables (and their `ip6` twins) stay. Starting with iptables again, dockerd removes its `ip docker-bridges` and `ip6 docker-bridges` tables.

Verified on 2026-12-12 with `crates/wispd/tests/firewall_backend_wsl.rs` in a disposable distro in the shared WSL network namespace (nftables, iptables, nftables, iptables, switched through `set_config` and an engine restart). With each backend: published port reached from Windows `localhost`, container to container on a user network and on the compose default network, outbound HTTPS from a container, `host.docker.internal` resolved and answered `ping`, an IPv6 network created and its containers reached each other over IPv6. The `docker-bridges` tables existed only while nftables ran. The test saves the namespace's firewall tables, forwarding switches and `docker0` first and restores them at the end.

### Sharing the WSL network with Docker Desktop

In WSL 2 NAT mode, the Linux network namespace is shared. The `docker0` bridge, forwarding switches and firewall rules described above are visible to other distros. Stopping Wisp does not restore a saved copy of the network. Wisp cannot safely undo another engine's rules or disable forwarding that another distro needs. Some state can persist until the VM exits. The exact rules left after shutdown have not been measured across both backends.

Wisp and Docker Desktop can both be installed. Wisp uses a separate Docker context and named pipe, but those do not isolate ports or Linux networking. Running both engines concurrently in the shared namespace can cause bridge, forwarding and firewall conflicts. For predictable networking, run one engine at a time. Use `wisp doctor` to check the active context and `docker --context wisp ps` to query Wisp explicitly.

**Current decision** ([#98](https://github.com/arellak/Wisp/issues/98)). Keep the shared network for the WSL backend. The private network namespace used by `cargo xtask agent-acceptance --isolated-network` isolates the test engine and skips image pulls. It does not provide production outbound connectivity or Windows port forwarding. Revisit isolation when an independent network path supports DNS, image pulls, published TCP and UDP ports and access to the host. Verify those features and teardown in disposable environments before changing the default.

### Keys Wisp owns

Setting one of these is an error (`config_invalid`) that names the key and the reason, also in another letter case (`Hosts`, `Native.CgroupDriver=systemd`). The config is not saved; a running wispd keeps its last valid config.

| Key | Value | Why |
|---|---|---|
| `hosts` | `["unix:///var/run/docker.sock"]` | wispd relays this socket; another listener would bypass the relay or expose the engine without authentication |
| `containerd` | `/run/containerd/containerd.sock` | wisp-agent starts containerd and points dockerd at it |
| `cgroup-parent` | `/wisp/containers` | the memory and CPU limits apply to this cgroup ([ADR-012](adr/012-resource-limits-and-reclaim.md)) |
| `data-root` | `/var/lib/docker` | engine upgrades and the Docker Desktop migration rely on it ([ADR-010](adr/010-distro-image.md)) |
| `native.cgroupdriver` in `exec-opts` | `cgroupfs` | the distro has no systemd |
| `containerd-snapshotter` in `features` | `false` | the classic overlay2 image store keeps migrated images loadable (ADR-010) |

### Applying changes

dockerd reads `daemon.json` at start. A change to `[docker.daemon]` is classified by the top-level keys whose rendered value changes:

- **Reload:** every changed key is one dockerd re-reads on SIGHUP: `registry-mirrors`, `insecure-registries`, `debug`, `labels`, `live-restore`, `max-concurrent-downloads`, `max-concurrent-uploads`, `max-download-attempts`, `default-runtime`, `runtimes`, `authorization-plugins`, `shutdown-timeout`. wisp-agent rewrites `daemon.json` and signals dockerd; containers keep running. (`features` is reloadable per the dockerd docs, but the builder and image store read it only at start, so Wisp restarts for it.)
- **Restart:** any other key. Nothing changes in the running engine; wispd logs that the change needs a restart, and it applies at the next engine start (`wisp restart`, or after an idle stop).

wispd sends every `[docker.daemon]` change to a running engine, and wisp-agent decides by comparing it with the settings dockerd runs with. A restart-only change saved earlier therefore makes a later reloadable change wait for the restart as well. A change saved while the engine starts is sent again once it runs.

Before wisp-agent writes `daemon.json`, at engine start and for every change, it renders a candidate file next to it and runs `dockerd --validate --config-file <candidate>`. A file that dockerd rejects (unknown keys, wrong values) is never written; the start or the change fails with `invalid_argument` and dockerd's message. An accepted file replaces `daemon.json` atomically (written, synced, renamed).

## Environment variables

| Variable | Effect |
|---|---|
| `WISP_HOME` | Put config under `<dir>\config` and data under `<dir>\data` |
| `WISP_RESOURCES` | Directory with bundled resources (distro tarball, CLI binaries); default: next to the executable |
| `WISP_LOG` | Log filter, e.g. `debug` or `wispd=debug,wisp_engine=trace` |
| `WISP_DOCKER_PIPE` | Serve the Docker API on `\\.\pipe\<name>` instead of `wisp_engine` (tests use unique names) |
| `WISP_AUTOSTART_NAME` | Name a test login entry with the prefix `WispTest-`. With a custom home, endpoint, Docker pipe, distro or bundle, wispd skips the normal login entry and the CLI requires a test name for autostart and uninstall. |

## Data layout

```
%LOCALAPPDATA%\Wisp\
  distro\     ext4.vhdx of the `wisp` WSL distro
  logs\       wispd.YYYY-MM-DD.log, wisp-cli.…, wisp-gui.…, kept 7 files per app
  cache\
  state\      runtime state (installed versions, engine.json)
  migration\  migration progress (state.json)
  diag\       diagnostics bundles
  bin\        bundled docker CLI
```
