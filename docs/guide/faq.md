# FAQ

- [Memory and idle behaviour](#memory-and-idle-behaviour)
- [Disk](#disk)
- [Container files and network debugging](#container-files-and-network-debugging)
- [Bind mounts: performance and file watching](#bind-mounts-performance-and-file-watching)
- [Ports](#ports)
- [Local image reports](#local-image-reports)
- [host.docker.internal](#hostdockerinternal)
- [Firewall backend](#firewall-backend)
- [.wslconfig](#wslconfig)
- [Autostart](#autostart)
- [Buildx builders](#buildx-builders)
- [Tools that ignore docker contexts](#tools-that-ignore-docker-contexts)
- [Does Wisp need administrator rights?](#does-wisp-need-administrator-rights)
- [Which programs can control Wisp?](#which-programs-can-control-wisp)

All settings below are keys of `%APPDATA%\Wisp\config.toml`. Change them with `wisp config set <key> <value>` or `wisp config edit`. The full reference is [config.md](../config.md).

## Which programs can control Wisp?

Windows programs running with your account's permissions can control Wisp, change
settings and use the Docker engine. This includes editor extensions. Containers
can access files you make available through mounts. Check the images, commands
and folders in a Compose project before starting it. Run software you do not
trust in a separate account or isolated environment. Wisp restricts its named
pipes to your account. See the [security review](../security.md) for the scope of
that boundary.

## Memory and idle behaviour

### Why is nothing running when I have not used Docker?

Wisp starts the engine lazily. While the engine is stopped, only wispd and the tray run on Windows, and the `wisp` distro is not running. The first Docker API request starts the engine and waits until it is ready. A `docker` command after an idle stop therefore takes a few seconds longer.

Some requests do not start the engine:

- `GET` and `HEAD /_ping` once wispd has seen a successful ping. The first ping after wispd starts can wake the engine to learn its API version.
- `docker events` and other event watchers. wispd holds them until something else starts the engine.

Another program can start the engine again right after you stopped it: Docker Desktop, an IDE extension or a container dashboard that queries the pipe. `wisp status` names it while the engine runs, for example `started    by com.docker.backend.exe 2m ago, GET /containers/json`; so do the *Started by* row of the app's engine card, the tray's tooltip and wispd's log (`wisp logs --daemon`).

To start the engine yourself, run `wisp start` or use *Start* in the app or *Start engine* in the tray. When the engine is not installed yet, the first start installs it, which takes a minute or two. To make the engine start whenever wispd starts at login, set `engine.start_at_login = true`.

### Why does opening my IDE start the engine?

An editor can ask for live Docker data even when no container is running. Run `wisp status` to see which request started the engine. A container list (`/containers/json`) or a version query (`/version`) needs a live engine. Once Wisp has cached a successful ping, a plain `/_ping` check can leave it stopped.

If you use VS Code, try hiding the Containers sidebar while you work. In the [Container Tools 2.5.3 check](../research/ide-polling.md), an open view requested a fresh list after one minute. That refresh interval is shorter than Wisp's default five-minute idle timeout. No further list request woke Wisp during the 88 seconds after the sidebar was hidden.

If you want the engine to stay stopped, disconnect the IDE's Docker connection or disable the extension for that workspace. To prevent **all** clients from starting the engine, run `wisp config set engine.lazy_start false`. Use `wisp config set engine.lazy_start true` to restore the default.

With `engine.lazy_start = false`, a request to a stopped engine fails with "Wisp engine is stopped. Run `wisp start`."

### Why can Stop take several seconds?

Docker gives each service time to shut down cleanly. The [default for Linux containers](https://docs.docker.com/reference/cli/docker/container/stop/) is ten seconds unless the service or client specifies a different timeout. A Compose project may stop services in several steps. The Containers page shows Compose progress while it waits. If a stop reports an unconfirmed outcome, check the container state after the engine responds again before retrying.

An explicit engine stop rejects requests that would immediately restart Wisp. A fresh request after shutdown can still start it when `engine.lazy_start` is enabled.

### When does the engine stop by itself?

After `engine.idle_timeout` (default `5m`) during which all of these hold:

- no running, paused or restarting containers;
- no Docker API request in flight (a pull, a build or `docker logs -f` keeps it running);
- no open attach, exec or BuildKit session.

An open `docker events` stream or an idle keep-alive connection does not keep the engine running. Before stopping, wispd trims the engine disk.

Control it:

| What | How |
|---|---|
| Longer timeout | `wisp config set engine.idle_timeout 30m` |
| Never stop when idle | `wisp config set engine.idle_timeout 0` |
| Pause for one hour | Tray menu: *Pause idle shutdown for 1 h* |
| Notify on each idle stop | `wisp config set ui.notify_idle_stop true` |

Containers with a restart policy (`always`, `unless-stopped`, `on-failure`) keep running, so they keep the engine running too. If they were running when wispd last looked, wispd starts the engine at its next start, as Docker Desktop would after a reboot (`engine.keep_running_with_restart_policies`, default `true`).

### How much memory can the engine use?

`resources.memory_max` caps the engine and all its containers together. The default is half of the WSL VM's memory, at least 2 GiB. A container that goes over is killed by the kernel; the engine survives. You get a notification, and `wisp status` counts the kills.

```powershell
wisp config set resources.memory_max 4GiB
wisp config set resources.cpus 2
```

Limits apply at once to a running engine. They only affect Wisp's engine, not your other WSL distros. `wisp config set resources.cpus null` removes a limit again; `wisp config get` prints `null` for a limit that is not set. `resources.swap_max` (default `0`) and `resources.memory_high` are described in [config.md](../config.md#memory-and-cpu-limits).

### Why does `vmmemWSL` stay large after a build or pull?

Linux keeps freed memory as page cache. Wisp gives the engine's cache back to Windows (`resources.reclaim`):

- `gentle` (default): once 60 s after the engine starts, and 60 s after the last pull, build, image load or prune, if no request came since.
- `aggressive`: as `gentle`, plus every 5 minutes while more than 256 MiB could be freed.
- `off`: never.

Only Wisp's own cache is reclaimed. `vmmemWSL` in Task Manager holds all running WSL distros, not only Wisp, so other distros also count there. `wisp status` and `wisp stats` show the engine's own use.

### What do the dashboard numbers mean?

While the engine runs, the dashboard charts up to five minutes of readings at two-second intervals.

| Tile | Value | Detail line |
|---|---|---|
| Engine memory | Total for the engine and its containers, including Linux page cache (`memory.current`) | The limit, anonymous memory (`anon`), file pages (`file`) and the total excluding inactive file cache |
| Engine CPU | CPU time used by engine services and containers | 100% is one logical core. Two fully busy cores show as 200%. |
| WSL VM on Windows | The working set of `vmmemWSL` | VM memory shared by WSL distros and the separate Windows memory use of `wispd` |

With no running containers, Docker, containerd and Wisp's Linux agent can still use memory and CPU. Linux may keep recently accessed files in RAM after a container stops. `anon` covers memory such as process heaps and stacks. `file` includes cached files and memory-backed files such as tmpfs. The total also includes other charges such as kernel memory. These figures overlap with the total.

The smaller figure excludes only inactive file cache, as in `docker stats`. Active file pages can still count toward it. The status bar, tray and `wisp stats` all show the engine total including cache.

The status bar shows the engine state separately. A `--` reading means the metric is unavailable or still needs a second sample, as happens for CPU after a restart. The dashboard hides the live engine tiles once the engine stops.

The count tiles (containers, Compose projects, images, volumes) open their pages.

The disk card shows three numbers:

| Line | What it measures |
|---|---|
| Used inside the engine disk | what images, containers, volumes and the build cache take in the engine's Linux (ext4) disk, out of the most that disk can grow to |
| Disk file on Windows | the space `%LOCALAPPDATA%\Wisp\distro\ext4.vhdx` takes on the drive |
| Free on drive C: | the free space of the drive that holds the disk file |

The disk file grows as the engine writes, and it does not shrink by itself when you delete something inside the engine. That is why it can be larger than the used space. *Trim* hands space freed inside back to Windows while the engine runs, as `wisp disk trim` does; the engine also trims when it stops idle. *Reclaim disk space* trims and then compacts the file, as `wisp disk compact` does. A disk that is not sparse yet (from an older Wisp install) needs a short engine stop for that. *What do these numbers mean?* on the card shows the same explanation.

## Container files and network debugging

Open **Containers**, select the container and choose **Files**. **Changes** shows up to 1,000 added, modified or deleted paths in the writable layer. It excludes data in mounts.

Use **Edit…** for regular UTF-8 text files up to 64 KiB. Stopped containers allow viewing only. **Save** and confirmed **Delete…** require a running container with `/bin/sh` and standard tools including `stat` and `sha256sum`. The editor checks the contents, owner, group and mode again before changing a file. If a check fails, copy any edits you want to keep, then reopen the file. The editor cannot lock out other writers.

Saving replaces the file using a temporary file in the same directory. It requires `mktemp`, `head`, `chmod` and `mv -T`, and preserves ordinary mode bits and ownership. Avoid editing files with special metadata such as ACLs. Mounts and links are excluded. Deleting a file also discards any unsaved edits.

For an image without a shell, pull a trusted `busybox:1.37` image and choose **Toolbox…**. Confirm the container name. The toolbox runs as an unprivileged user in a separate read-only container and shares the selected container's network. It can reach services on localhost. Wisp rejects host networking and containers already sharing another container's network. Type `exit` to end the shell and let Docker remove the toolbox. The local image stays available.

To look inside a minimal image, choose **Debug processes…** instead and confirm. This toolbox also joins the container's process namespace. It runs as root, but with only the `ptrace` capability. `ps` lists the container's processes, and `ls /proc/1/root/` shows its files. Files you can read there you cannot change through the Files page: saving and deleting still need a shell inside the container. Use this mode only for containers you trust, because the toolbox can also signal their processes.

## Disk

### Where are my images and volumes stored?

In one virtual disk, `%LOCALAPPDATA%\Wisp\distro\ext4.vhdx`. It grows on demand. Wisp makes it sparse, so space freed inside the engine is given back to Windows.

```powershell
wisp disk usage
```

shows the disk's size on the host, the free space of the drive, the use inside the engine, and images, containers, volumes and build cache.

### How do I see the files in a volume?

In **Volumes**, select a volume, open **Details**, then choose **Files**.
Use **Open** to enter a folder and **Up** to go back. **Preview** shows
small UTF-8 text files, which may contain secrets. Wisp keeps this read-only
snapshot in memory. **Refresh** reads the volume again from the root.

Wisp mounts the volume read-only in a temporary helper that never starts.
It lists links and special files without following or opening them. Changes
made by running containers during the scan can affect what you see.

The browser marks partial listings when it reaches 128 MiB of archive data,
4,096 entries or 1 MiB of path names. It reports skipped names separately.
Previews are limited to 8 KiB per file and 512 KiB in total. For a separate
read-only copy, use **Open in Explorer** in the same dialog.

### How do I get disk space back?

First delete what you do not need inside the engine, for example with `docker image prune` or `docker builder prune`. Then:

| Command | What it does |
|---|---|
| `wisp disk trim` | Hands space freed inside the running engine back to Windows. The idle stop does this too. |
| `wisp disk compact` | Shrinks the disk. A disk that is not sparse yet (from an older Wisp install) needs one engine stop for this; the command lists the running containers and asks first. `--yes` skips the question. |

The app's Dashboard has the same action as *Reclaim disk space*.

`wisp doctor` warns when the drive has less than 10 GiB free (or less than a tenth of a smaller drive).

### How do I move the disk to another drive?

```powershell
wisp shutdown
wisp disk move D:\Wisp
wisp start
wisp disk usage
```

Stop your containers first. The target must be a directory on a local drive, and its parent must exist. Wisp moves the disk with `wsl --manage wisp --move`; nothing is exported or re-imported. `wisp disk usage` shows the new path.

## Bind mounts: performance and file watching

### Can I use a Linux Docker CLI in another WSL distribution?

Start Wisp in Windows. In a trusted development distribution with WSL
interoperability, a native Docker client, Compose, `tar` and `stat`, run the launcher
from the installed Wisp folder. Substitute your Windows account and path.
Keep this terminal open until you are finished.

```sh
sh "/mnt/c/Users/your-name/AppData/Local/Wisp/bin/wisp-wsl.sh" start
```

In a second terminal in the same distribution, run

```sh
sh "/mnt/c/Users/your-name/AppData/Local/Wisp/bin/wisp-wsl.sh" status
(
  unset DOCKER_CONTEXT DOCKER_TLS DOCKER_TLS_VERIFY DOCKER_CERT_PATH
  export DOCKER_HOST="unix://$HOME/.wisp-bridge/docker.sock"
  docker version
  docker compose ls
)
```

The socket grants control of the Windows user's Wisp engine. The launcher
extracts only the matching Linux agent from the installed distro archive into
a new private directory. Status checks the listening socket without contacting
the engine. The client commands run in a subshell so your previous settings
return when it exits. No Docker context, profile or system socket is changed.

Press Ctrl+C in the first terminal to stop the bridge and remove its temporary
files. No service remains to uninstall. Stop the bridge before upgrading or
removing Wisp. If the launcher was forcibly terminated, check status and
inspect `~/.wisp-bridge` before moving aside any leftovers. A subsequent start
refuses to overwrite that directory. If the installation predates the launcher,
upgrade Wisp or run a matching Linux agent directly with `wisp-agent wsl-bridge
--socket PATH --docker-exe PATH` using an absolute socket path in a private
directory you own (mode 0700).

Build contexts travel over the API, so `docker build` works from any folder.
Bind mounts are different: the engine runs in its own distribution and cannot
see your distribution's files. Use shared Windows paths such as `/mnt/c/src`,
or named volumes. Wisp refuses a bind source that is private to your
distribution, such as `/home/me/app`, instead of silently mounting the engine's
folder of the same name. This also applies to Compose `./src` binds when the
project lives in your Linux home, and to `o=bind` volume options. The engine's
socket, `/var/run/docker.sock`, can still be mounted. See
[cross-distro mounts](../research/cross-distro-mounts.md).

The bridge connects through `\\.\pipe\wisp_engine_wsl`, which wispd serves only
for this check. Windows clients keep using `\\.\pipe\wisp_engine`.

### Which host paths can I mount?

Windows paths work as they do with Docker Desktop. `docker run -v C:\src\app:/app` and `-v c:/src/app:/app` reach the engine as `/mnt/c/src/app`. Paths in compose files work the same way.

Wisp rejects, with an explanation:

- relative paths such as `-v ./src:/app` from older docker CLIs (use `"${PWD}\src"` in PowerShell);
- paths that Git Bash rewrote (set `MSYS_NO_PATHCONV=1`, or use `//var/run/docker.sock` for Linux paths);
- network shares (UNC paths) and mapped network drives, which WSL does not mount;
- drive letters that do not exist. A drive you connect after the engine started is mounted after `wisp restart`;
- paths inside another WSL distro, such as `\\wsl.localhost\Ubuntu\home\alice\app`. Paths inside the `wisp` distro, `\\wsl.localhost\wisp\...`, work.

### Why is my bind mount slow?

Files on `C:\` reach the engine through WSL's drive mount. Reading or writing many small files that way is much slower than on the engine's own disk. Docker Desktop's WSL backend has the same limit.

Measured: `npm ci` with a warm cache, for a vite + react + eslint + typescript project (4,211 files in `node_modules`), median of 3 runs ([details](../research/bind-mounts.md#2-npm-install-speed)):

| Project location | `npm ci` |
|---|---|
| `C:\` bind mount | 19.3 s |
| `C:\` bind mount, `node_modules` in a named volume | 5.6 s |
| named volume | 7.0 s |
| engine distro's disk | 6.7 s |

- Keep busy directories such as `node_modules` or `vendor` in a named volume. Your sources stay on `C:\`, and file events keep working for them:

  ```yaml
  services:
    web:
      volumes:
        - .:/app
        - node_modules:/app/node_modules
  volumes:
    node_modules:
  ```

- For Linux-speed I/O, keep the project inside the `wisp` distro, under `\\wsl.localhost\wisp\...`. Back it up: removing or resetting the engine deletes it.

`wisp doctor` warns when running containers bind-mount Windows folders of 512 MiB or more. Change the threshold with `docker.bind_mount_warn_mib`, or set it to `0` to turn the check off.

### Why does hot reload not see my changes?

WSL's drive mount gives a container no Linux file-change event when a Windows editor saves a file on `C:\`. Wisp bridges these events by default (`mounts.file_events = "auto"`). wispd watches the bind sources on Windows, and the engine raises an inotify event for each changed path. A vite dev server saw saves in about 50 ms, new files in about 55 ms and deletions in about 155 ms; without the bridge it saw none ([measurements](../research/bind-mounts.md#measurements-with-the-bridge-m)).

If hot reload still misses changes:

- **Restart the dev server** after turning the bridge on. Dev servers that start later need nothing: Wisp holds the start of a container with Windows bind mounts until their directories are watched (at most 2 s).
- The switch is under Settings > Docker > Windows bind mounts in the app, or `wisp config set mounts.file_events auto`.
- Changes under `node_modules` and `.git` are not bridged.
- On very large trees look for `truncated=true` in the daemon log. Wisp reserves file descriptors for engine traffic. Narrowing a bind mount to the source directory can restore full event coverage. Turning the bridge off with `wisp config set mounts.file_events off` preserves access to the files.
- Turn on polling in the container's environment, which also works with `mounts.file_events = "off"`:
  - `CHOKIDAR_USEPOLLING=true` for chokidar (webpack-dev-server, many Node tools);
  - `WATCHPACK_POLLING=true` for watchpack (webpack 5).

  Polling costs CPU, so exclude generated directories from the watcher.

See [config.md](../config.md#windows-bind-mounts) for the details.

## Ports

### Does `docker run -p 8080:80` work on `localhost:8080`?

That is the intended path: dockerd listens on the port inside the WSL VM, and WSL forwards it to Windows `localhost`. Two engines (for example Wisp and Docker Desktop) cannot publish the same port at the same time.

`wisp doctor` checks published TCP ports while the engine runs: it connects to each from Windows over loopback and reports the ones that fail. It does not test UDP ports or ports bound to other addresses; check those with the application's own client. See [Published ports](troubleshooting.md#published-ports).

In WSL's default NAT mode, published TCP and UDP ports work on `127.0.0.1` and `[::1]` for every bind address. WSL forwards only TCP itself; Wisp relays UDP ([Published UDP ports](../config.md#published-udp-ports)).

In mirrored mode, published TCP and UDP ports work on `127.0.0.1`, including ports published only on `127.0.0.1`. WSL does not support Windows' `::1` in mirrored mode, so use `127.0.0.1` rather than `[::1]`. `localhost` falls back to `127.0.0.1`. Wisp adds two firewall rules in the WSL VM for traffic from Windows' own loopback, so Docker's port rules let it through ([GH-281](https://github.com/arellak/Wisp/issues/281)). With dockerd's optional `nftables` firewall backend this does not apply, and wispd logs a warning.

### Does Wisp work with a VPN?

Wisp uses WSL's networking, so a VPN affects Wisp the same way it affects your other WSL distros. Wisp has not been tested with VPN clients yet ([#21](https://github.com/arellak/Wisp/issues/21)).

In WSL's default NAT mode, some VPN clients break DNS or routing for the VM: pulls fail with name resolution or timeout errors while Windows itself works. These shared WSL settings usually help; they affect every distro, so try them one at a time:

- `networkingMode=mirrored` (`wisp config wsl networkingMode mirrored --apply`). The VM uses Windows' network interfaces and routes, including the VPN's. With mirrored mode, set `hostAddressLoopback=true` as well, so containers still reach services on Windows through `host.docker.internal`.
- `dnsTunneling=true` in the `[wsl2]` section of `%USERPROFILE%\.wslconfig`. WSL then answers DNS through Windows, so the VPN's DNS servers and split DNS apply. `wisp config wsl` does not offer this key; edit the file yourself.

Both take effect after the WSL VM restarts (`wsl --shutdown` stops every distro). `wisp doctor` shows the networking mode under *Shared WSL settings*.

## Local image reports

Open an image in **Images → Details → Local report**. Enter the full path
to an existing Trivy JSON image report and choose **Read report**. Wisp reads
up to 8 MiB and checks `Metadata.ImageID` against the full image ID shown in
the dialog. A matching repository or tag alone is insufficient.

The summary counts reported vulnerability entries by severity, including
repeated findings in different packages. It also counts entries with a listed
fixed version. Other sections, including secrets, are omitted. An empty result
does not establish which checks ran. Confirm the source and age of the report.
Wisp reads schema version 2 locally without starting a scan or uploading data.

## host.docker.internal

### Can containers reach services on my Windows host?

Yes, as `host.docker.internal` (and `gateway.docker.internal`), as with Docker Desktop. Wisp adds both names to every new container. To turn that off, set `docker.inject_host_docker_internal = false`; `--add-host host.docker.internal:host-gateway` still works then.

Two limits:

- **Builds.** `RUN` steps in `docker build` do not get the names. Pass `--add-host host.docker.internal:host-gateway` to `docker build`, or `extra_hosts` under `build:` in compose.
- **Windows firewall.** In WSL's default NAT mode, connections from containers arrive on the `vEthernet (WSL…)` adapter, and the Windows firewall treats them like traffic from another machine. A server bound only to `127.0.0.1` cannot be reached. A server on `0.0.0.0` needs an inbound allow rule. Add one once, as administrator:

  ```powershell
  New-NetFirewallRule -DisplayName "Wisp: host port 8080" -Direction Inbound `
    -InterfaceAlias "vEthernet (WSL (Hyper-V firewall))" -Protocol TCP -LocalPort 8080 -Action Allow
  ```

  On older WSL versions the alias is `vEthernet (WSL)`; `Get-NetIPInterface` lists it.

In mirrored mode (`networkingMode = mirrored` in `.wslconfig`), WSL needs `hostAddressLoopback = true` in the `[experimental]` section. Verified on Windows 11 on 13 December 2026, also with a VPN active. Details: [config.md](../config.md#hostdockerinternal).

## Firewall backend

Wisp runs dockerd with the `iptables` firewall backend, Docker's default. Swarm and the `DOCKER-USER` chain work as usual.

The `nftables` backend is opt-in and makes every engine start faster: dockerd's firewall setup dropped from 0.71 s to 0.25 s in our measurements, the warm start from 2.0 s to 1.5 s. Turn it on in *Settings > Docker > Container networking*; the *What changes with nftables?* link there explains the trade-offs. Or with `wisp config edit`:

```toml
[docker.daemon]
firewall-backend = "nftables"
```

It applies at the next engine start (`wisp restart`, or the *Restart engine* button the app shows after you apply). With it:

- `docker swarm init` fails;
- there is no `DOCKER-USER` chain; put your own rules in a separate nftables table;
- Wisp turns on IPv4 and IPv6 forwarding at the engine start, the same switches the iptables backend turns on itself, so published ports, Compose networks and IPv6 networks keep working.

It is experimental in Docker Engine 29. To switch back, choose iptables (or remove the line) and restart the engine. See [config.md](../config.md#firewall-backend).

## .wslconfig

`%USERPROFILE%\.wslconfig` configures the WSL VM that **all** your WSL 2 distros share. Wisp never changes it without asking.

For Wisp-only limits, use `[resources]` in Wisp's config instead ([above](#how-much-memory-can-the-engine-use)).

To change a shared WSL setting through Wisp:

```powershell
wisp config wsl memory 8GB            # preview only, writes nothing
wisp config wsl memory 8GB --apply    # shows the diff again; type APPLY to save
```

Supported keys: `memory`, `swap`, `processors`, `vmIdleTimeout`, `networkingMode`, `autoMemoryReclaim` and `hostAddressLoopback`. Wisp backs up the old file as `.wslconfig.wisp-backup-<timestamp>`.

The change applies when the WSL VM restarts. `wsl --shutdown` stops **every** distro, so save your work in all of them first. Wisp never runs it for you.

`wisp doctor` shows the configured values as *Shared WSL settings*.

## Autostart

Wisp does not start at login by default.

```powershell
wisp autostart on       # start wispd at login, in the tray
wisp autostart off
wisp autostart status   # also shows if Windows turned the entry off
```

The entry is the value `Wisp` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`; no administrator rights are needed. At login, wispd starts in the tray without a window, and the engine starts on the first docker command. *Settings > Apps > Startup* and Task Manager's *Startup apps* can turn the entry off; Wisp respects that and never changes it back.

## Buildx builders

Open **Builds → Manage builders** with the engine running. Enter a name such as
`wisp-dev` and choose **Create**. The name must begin with `wisp-`, contain only
lowercase letters, digits and dashes, and be at most 48 characters long.
Wisp registers a single `docker-container` builder on its own Docker pipe.
Your global Buildx selection stays the same.

Run `docker buildx build --builder wisp-dev .` in a project directory.
The first build may download BuildKit. Use `docker buildx ls` to see builder names.

Enter the same name to **Stop** it or **Remove** it. Finish any active builds first.
Stopping allows the next build to restart the builder. Removal requires typing
the name again and keeps the BuildKit state volume for reuse under the same name.
If the builder is selected in Wisp, go to **Builds → Builder** and choose
another before removing it. Also check the separate Buildx selection,
per-context defaults and `BUILDX_BUILDER` environment variable.
Wisp checks the local Buildx configuration before stopping or removing a builder.
If the node, driver or endpoint differs, manage it directly with Buildx.

## Tools that ignore docker contexts

Some tools, such as some IDE plugins and Testcontainers, do not read the docker context and connect to `\\.\pipe\docker_engine` directly. Wisp serves its own pipe, `\\.\pipe\wisp_engine`. Two options:

- Set `DOCKER_HOST` for the tool:

  ```powershell
  $env:DOCKER_HOST = "npipe:////./pipe/wisp_engine"
  ```

- Or let Wisp also serve the default pipe:

  ```powershell
  wisp config set docker.serve_default_pipe true
  wisp shutdown
  wisp start
  ```

  Wisp takes `docker_engine` only when no other program owns it, so it does not work while Docker Desktop runs. While Wisp owns the pipe, quit Wisp before you start Docker Desktop.

`wisp doctor` shows who serves `docker_engine`. Wisp never listens on TCP.

## Does Wisp need administrator rights?

Not for itself. Wisp installs and runs per user. Administrator rights are needed only to install WSL (`wsl --install --no-distribution`) and to add Windows firewall rules.
