# Wisp Fast on Windows and WSL 2

**Experimental WSL profile for [#310](https://github.com/arellak/Wisp/issues/310).** Fast has its own Linux disk, Docker configuration, endpoints and Windows client. Keep the existing Moby and Wisp-runtime installations and their data where they are.

The [saved Windows suite](benchmarks/2026-12-13/README.md#starting-using-and-removing-a-local-container) includes CLI time. The later [runtime comparison](https://github.com/arellak/Wisp/issues/306) separates that time from engine work. This prototype targets **warm end-to-end medians below 100 ms** for operations previously above 100 ms. Boot, actual application work, pulls, building and full Docker lifecycle operations can still take much longer.

## Start the installed profile

The x64 installer built with `--with-fast` includes both profiles. Installing it upgrades any earlier installed Wisp application in place. The normal Start menu shortcut still opens standard Wisp. Close an active Fast shell with `Stop-WispFast` before updating the application.

Open PowerShell 7.2 or newer. The first start registers the private guest automatically. The image store starts empty and offline. Use a local Docker image archive to try a command.

```powershell
Import-Module "$env:LOCALAPPDATA\Wisp\bin\Wisp.Fast.psm1"
Start-WispFast -FastDisk
Invoke-WispFast ps
Invoke-WispFast forward load --input C:\images\alpine.tar
Invoke-WispFast run --rm --pull=never alpine:latest echo hello
Stop-WispFast
```

Substitute the path and tag of your own archive. Use `forward import` for a filesystem tarball. Keep the same PowerShell window open to reuse the client. The private disk, images, volumes and configuration stay in `%LOCALAPPDATA%\Wisp-Fast-Installed` across stops. Existing profiles keep their original paths.

To try Fast alongside an older installed application, extract the portable bundle to a stable location and import its `bin\Wisp.Fast.psm1` instead. Give that copy a separate home with `Start-WispFast -FastDisk -ProfileDirectory "$env:LOCALAPPDATA\Wisp-Fast-Portable"`. Keep using the same bundle directory for that profile. No install or Docker context switch is needed.

## What to compare

The [latest paired comparison](benchmarks/2026-12-16-fast/README.md) measured the previous and current Fast builds on persistent disks. Among cases with previous Fast medians above 100 ms, networking took **29.7% less time**, complete container lifecycles took **18.0% less**, and uncached builds took **22.7% less**. The aggregate for the 17 remaining slow cases from the original suite was **4.15%**. The median count stayed at **26/43**. The p95 count rose from **25 to 26**. [Inspect all 6,912 timings](benchmarks/2026-12-16-fast/index.html).

For a configured session with a published port the median dropped from 722.4 to 444.5 ms. A quiet three-step directory build went from 1.70 s to 1.15 s. Gains were concentrated in everyday command forms. The explicit 16 MiB archive build took 6.2% longer at the median. The final virtual disk file was 193 MiB larger in this repeated-build suite. See the [startup and resource figures](benchmarks/2026-12-16-fast/README.md#startup-and-resource-use).

### Standard Wisp and the earlier shim

The [three-version rerun on this Windows PC](benchmarks/2026-12-15-three-way/README.md) compares stock Wisp, the earlier Wisp shim and Fast with the same Docker CLI. It then measures Fast with the resident client on the same persistent disk configuration. Across the 43 shared cases originally over 100 ms, Fast CLI took **18.3% less time than stock and 21.2% less than the earlier shim** by geometric mean of the per-case median ratios. Fast resident took **84.4% less than stock** and finished **26 of 43** cases below 100 ms at the median, **24 of 43** at p95. The three fresh-CLI paths each cleared zero. A nine-command session on a bridge took 2.06 s on stock, 2.09 s with the earlier shim, 1.62 s on Fast CLI and 0.48 s with the resident client. [Explore the individual trials](benchmarks/2026-12-15-three-way/index.html).

### Previous Fast comparisons

The [persistent profile with the new agent](benchmarks/2026-12-15-recheck/README.md#the-100-ms-goal) completed **12 of 15** primary workloads and **19 of 34** overall below 100 ms at both the median and p95. Only workloads with original medians above 100 ms qualified. The [previous persistent build](benchmarks/2026-12-15-persistent/README.md) reached the same counts at the median and one fewer at p95. In the ten separate storage and networking checks, **8 of 10** met the target at both the median and p95. Preparing a saved image after restart crossed the median threshold. [Explore the results](benchmarks/2026-12-15-peer/index.html#baseline) or see the [original baselines](benchmarks/2026-12-15-fast/README.md).

For short commands that need one local service, use [`task run --peer`](#one-private-tcp-peer). A warm HTTP task took **38.53 ms** at the median and **45.15 ms** at p95. Four simultaneous jobs finished in **51.56 ms** at the median and **76.36 ms** at p95. All 60 calls in each case finished under 100 ms. The optional private bridge took **81.87 ms** for one request, with a p95 of **113.97 ms**. A full Docker run and removal doing the HTTP request took **401.91 ms** at the median. Tasks have narrower permissions and no Docker identity, so their times do not change the Docker score. [Compare the distributions](benchmarks/2026-12-15-peer/index.html) or [try the local example](benchmarks/2026-12-15-peer/README.md#try-it-locally).

After a clean restart, [preparing the saved Alpine image](benchmarks/2026-12-15-recheck/README.md#checking-a-saved-image) fell from **125.47 to 87.67 ms** at the median. The engine is already running for that measurement. The [agent memory check](benchmarks/2026-12-15-recheck/README.md#what-startup-and-memory-cost) also compared two x64 builds after 3,200 jobs. Resident memory for the Linux agent alone fell from 22,704 to 3,032 KiB. Both used persistent Docker storage.

See [what the Linux agent already does](research/fast-agent.md) for the differences between Docker containers and prepared tasks, the published Kiri results and the remaining cost of bridge networking.

A full echo run and removal took 206 ms with networking disabled and 392 ms on the default Docker bridge. The previous persistent disk results were 212 and 407 ms. These are warm PowerShell round trips on one x64 machine. Use the same image, invocation, storage type and network when comparing versions. The table below gives **original Wisp medians** in milliseconds.

| Saved workload | Original ms | Candidate change |
|---|---:|---|
| [List containers, images, networks, volumes](benchmarks.md#commands-with-the-engine-running) | 125, 121, 123, 122 | One resident Windows client, direct API requests and connection reuse |
| [Inspect a local image](benchmarks.md#commands-with-the-engine-running) | 125 | Live inspect with the original type lookup order |
| [Create, start, stop, remove](benchmarks/2026-12-13/README.md#starting-using-and-removing-a-local-container) | 200.2, 357.8, 245.6, 144.1 | Direct lifecycle requests, selectable shim and OCI program, guarded exited-task cleanup |
| [Exec an echo](benchmarks/2026-12-13/README.md#starting-using-and-removing-a-local-container) | 234.0 | Direct exec with a real exit-status check |
| [Run an echo and remove](benchmarks/2026-12-13/README.md#starting-using-and-removing-a-local-container) | 515.0 | Concurrent attach and wait registration before start, plus the same runtime changes |
| [Four independent exec commands into one container](https://github.com/arellak/Wisp/issues/306) | 303 stock, 500 earlier Wisp shim | Parallel client submission and simultaneous shim launches |

The local December 14 comparison also measured 718.460 ms for `run --rm alpine true` on the default network, 221.648 ms for `exec HOLDER true` and 2296.364 ms for a three-step uncached build. Preserve the default network in that run. Replacing the bridge with `none` changes the workload. Record the official `docker --version` startup control separately. A resident client's version string cannot replace that measurement.

## Building the Fast bundle

Build only in the separate Fast worktree. Leave the other worktrees, their target directories and their installed engines in place. Use the [repository build prerequisites](../README.md) and [distro toolchain](../distro/README.md). Check for at least 30 GB free before a release or distro build, use this worktree's own `target` directory and run the steps sequentially.

```powershell
cargo build --release -j 2 -p wisp-cli -p wispd
cargo xtask fetch-cli
cargo xtask build-distro --fast-profile
```

The host binaries go in `target/release` and the official Docker resources in `dist`. The last command builds the speed-optimized guest agent and shim for a separate offline archive. Use `cargo xtask build-distro --fast-egress` for the optional outbound networking variant. Neither variant needs an installer. Keep the two archive directories separate.

## Starting a profile

For a source build, start from the Fast worktree root with the matching host binaries, [distro bundle](../distro/README.md#fast-profile-bundles) and Docker CLI resources. **No manual distro installation is needed.** The prototype needs PowerShell 7.2+, WSL 2 with per-distro cgroup isolation, and a matching native architecture. The following examples assume the repository root, an x64 release build, the offline `--fast-profile` bundle and the distro version in [versions.toml](../distro/versions.toml). Keep source builds separate from the installed application and its home.

```powershell
Import-Module .\crates\wisp-cli\src\fast\Wisp.Fast.psm1
$fast = @{
    Wisp = '.\target\release\wisp.exe'
    Bundle = '.\dist\fast\wisp-distro-0.3.0.tar.gz'
    Resources = '.\dist'
}
Start-WispFast @fast
try {
    Invoke-WispFast load --input 'D:\images\alpine.tar'
    Invoke-WispFast ps
    Invoke-WispFast run --rm --pull=never --network none alpine echo hello
    $id = Invoke-WispFast task prepare alpine
    if ($LASTEXITCODE -ne 0) { throw 'Image preparation failed' }
    Invoke-WispFast task run --prepared $id -- /bin/echo hello
    Invoke-WispFast task prune
}
finally {
    Stop-WispFast
}
```

Supply an existing Docker image archive for `load`. The image must have a matching tag for these examples. An offline engine cannot fetch a missing image. The module also ships as the output of `wisp fast powershell`. Importing the module alone starts nothing. `Start-WispFast` launches the dedicated daemon, its engine and a persistent client. The first launch installs a separate distro. `Stop-WispFast` closes the client and shuts down that daemon. By default it retains the disk and Docker data for later use. Closing the PowerShell window alone does not request daemon shutdown. Use a single owning shell for a profile.

- The module creates a **new directory** at `%LOCALAPPDATA%\Wisp-Fast` or `-ProfileDirectory`. Only a directory marked by the module can be reopened. The generated 32-digit hex identity selects `wisp-test-fast-<id>` plus matching `-control` and `-docker` pipes. A profile stores its own `config/config.toml`, `docker/config.json` and `fast-profile.json`. Keep private configuration and credentials in this directory protected.
- Keep the profile at its original path and reuse the original resource directory. Both the daemon and CLI check the marker. Starting uses the resident client. Stopping waits for the guest to stop and for the private listeners to go away. Shutdown errors can mean a daemon is still draining. Check the status before starting over.
- The module passes environment overrides only to child processes. It disables context management, telemetry, automatic updates, the tray, automatic host aliases and host port relays for this profile. It does not install a shell alias, select a global Docker context, copy images or change `.wslconfig`.
- Choose `-Runtime wisp-crun` (default), `wisp`, `crun` or `runc` on first creation. Choose `-FirewallBackend nftables` (default) or `iptables`. Use a new directory to try a different combination. [Firewall trade-offs](config.md#firewall-backend) include Swarm and `DOCKER-USER` compatibility. The existing [warm-start measurements](config.md#firewall-backend) motivated the nftables choice.
- An ordinary Docker operation can select a runtime explicitly. `wisp-crun` pairs the Wisp shim with the pinned crun program. `wisp` pairs the same shim with runc. `crun` and `runc` use the upstream supervisor. On engine startup, Fast also [selects the bundled crun for integrated BuildKit](fast-caches.md#build-a-prepared-context-directly) when the profile defaults to one of the bundled crun runtimes. The dedicated task runner always uses crun.
- A new profile requires an archive with a fast capability marker, a crun pin and a payload digest. A fresh install verifies the guest release. On subsequent starts a parked WSL process reports its release and waits for permission to become the agent. A mismatch goes through the normal upgrade path. The digest distinguishes two rebuilds from the same uncommitted revision.

## Persistent Fast disk

On x64, add `--fast-disk` to the offline `cargo xtask build-distro --fast-profile` command to build a [preformatted disk](../distro/README.md#fast-profile-bundles) alongside the archive. If the matching files are already in `dist/fast`, go straight to PowerShell 7 from the Fast worktree.

If you already started Fast in this shell, run `Stop-WispFast` before importing the module again. Reloading the module can disconnect the client while its previous daemon keeps running. The built-in Linux agent starts automatically. Wisp handles the WSL import on first use.

```powershell
Import-Module .\crates\wisp-cli\src\fast\Wisp.Fast.psm1 -Force
Start-WispFast -FastDisk -Wisp .\target\release\wisp.exe -Bundle .\dist\fast\wisp-distro-0.3.0.tar.gz
Invoke-WispFast ps
```

Run `Stop-WispFast` when finished. Repeat the same start command to reopen this disk. To use the ordinary Fast profile again, stop this one and omit `-FastDisk`. Each profile has its own data. Use the same switch on every start with a custom `-ProfileDirectory`. First installation needs the offline disk bundle. Outbound networking remains disabled. Containers on a user-defined bridge can still reach each other by name.

- The first start creates `%LOCALAPPDATA%\Wisp-Fast-Disk`. Wisp checks the trusted local tarball and VHDX against the matching `.vhdx.sha256` file and uses [WSL import](https://learn.microsoft.com/en-us/windows/wsl/basic-commands#import-a-distribution) to copy the template. Keep these inputs together. The checksums catch a stale or damaged pair. They cannot authenticate a download.
- This is a separate **128 GiB maximum** dynamic Linux disk. It grows as you add content. It uses 1 MiB virtual disk blocks and [ext4 fast commits](https://docs.kernel.org/filesystems/ext4/journal.html) with ordered data, a journal and write barriers. Docker and containerd use their normal persistent stores and synchronization calls. The engine can still run out of virtual disk space or space on the Windows drive.
- Wisp leaves the template copy at WSL's normal allocation settings. A non-sparse VHDX can retain space on Windows after a guest deletion. Monitor the host drive. Existing disks keep their layout, including during normal in-place Fast upgrades. The original profiles, images and volumes are never copied into this profile automatically.

On a new offline profile, load a local image archive or import the Alpine filesystem already checked by the x64 build. Import it just once into an empty profile.

```powershell
Invoke-WispFast forward import "$PWD\.cache\downloads\alpine-minirootfs-3.25.0-x86_64.tar.gz" alpine:latest
Invoke-WispFast run --rm --pull=never alpine echo hello
```

## Disposable engine storage

For repeatable jobs where local images and volumes can be discarded, use a separate profile with a size in MiB. The following example uses the Alpine root filesystem already pinned and verified by the x64 distro build. An imported root filesystem has no image entrypoint, so supply a command.

```powershell
Start-WispFast @fast -EphemeralStorageMiB 832
try {
    Invoke-WispFast forward import "$PWD\.cache\downloads\alpine-minirootfs-3.25.0-x86_64.tar.gz" alpine:latest
    if ($LASTEXITCODE -ne 0) { throw 'Image import failed' }
    Invoke-WispFast run --rm --pull=never --network none alpine echo hello
}
finally {
    Stop-WispFast
}
```

**Stopping or losing the engine discards containers, images, BuildKit cache and named volumes.** Import or load local images again on each new session. Windows bind mounts, the WSL installation, profile settings, credentials and logs persist. The separate short-task executor uses its own disk cache with its usual cleanup. Treat this option as a performance setting. It makes no promise of secure erasure.

- The default directory for this option is `%LOCALAPPDATA%\Wisp-Fast-Ephemeral`. Specify the same size on each start. The profile rejects switching storage modes, changing the size or mounting over populated stores. An existing profile without a storage field stays disk-backed.
- The guest mounts two size-limited tmpfs filesystems inside the agent's private mount namespace. Containerd gets one eighth of the budget, rounded down and capped at 64 MiB. Docker gets the rest. With 832 MiB that gives Docker 768 MiB. The allowed total is 128 through 65,536 MiB.
- Space is used on demand and competes with the running workloads for memory. Leave room for the engine, applications and build working sets. If a store fills, writes can fail. The new profile disables automatic idle stop to avoid dropping session data. Use `Stop-WispFast` when done.

## Network policy

The daemon runs in a private Linux network and mount namespace. Docker bridge networks, container-to-container DNS and `--network none` are available there. There is **no inbound port forwarding to Windows**, even for `-p`. A host-network container sees that private network. Use Docker exec or [a task with one TCP peer](#one-private-tcp-peer) to reach a service. The ordinary WSL loopback relays and host aliases would target another namespace and stay disabled.

Outbound access is an explicit choice. Use the separate [egress bundle](../distro/README.md) and a new profile with `-Egress`. Supply the switch on every start of that profile.

```powershell
$online = @{
    Wisp = '.\target\release\wisp.exe'
    Bundle = '.\dist\fast-egress\wisp-distro-0.3.0.tar.gz'
    Resources = '.\dist'
    ProfileDirectory = (Join-Path $env:LOCALAPPDATA 'Wisp-Fast-Online')
    Egress = $true
}
Start-WispFast @online
```

This requires `/dev/net/tun`. A pinned [slirp4netns](https://github.com/rootless-containers/slirp4netns/blob/v1.3.8/slirp4netns.1.md) helper supplies outbound IPv4 and DNS for Docker pulls, builds and ordinary bridge containers. It disables host-loopback access, stays in the engine's cgroup and exits with the profile. Outbound traffic can still reach other networks, including LAN services. Treat this as a developer convenience for trusted workloads. The short-task network remains isolated. Initialization failures stop startup.

## Choosing the client path

`Invoke-WispFast` reuses the Rust process and up to eight idle HTTP/1.1 connections to the current user's pipe. Idle Docker connections close after ten seconds without a request. Each request reads current engine state. Starting `docker.exe` or a new `wisp.exe` for every command still incurs process startup.

| Command family | In-process subset |
|---|---|
| `ps`, `images`, `image ls`, `network ls`, `volume ls` | Compact tab-separated output, `-q`, common single-field formats, `-a` for containers and images |
| `inspect` | One container, image, volume or network, optional `--type` and up to 16 space-separated scalar or JSON expressions such as `{{.State.Status}} {{.HostConfig.Runtime}}` or `{{json .State}}` |
| `stats --no-stream --format` | Space-separated `.ID`, `.Name`, `.MemUsage`, `.MemPerc` and `.PIDs` expressions. [One current sample](https://github.com/moby/moby/blob/docker-v29.10.2/daemon/stats.go#L25-L53) per container. CPU rates and default tables use Docker's normal sampling. |
| `start`, `stop`, `restart`, `rm`, `pause`, `unpause` | One target, optional timeout for stop/restart and force/volume flags for removal |
| `info --format` | Live engine fields such as `{{.DefaultRuntime}}` |
| `volume create [NAME]`, `volume rm NAME` | Local volumes, optional `--driver local`, `--name` and simple `--label` entries on creation. Omitting the name asks Docker to generate one. |
| `network create`, `network connect`, `network disconnect`, `network rm` | One local bridge with default IPAM. Creation accepts `--driver bridge`, `--internal`, `--attachable` and simple labels. Connect accepts `--alias`. Put flags before names. Removal verifies and pins the inspected bridge ID. |
| `create`, `run --rm`, `run -d` | Local images, optional `--init`, `--name`, `--runtime`, mounts and `--pull never` or `missing`. One `--network` can select `none`, `bridge`, a named network or ID, or `container:NAME` or `container:ID`. Add `--network-alias` for a user-defined network. A detached run returns the started container ID. |
| Service options for `run` and `create` | Literal `--env KEY=value` and `--label key=value`, an absolute `--workdir`, a simple `--hostname`, integer `--memory 192m` and explicit loopback `--publish 127.0.0.1:19032:8080/tcp`. The loopback address belongs to the engine's private network. |
| `port NAME 8080/tcp`, `network inspect --verbose NAME`, `network disconnect --force NET NAME` | Query a single IPv4 TCP binding or the live bridge membership, or explicitly force a disconnect. Docker handles other port formats. |
| `build --no-cache -q -t demo:local .` | Use the integrated BuildKit solver for eligible small, local contexts. Optional `--network none` keeps every build step offline. |
| `exec CONTAINER ARGV…`, `exec -t CONTAINER ARGV…` | Buffered command without stdin. `-t` or `--tty` requests a real terminal and returns merged output with terminal line endings. There is no resize or interactive input. The client checks the final exit status. |
| `compose-exec PROJECT SERVICE -- ARGV…` | Find exactly one running service via Compose labels, exclude one-off containers, then exec by full ID. This explicit shortcut ignores Compose file settings. Use a container ID for replicas. |
| `compose-cache`, `build-archive` | [Generate a Linux volume override or upload a prepared context to BuildKit](fast-caches.md). Archive options include `--no-cache`, `--pull` and `--network none`. |

For mounts use `-v data:/data`, `-v C:\work:/work:ro` or `--mount type=bind,source=C:\work,target=/work,readonly`. A named volume or absolute drive path goes through the normal relay, machine policy, drive checks and file event registration. The structured form also accepts `type=volume`. More complex mount forms go to the official client for ordinary commands. Binary requests reject unsupported forms.

For a cache your application initializes, `-v data:/cache:nocopy` or `--mount type=volume,source=data,target=/cache,volume-nocopy` explicitly skips Docker's [initial copy into an empty volume](https://docs.docker.com/engine/storage/volumes/#mounting-a-volume-over-existing-data). Omit that flag to preserve normal population. A simple `volume-subpath=project/packages` selects an existing directory inside a named volume. Use `ro` for a read-only mount.

The resident PowerShell session can start the bundled Compose plugin directly for detached `up`, `exec -T`, `down`, `ps` and `config` with common options and at most one local `-f` file and `-p` project. Compose still interprets the project, uses the profile's Docker endpoint and owns the console. The module preserves the working directory, arguments, input handles and exit status. Plugin output goes directly to the console. A plugin failure never triggers another launch.

Use `Invoke-WispFast forward …` to force the bundled Docker CLI on this profile. Unrecognized ordinary Docker command forms also use that client. Avoid global client options and endpoint overrides. Docker configuration for a different installation, including custom proxies and credentials, is separate.

Direct commands buffer up to 4 MiB combined output and return UTF-8 lines to PowerShell. Use `$LASTEXITCODE` to check status. Use the official path for interactive sessions, continuous output and signal forwarding. On a lost response check engine state before deciding to retry. The client never automatically replays an operation that might have run.

### Quiet local builds

```powershell
Invoke-WispFast build --no-cache -q -t demo:local .
Invoke-WispFast run --rm --pull=never demo:local echo built
```

Fast sends the original Dockerfile and requires a verified native local base or `scratch`. It leaves the network mode unchanged. The restricted directory path accepts one stage with simple instructions. For an uncached build it also accepts up to eight explicitly named top-level `COPY` inputs, such as `COPY payload.bin /payload`. The Dockerfile can be up to 64 KiB. All inputs together, including the Dockerfile, can be up to 32 MiB. The client reads locked input files into one archive, preserving the Windows permissions and timestamps used by Buildx. A successful build returns the exported image ID.

Extra files, ignore files, builder overrides, complex Dockerfiles and unverified inputs go to the bundled Docker CLI before any build submission. The quiet path waits for the export and reports the final BuildKit error on failure. Use `Invoke-WispFast forward build ...` when you need the full Buildx diagnostics. The resident client never resubmits a build after a failed POST or a lost reply. For larger prepacked contexts, see [archive builds](fast-caches.md).

### Binary and concurrent commands

```powershell
$bytes = [byte[]] (0, 10, 255)
$result = Invoke-WispFastPipe -InputBytes $bytes -Command @(
    'run','--rm','--pull=never','--network','none','-i','alpine','cat'
)
$result.ExitCode
$result.Stdout

$results = Invoke-WispFastParallel -Commands @(
    @('exec','worker','echo','one'),
    @('exec','worker','echo','two')
)
$results | ForEach-Object { [Text.Encoding]::UTF8.GetString($_.Stdout) }
```

`Invoke-WispFastPipe` takes up to 8 MiB of finite input and returns separate byte arrays for stdout and stderr, up to 8 MiB combined. It supports non-TTY `exec -i` and local `run --rm -i`. `wisp fast pipe …` reads redirected stdin to EOF in a configured profile.

For large transfers, `Invoke-WispFastStream` keeps the payload out of PowerShell and JSON. Supply `-OutputFile` with a **new** file or `-CountOnly` to drain and count actual stdout without saving it. Use a regular `-InputFile` and `-i` together for stdin. These commands use local images only.

```powershell
$copy = Invoke-WispFastStream -InputFile .\in.bin -OutputFile .\out.bin -Command @(
    'run','--rm','--pull=never','-i','alpine','cat'
)
$copy.ExitCode
$copy.StdoutBytes
$size = Invoke-WispFastStream -CountOnly -Command @(
    'exec','worker','cat','/data/result.bin'
)
```

Each direction is limited to 1 GiB, with up to 4 MiB of stderr and warnings. The result reports the Docker exit code, bytes accepted by the stdin transport, actual stdout bytes, and stderr bytes. The process may exit before reading all its input. An error may leave an empty or partial new file. Use the command's own byte count or a separate content check where correctness depends on full consumption.

`Invoke-WispFastParallel` accepts up to eight independent commands. Use `exec`, unnamed `run --rm` or up to four `task run` commands. Grouped runs always use local images, with or without an explicit `--pull=never`. The client validates the group first, resolves each ordinary task image reference once per group and returns results in argument order. Individual failures do not cancel siblings. There is no transaction or rollback. Each result is limited to 256 KiB combined. Prepare images before timing parallel task runs. The Wisp shim admits up to eight concurrent exec launches per container and uses process descriptors to match exits to requests.

## Short offline tasks

Use this route only when a fresh command in a small immutable filesystem is sufficient. It deliberately omits Docker registration, service networking, port publication and Docker logs. `ps` and `inspect` cannot see a running task. A cache miss creates a temporary labelled, stopped Docker container to export a filesystem through the public Docker API. It never starts that container. No Docker layer directories are opened directly.

- `task prepare [--slots N] IMAGE` resolves the current local image ID and verifies a saved root or imports the flattened filesystem. The client prints the exact image ID after successful preparation. Native Linux images only. No declared volumes, devices, special files, traversal paths or mount redirections. The metadata size and extracted regular file bytes must each fit 256 MiB, the tar stream must fit 320 MiB, and the archive must have at most 32,768 entries. A fresh import requires at least 1 GiB of free guest disk. File ownership becomes root and set-ID bits are stripped. A writable path in the source image may become read-only for a task.
- `task run IMAGE -- COMMAND ARG…` resolves tags again. It prepares a missing root on demand, ignores the image's entrypoint, working directory and environment, and uses the supplied argument vector. The working directory is `/`. The process receives `HOME=/tmp`, `LANG=C` and a fixed executable search path. It gets no stdin, host bindings, capabilities, Docker socket or network access.
- `task run --prepared sha256:… -- COMMAND ARG…` uses only the exact cached image ID. It skips Docker inspection, tag resolution and automatic import, so the task can still run from the cached copy after Docker retags or removes that image. A miss after eviction, a successful prune or engine restart is an error. Re-run `task prepare` to select an image again. You still get a fresh writable filesystem if all prepared slots are currently busy.
- Every run has a new PID, mount, IPC, UTS, cgroup and network namespace, an unprivileged user and group (65534), no new privileges and a restricted syscall allowlist. Writable state is per run, with a 32 MiB tmpfs-backed overlay and 16 MiB `/tmp`. Each task is limited to one CPU, 256 MiB, 64 processes, ten seconds of execution and 64 KiB on each output stream. Use ordinary Docker for workloads that need more.
- At most four tasks can be active. A lease keeps each in-use lower filesystem out of eviction. The agent retains at most two images and **one single-use overlay by default**. Use `--slots 2`, `3` or `4` to prepare for concurrent work on one image. Each slot has a separate mount namespace. Short-lived workers prepare the scratch space and overlays concurrently. Only the namespace descriptors survive the workers. A matching job consumes the oldest available slot. A miss creates its own isolated mounts. Each launch can replenish one slot while its command runs. Explicitly preparing another image replaces the pool. Eviction prefers idle images without spare slots. A busy prune leaves the pool intact. No process or writable layer is recycled.
- One import at a time owns the export journal. A warm hit skips that queue. A job that cannot start within its preparation deadline is rejected.
- After a clean stop, a persistent profile may retain two private, immutable task roots. Each eligible root is limited to 64 MiB of file and link content and 8,192 entries. The first regular preparation or run rechecks the exact local image and hashes the tree, including file contents, metadata and link targets. A missing, incomplete or changed copy requires a fresh import. Scratch files, mounts and prepared authorization expire with the session.
- During that [first check after reopening](benchmarks/2026-12-15-recheck/README.md#checking-a-saved-image), one optional worker walks the same tree in reverse order. It asks Linux to read up to the first MiB of each nonempty file ahead of the verifier. These hints start only on demand. The agent still reads and hashes every file in the original order, checks the digest and waits for the worker before returning.
- `task prune` clears both active and dormant task copies and all spare directories while idle. Removing a Docker image alone can leave a private task copy until eviction or pruning. Pruning keeps Docker images, tags, containers and volumes. After an interrupted import, the next task or prune checks the recorded container identity, ownership label, image ID and stopped state. It refuses cleanup if any changed. Ambiguous create results may require an engine restart. An unverified process cleanup blocks additional jobs and retains the affected root for recovery.

For a batch of four independent, short commands, prepare the image once before submitting the group.

```powershell
$id = Invoke-WispFast task prepare --slots 4 alpine
if ($LASTEXITCODE -ne 0) { throw 'Image preparation failed' }
$jobs = Invoke-WispFastParallel -Commands @(
    @('task','run','--prepared',$id,'--','/bin/echo','one'),
    @('task','run','--prepared',$id,'--','/bin/echo','two'),
    @('task','run','--prepared',$id,'--','/bin/echo','three'),
    @('task','run','--prepared',$id,'--','/bin/echo','four')
)
$jobs | ForEach-Object { [Text.Encoding]::UTF8.GetString($_.Stdout) }
```

### One private TCP peer

Use `--peer PORT` for a short job that needs a service on `127.0.0.1:PORT` **inside this Fast profile**. The Linux agent comes with Wisp. Stop the previous Fast session before reloading the PowerShell module. [Start with the updated bundle](#persistent-fast-disk) and import Alpine only if the profile has no local Alpine image. Existing Fast disks keep their data and receive the new agent on startup. Prepare the image again after a restart.

For example, if a container in this profile publishes `-p 127.0.0.1:8080:80` and serves `/health`, run a fresh Alpine client with the following commands.

```powershell
$id = Invoke-WispFast task prepare alpine
if ($LASTEXITCODE -ne 0) { throw 'Image preparation failed' }
Invoke-WispFast task run --prepared --peer 8080 $id '--' /bin/sh -ec 'exec wget -qO- "http://$WISP_PEER/health"'
```

The [self-contained Alpine example](benchmarks/2026-12-15-peer/README.md#try-it-locally) starts a temporary service for you. Use the literal `'--'` separator. Put all task options before the image. Omit `--prepared` and supply an image tag to resolve it at each call. The same grammar works in `Invoke-WispFastParallel`. Choose a trusted service. The port grants the command access to whatever listens there during the job, including any requests that service can make on its behalf.

The agent gives the job `WISP_PEER=192.0.2.1:8080` and relays TCP to that single port in the private engine. It accepts up to eight connections at once. Check an application response to verify service health. The initial TCP handshake reaches the relay even if the destination is unavailable. Each job gets a new namespace with no default gateway, Docker DNS, Windows forwarding or general egress. The task cannot publish ports, bind a server, create raw sockets or select a host address. Without `--peer` the offline syscall policy still applies.

By default the agent assigns the peer address to the new namespace's loopback. `--bridge` puts the listener in a second private namespace connected by a Linux bridge and a virtual Ethernet pair. The job gets `192.0.2.2/30` in that mode. Both modes are separate from Docker's bridge. `--fresh-network` bypasses the reserve and creates everything on demand. These two options require `--peer`.

Each mode can keep one unused network ready. It has no listening socket and has never run a job. Entries are consumed once. A clean failure to prepare a replacement leaves the next request to create it. Idle `task prune` and engine shutdown also drain the reserve.

For a bridge the agent can start tearing down the network while crun finishes its own cleanup. It first verifies that the task's init process has exited and its original cgroup is empty. If either check is inconclusive, it waits for crun. Closing stdout and stderr is never evidence of exit. The reply waits for the runtime, relay shutdown, verified bridge deletion, release of the namespace handles, workspace cleanup and any network replenishment. Uncertain cleanup stops task admission until engine recovery. The feature makes no change to Docker containers, Compose, filesystems or persistence settings.

### Task protocol

The host pipe uses [control IPC 1.13](ipc.md). The WSL carrier uses [agent protocol 1.6](agent-protocol.md). Both use the `fast_task` method. Offline requests remain compatible with IPC 1.12 and agent protocol 1.5. A peer request requires the newer versions at both ends. A request has an `action` and only the following fields.

| Action | Additional fields |
|---|---|
| `prepare` | `image` as `sha256:` followed by 64 lowercase hex characters, optional `slots` from 1 to 4 (default 1) |
| `run` | `image` as above and `argv` with 1–128 strings, at most 16 KiB including argument terminators |
| `run_prepared` | Same as `run`, restricted to an existing cached digest |
| `run_peer` | Same `image` and `argv`, TCP `port` from 1 to 65535, and required booleans `prepared`, `bridge` and `fresh` |
| `prune` | None |

A reply contains `code`, `stdout` and `stderr`. Each stream is a JSON byte array. Preparation and pruning return empty streams over IPC. The CLI prints the digest it submitted after the agent confirms preparation. The host checks machine policy, profile identity, agent compatibility and request bounds. It counts outstanding work as engine activity so idle shutdown cannot race a live job. The agent independently checks the profile, protocol, limits and request. The control timeout is 120 s in wispd and 125 s in the client.

The **resident client** uses a separate local stdio protocol. One UTF-8 JSON string array per line carries command arguments, with a maximum line size of 128 KiB. A `parallel` header carries one JSON-encoded argv string per job. Normal replies contain the exit code, base64 streams and a `fallback` flag. A fallback is permitted only before submission. With `fast serve --shell` a fallback also returns the validated executable path, pipe address, private config directory and environment variable names to clear. A supported Compose request may carry a `compose_plugin` path. Only the matching shell uses it. The module supplies the original arguments locally, so the reply contains neither arguments nor registry credentials. A disconnected operation has unknown status.

The shell's `profile-start` reply advertises `"pipe_reply":"WFP1"` when supported. Both `pipe` and `pipe-binary` include the decimal input byte count as their second string, followed after the newline by exactly that many raw bytes. The older `pipe` verb keeps the JSON reply. The negotiated `pipe-binary` reply starts with four ASCII bytes `WFP1`, then a little-endian signed 32-bit exit code and two little-endian unsigned 32-bit sizes for stdout and stderr. Raw stdout and stderr follow in order with no trailing newline. The combined size is limited to 8 MiB. A malformed or incomplete frame closes the connection without retrying the command.

## Verification

Use the same architecture, input images, memory limits and versioned workload as the comparison. Record all individual samples and failures, sample counts, median, p95, CPU and peak memory. Include the PowerShell round trip. Report cold profile installation, first use, warm daemon starts and steady-state commands separately. Preserve the existing baselines and compare equivalent outputs and side effects.

For the optional disk, start on a fresh isolated profile. Verify the journal mode, barriers and fast commit counters inside that profile. Check a flushed named-volume write, its read-only view, DNS aliases and Docker identities across reopen. Verify that a stale prepared task ID requires fresh preparation after restart. A failed or partial checkpoint must cause a cache miss. The [disk and recovery checks](benchmarks/2026-12-15-persistent/README.md#persistence-and-failure-checks) describe the exercised cases.

The Windows `fast_shell` integration test needs PowerShell 7.2 or newer and uses temporary mock endpoints. It never needs a running engine. The separate `relay_wsl` test imports a disposable distro. Before running that case, set `WISP_TEST_DISTRO_TARBALL` to the verified offline Fast archive, `WISP_TEST_OFFLINE_ROOTFS` to a trusted native Alpine rootfs tarball and `WISP_TEST_OFFLINE_SHA256` to its pinned digest. The rootfs fixture is imported under the tag `alpine:latest`. The [test harness](../crates/wispd/tests/relay_wsl.rs) supplies the unique endpoints and temporary home.

```powershell
cargo test -j 2 -p wisp-cli --test fast_shell -- --ignored
cargo test -j 2 -p wispd --test relay_wsl fast_profile_in_disposable_distro -- --ignored --exact
```

1. Check the versioned protocols, CLI fixtures, shim recovery, file events, packaging and agent tests on their native targets. Run the ignored `fast_profile_in_disposable_distro` acceptance case with a verified offline rootfs and unique temporary home after builds are permitted. Check restart of the same Docker ID, simultaneous execs, a nonzero task exit, distinct output streams, workspace isolation, oversized output, timeout recovery and cleanup. Exercise both cold and prepared mounts in the disposable guest. Stop and immediately reopen the same profile.
2. Keep the stock Moby, earlier custom shim and new profile as separate series. Within the new profile compare `runc`, `wisp`, `crun` and `wisp-crun` using identical workloads. Include direct API timings to isolate CLI overhead. Never use a user's production engine as the fixture.
3. Score only the original end-to-end cases whose baseline median was **above** 100 ms. Count each case once and report how many now fall **below** 100 ms. Keep missing or failed cases visible. Retain the already-fast cases as regression checks outside that count.
4. Report `task run` separately from `docker run --rm`. Report cold tasks, warm tag-based tasks and `--prepared` digest hits separately. Archive builds include archive creation when the original input is a directory. Compare one-shot memory statistics only for requests that need no CPU rate. Do not count an explicit shortcut as a faster result for a different operation.
5. Keep rates separate from the latency count. For the 16 MiB stdin and stdout, 200,000,000-byte stdout and 32 MiB volume and bind cases, include full Docker lifecycle time, check the exact byte counts and preserve the original units. Verify the three output files in the uncached build. Keep failures visible.
